// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file at the root of this repository.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

//! AI operation callbacks for function execution.
//!
//! These callbacks implement the `raisin.ai.*` API available to JavaScript functions.

use std::sync::Arc;
use std::time::Instant;

use futures::StreamExt;
use raisin_ai::{
    complete_with_tool_repair, stream_complete_with_tool_repair,
    streaming::{self, StreamEvent},
    types::CompletionRequest,
    TenantAIConfigStore,
};
use raisin_storage::jobs::{global_conversation_broadcaster, ConversationEvent};
use serde_json::Value;

use crate::api::{
    AICompletionCallback, AIEmbedCallback, AIGetDefaultModelCallback, AIListModelsCallback,
    AIListProvidersCallback,
};
use crate::execution::ai_provider::create_provider_for_model;

/// Create ai_completion callback: `raisin.ai.completion(request)`
///
/// This callback handles AI completion requests from JavaScript functions by:
/// 1. Parsing the request JSON into a CompletionRequest
/// 2. Using the shared factory to create the provider
/// 3. Calling the provider's complete() or stream_complete() method
/// 4. Transforming the response back to JSON
///
/// ## Streaming support
///
/// Two optional fields control streaming behaviour:
///
/// - `stream: true` — explicit opt-in to streaming (uses provider's SSE API)
/// - `conversation_path: "..."` — where to emit events (independent of stream)
/// - `conversation_channel: "..."` — shared stream channel key (preferred)
///
/// If `stream` is true but the provider doesn't support it, the callback falls
/// back to non-streaming with a synthetic `TextChunk` event containing the full
/// response text.
pub fn create_ai_completion(
    ai_config_store: Option<Arc<dyn TenantAIConfigStore>>,
    tenant_id: String,
) -> AICompletionCallback {
    Arc::new(move |request_json: Value| {
        let store = ai_config_store.clone();
        let tenant = tenant_id.clone();

        Box::pin(async move {
            // Check if AI is configured
            let store = store.ok_or_else(|| {
                raisin_error::Error::Backend("AI operations not configured".to_string())
            })?;

            // Extract streaming control fields BEFORE parsing into CompletionRequest
            let wants_stream = request_json
                .get("stream")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let conversation_path = request_json
                .get("conversation_path")
                .and_then(|v| v.as_str())
                .map(String::from);
            let conversation_channel = request_json
                .get("conversation_channel")
                .and_then(|v| v.as_str())
                .map(String::from);
            // Provider reasoning is the model's own working, and it can quote what
            // tools returned under the agent's identity: it is only forwarded
            // (events, `thinking`) when the caller says the audience may see it.
            let show_reasoning = request_json
                .get("show_reasoning")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let tools_requested = request_json
                .get("tools")
                .and_then(|v| v.as_array())
                .map(|arr| !arr.is_empty())
                .unwrap_or(false);

            let msg_count = request_json
                .get("messages")
                .and_then(|v| v.as_array())
                .map(|arr| arr.len())
                .unwrap_or(0);
            let requested_model = request_json
                .get("model")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");

            tracing::info!(
                target: "ai_completion",
                model = %requested_model,
                stream = wants_stream,
                tools_requested = tools_requested,
                message_count = msg_count,
                "AI completion requested"
            );

            let start = Instant::now();

            // Strip non-standard fields so CompletionRequest deserialization works
            let mut clean_json = request_json.clone();
            if let Some(obj) = clean_json.as_object_mut() {
                obj.remove("conversation_path");
                obj.remove("conversation_channel");
                obj.remove("show_reasoning");
            }

            // Hard-switch routing: prefer shared channel; fall back to path only if channel is absent.
            let conversation_event_key = conversation_channel.clone().or(conversation_path.clone());

            // Coerce non-string/non-array message content to strings to prevent deserialization errors
            if let Some(messages) = clean_json
                .get_mut("messages")
                .and_then(|m| m.as_array_mut())
            {
                for msg in messages.iter_mut() {
                    if let Some(content) = msg.get_mut("content") {
                        match content {
                            Value::String(_) | Value::Array(_) | Value::Null => {
                                // Valid types — leave as-is
                            }
                            other => {
                                tracing::warn!(
                                    "Coercing non-string message content to string: {:?}",
                                    other
                                );
                                *other = Value::String(other.to_string());
                            }
                        }
                    }
                }
            }

            // Parse request from JSON
            let request: CompletionRequest = serde_json::from_value(clean_json).map_err(|e| {
                raisin_error::Error::Validation(format!("Invalid completion request: {}", e))
            })?;

            // Use shared factory - single source of truth!
            let provider =
                create_provider_for_model(store.as_ref(), &tenant, &request.model).await?;

            // Strip the provider slug from the model name before sending to the API —
            // it routes the call, the upstream never sees it.
            //
            // The split is checked against this tenant's slugs rather than taken at the
            // first colon: `qwen2.5-coder:latest` and `text-embedding-3:small` are whole
            // model names, and splitting them blindly asks the provider for `latest`.
            let mut api_request = request;
            if let Ok(config) = store.get_config(&tenant).await {
                api_request.model = config.parse_model_id(&api_request.model).1.to_string();
            }

            if wants_stream {
                // ---- Streaming path ----
                if provider.supports_streaming() {
                    // Ollama currently does not reliably support tool calls in streaming mode.
                    // Hard-switch to non-streaming for tool-capable turns to preserve tool calls.
                    if tools_requested && provider.provider_name() == "ollama" {
                        tracing::warn!(
                            provider = %provider.provider_name(),
                            "Disabling streaming for tool-enabled turn (provider limitation)"
                        );

                        let response = complete_with_tool_repair(provider.as_ref(), api_request)
                            .await
                            .map_err(|e| {
                                raisin_error::Error::Backend(format!("AI completion failed: {}", e))
                            })?;

                        // Preserve realtime UX by emitting one final chunk when routing is set.
                        if let Some(key) = &conversation_event_key {
                            if !response.message.content.is_empty() {
                                let ts = chrono::Utc::now().to_rfc3339();
                                global_conversation_broadcaster().emit(
                                    key,
                                    ConversationEvent::TextChunk {
                                        text: response.message.content.clone(),
                                        timestamp: ts,
                                    },
                                );
                            }
                        }

                        let elapsed = start.elapsed().as_millis() as u64;
                        let has_tool_calls = response
                            .message
                            .tool_calls
                            .as_ref()
                            .is_some_and(|tc| !tc.is_empty());
                        tracing::info!(
                            target: "ai_completion",
                            model = %response.model,
                            finish_reason = ?response.stop_reason,
                            has_tool_calls = has_tool_calls,
                            duration_ms = elapsed,
                            "AI completion response (ollama non-stream fallback)"
                        );

                        let response_json = build_response_json(&response, show_reasoning);
                        return Ok(response_json);
                    }

                    // Set stream flag on the request
                    api_request.stream = true;

                    // Save a non-streaming fallback copy in case streaming loses tool calls
                    let fallback_request = {
                        let mut r = api_request.clone();
                        r.stream = false;
                        r
                    };

                    let stream = stream_complete_with_tool_repair(provider.as_ref(), api_request)
                        .await
                        .map_err(|e| {
                            raisin_error::Error::Backend(format!(
                                "Stream AI completion failed: {}",
                                e
                            ))
                        })?;

                    // Forward stream chunks through mpsc channel
                    let (tx, mut rx) = tokio::sync::mpsc::channel::<Value>(32);
                    tokio::spawn(async move {
                        futures::pin_mut!(stream);
                        while let Some(chunk_result) = stream.next().await {
                            match chunk_result {
                                Ok(chunk) => {
                                    let mut chunk_json = streaming::stream_chunk_to_json(chunk);
                                    if !show_reasoning {
                                        strip_reasoning(&mut chunk_json);
                                    }
                                    if tx.send(chunk_json).await.is_err() {
                                        break;
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!("Stream chunk error: {}", e);
                                    let _ = tx
                                        .send(serde_json::json!({ "error": e.to_string() }))
                                        .await;
                                    break;
                                }
                            }
                        }
                    });

                    // Accumulate, emitting events to conversation broadcaster
                    let mut tool_map = std::collections::HashMap::new();
                    let mut response = streaming::accumulate_stream(
                        &mut rx,
                        |event| {
                            let routing_key = conversation_event_key.clone();
                            async move {
                                if let Some(key) = routing_key {
                                    let ts = chrono::Utc::now().to_rfc3339();
                                    if let Some(conv_event) =
                                        conversation_event(event, ts, show_reasoning)
                                    {
                                        global_conversation_broadcaster().emit(&key, conv_event);
                                    }
                                }
                            }
                        },
                        &mut tool_map,
                    )
                    .await;
                    drop_thinking_unless_shown(&mut response, show_reasoning);

                    // Keep JS/runtime compatibility: expose finish_reason alongside stop_reason.
                    if response.get("finish_reason").is_none() {
                        if let Some(stop_reason) = response.get("stop_reason").cloned() {
                            response["finish_reason"] = stop_reason;
                        }
                    }

                    // Defensive fallback: if the provider signalled tool use but
                    // streaming failed to accumulate any tool calls, retry without
                    // streaming so the caller still gets tool_calls in the response.
                    let finish = response
                        .get("finish_reason")
                        .or(response.get("stop_reason"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let content_empty = response
                        .get("content")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().is_empty())
                        .unwrap_or(true);
                    let tc_empty = response.get("tool_calls").is_none_or(|v| {
                        v.is_null() || v.as_array().map(|arr| arr.is_empty()).unwrap_or(false)
                    });

                    let needs_tool_fallback = ((finish == "tool_calls" || finish == "tool_use")
                        && tc_empty)
                        || (tools_requested && tc_empty && content_empty);

                    if needs_tool_fallback {
                        tracing::warn!(
                            finish_reason = %finish,
                            tools_requested = tools_requested,
                            content_empty = content_empty,
                            "Streaming response missing expected tool calls — falling back to non-streaming call"
                        );
                        let fallback =
                            complete_with_tool_repair(provider.as_ref(), fallback_request)
                                .await
                                .map_err(|e| {
                                    raisin_error::Error::Backend(format!(
                                        "AI fallback failed: {}",
                                        e
                                    ))
                                })?;

                        let mut resp = serde_json::json!({
                            "content": fallback.message.content,
                            "model": fallback.model,
                        });
                        if let Some(tcs) = &fallback.message.tool_calls {
                            resp["tool_calls"] = serde_json::to_value(tcs).unwrap_or_default();
                        }
                        if let Some(reason) = &fallback.stop_reason {
                            resp["finish_reason"] = serde_json::json!(reason);
                        }
                        if let Some(r) = fallback
                            .reasoning
                            .as_deref()
                            .filter(|r| show_reasoning && !r.is_empty())
                        {
                            resp["thinking"] = serde_json::json!(r);
                        }
                        if let Some(usage) = &fallback.usage {
                            resp["usage"] = serde_json::json!({
                                "prompt_tokens": usage.prompt_tokens,
                                "completion_tokens": usage.completion_tokens,
                                "total_tokens": usage.total_tokens,
                            });
                        }

                        let elapsed = start.elapsed().as_millis() as u64;
                        let has_tool_calls = fallback
                            .message
                            .tool_calls
                            .as_ref()
                            .is_some_and(|tc| !tc.is_empty());
                        tracing::info!(
                            target: "ai_completion",
                            model = %fallback.model,
                            finish_reason = ?fallback.stop_reason,
                            has_tool_calls = has_tool_calls,
                            duration_ms = elapsed,
                            "AI completion response (stream tool fallback)"
                        );

                        return Ok(resp);
                    }

                    let elapsed = start.elapsed().as_millis() as u64;
                    tracing::info!(
                        target: "ai_completion",
                        finish_reason = %finish,
                        has_tool_calls = !tc_empty,
                        duration_ms = elapsed,
                        "AI completion response (streamed)"
                    );

                    Ok(response)
                } else {
                    // Provider doesn't support streaming — fall back to non-streaming
                    tracing::warn!(
                        provider = %provider.provider_name(),
                        "Provider does not support streaming, using non-streaming fallback"
                    );

                    let response = complete_with_tool_repair(provider.as_ref(), api_request)
                        .await
                        .map_err(|e| {
                            raisin_error::Error::Backend(format!("AI completion failed: {}", e))
                        })?;

                    // Emit full text as single TextChunk if conversation routing is set
                    if let Some(key) = &conversation_event_key {
                        if !response.message.content.is_empty() {
                            let ts = chrono::Utc::now().to_rfc3339();
                            global_conversation_broadcaster().emit(
                                key,
                                ConversationEvent::TextChunk {
                                    text: response.message.content.clone(),
                                    timestamp: ts,
                                },
                            );
                        }
                    }

                    let elapsed = start.elapsed().as_millis() as u64;
                    let has_tool_calls = response
                        .message
                        .tool_calls
                        .as_ref()
                        .is_some_and(|tc| !tc.is_empty());
                    tracing::info!(
                        target: "ai_completion",
                        model = %response.model,
                        finish_reason = ?response.stop_reason,
                        has_tool_calls = has_tool_calls,
                        duration_ms = elapsed,
                        "AI completion response (non-stream fallback)"
                    );

                    let response_json = build_response_json(&response, show_reasoning);
                    Ok(response_json)
                }
            } else {
                // ---- Non-streaming path (unchanged) ----
                let response = complete_with_tool_repair(provider.as_ref(), api_request)
                    .await
                    .map_err(|e| {
                        raisin_error::Error::Backend(format!("AI completion failed: {}", e))
                    })?;

                let elapsed = start.elapsed().as_millis() as u64;
                let has_tool_calls = response
                    .message
                    .tool_calls
                    .as_ref()
                    .is_some_and(|tc| !tc.is_empty());
                tracing::info!(
                    target: "ai_completion",
                    model = %response.model,
                    finish_reason = ?response.stop_reason,
                    has_tool_calls = has_tool_calls,
                    duration_ms = elapsed,
                    "AI completion response"
                );

                let response_json = build_response_json(&response, show_reasoning);
                Ok(response_json)
            }
        })
    })
}

/// Drop the provider's reasoning from a serialized stream chunk, in both chunk
/// shapes (flat `reasoning` and envelope `delta.reasoning`).
fn strip_reasoning(chunk: &mut Value) {
    if let Some(obj) = chunk.as_object_mut() {
        obj.remove("reasoning");
        if let Some(delta) = obj.get_mut("delta").and_then(|d| d.as_object_mut()) {
            delta.remove("reasoning");
        }
    }
}

/// The conversation event for a stream event. Reasoning (`ThoughtChunk`, from
/// whatever source: provider fields, `<think>` tags, `content_type: thinking`)
/// becomes an event only when the caller allows it to be shown.
fn conversation_event(
    event: StreamEvent,
    timestamp: String,
    show_reasoning: bool,
) -> Option<ConversationEvent> {
    match event {
        StreamEvent::TextChunk(text) => Some(ConversationEvent::TextChunk { text, timestamp }),
        StreamEvent::ThoughtChunk(text) if show_reasoning => {
            Some(ConversationEvent::ThoughtChunk { text, timestamp })
        }
        StreamEvent::ThoughtChunk(_) => None,
    }
}

/// Remove the accumulated `thinking` from a response the caller may not show.
/// The text was already kept out of `content` by the accumulator.
fn drop_thinking_unless_shown(response: &mut Value, show_reasoning: bool) {
    if !show_reasoning {
        if let Some(obj) = response.as_object_mut() {
            obj.remove("thinking");
        }
    }
}

/// Build the standard JSON response envelope from a CompletionResponse.
///
/// Includes provider-agnostic post-processing: if no structured tool calls
/// exist but the content contains raw `<function=...>` syntax, extract them.
/// The provider's reasoning is included as `thinking` only when
/// `show_reasoning` is set.
fn build_response_json(
    response: &raisin_ai::types::CompletionResponse,
    show_reasoning: bool,
) -> Value {
    let tc_empty = response
        .message
        .tool_calls
        .as_ref()
        .is_none_or(|tc| tc.is_empty());

    // Strip control tokens from content
    let mut content =
        raisin_ai::tool_call_extraction::strip_model_control_tokens(&response.message.content);
    let mut tool_calls_json: Value =
        serde_json::to_value(&response.message.tool_calls).unwrap_or(Value::Null);
    let mut stop_reason = response.stop_reason.clone();

    // Provider-agnostic: extract raw tool call syntax from content
    if tc_empty && !content.is_empty() {
        if let Some(extracted) =
            raisin_ai::tool_call_extraction::extract_tool_calls_from_content(&content)
        {
            tracing::warn!(
                "build_response_json: extracted {} tool call(s) from raw content",
                extracted.len()
            );
            tool_calls_json = serde_json::to_value(&extracted).unwrap_or(Value::Null);
            content = raisin_ai::tool_call_extraction::strip_tool_call_syntax(&content);
            if stop_reason.as_deref() == Some("stop") || stop_reason.is_none() {
                stop_reason = Some("tool_calls".to_string());
            }
        }
    }

    let mut out = serde_json::json!({
        "content": content,
        "model": response.model,
        "finish_reason": stop_reason,
        "tool_calls": tool_calls_json,
        "usage": response.usage.as_ref().map(|u| serde_json::json!({
            "prompt_tokens": u.prompt_tokens,
            "completion_tokens": u.completion_tokens,
            "total_tokens": u.total_tokens,
        })),
    });
    if let Some(r) = response
        .reasoning
        .as_deref()
        .filter(|r| show_reasoning && !r.is_empty())
    {
        out["thinking"] = Value::String(r.to_string());
    }
    out
}

/// Create ai_list_models callback: `raisin.ai.listModels()`
///
/// Returns all models configured for the tenant across all enabled providers.
pub fn create_ai_list_models(
    ai_config_store: Option<Arc<dyn TenantAIConfigStore>>,
    tenant_id: String,
) -> AIListModelsCallback {
    Arc::new(move || {
        let store = ai_config_store.clone();
        let tenant = tenant_id.clone();

        Box::pin(async move {
            // Check if AI is configured
            let store = store.ok_or_else(|| {
                raisin_error::Error::Backend("AI operations not configured".to_string())
            })?;

            // Get tenant AI config
            let config = store.get_config(&tenant).await.map_err(|e| {
                raisin_error::Error::Backend(format!("Failed to get AI config: {}", e))
            })?;

            // Collect all models from all enabled providers
            let mut models = Vec::new();
            for provider_config in config.providers {
                if !provider_config.enabled {
                    continue;
                }

                for model in &provider_config.models {
                    models.push(serde_json::json!({
                        "id": model.model_id,
                        "name": model.display_name,
                        // `provider` stays the KIND. Deployed user functions read this
                        // field and compare it to "openai"/"ollama"/…; turning it into
                        // a slug would break every one of them at once. The slug —
                        // which is what a model id is prefixed with — is additive.
                        "provider": provider_config.kind,
                        "provider_slug": provider_config.slug,
                        "use_cases": model.use_cases,
                        "default_temperature": model.default_temperature,
                        "default_max_tokens": model.default_max_tokens,
                        "is_default": model.is_default,
                    }));
                }
            }

            Ok(models)
        })
    })
}

/// Create ai_list_providers callback: `raisin.ai.listProviders()`
///
/// The question `listModels()` cannot answer: **which provider SLUGS does this
/// tenant have?**
///
/// A raisin:AIAgent's `provider` is a slug into this configuration — content a
/// package ships, pointing at state the package cannot create — so "is this
/// agent runnable here" is a question every agent-guarding function needs to ask
/// before an `ai_agent` step fails at the call. Listing models is the wrong
/// instrument for it: Groq and Ollama resolve `<slug>:<anything>`, so a provider
/// with ZERO registered models is fully usable and completely invisible to a
/// model listing. That gap is why callers had to treat "no models" as
/// "unknowable" and stay permissive.
///
/// DISABLED PROVIDERS ARE INCLUDED, and carry `enabled: false`. `listModels`
/// filters them out, which is right for "what can I run" and wrong here: a
/// caller diagnosing an agent needs to distinguish "that slug does not exist"
/// from "that slug is switched off", and those want different advice.
///
/// No API keys, no endpoints — only what a caller needs to decide reachability
/// and write a useful message. A function's return value reaches user code.
pub fn create_ai_list_providers(
    ai_config_store: Option<Arc<dyn TenantAIConfigStore>>,
    tenant_id: String,
) -> AIListProvidersCallback {
    Arc::new(move || {
        let store = ai_config_store.clone();
        let tenant = tenant_id.clone();

        Box::pin(async move {
            let store = store.ok_or_else(|| {
                raisin_error::Error::Backend("AI operations not configured".to_string())
            })?;

            let config = store.get_config(&tenant).await.map_err(|e| {
                raisin_error::Error::Backend(format!("Failed to get AI config: {}", e))
            })?;

            Ok(config
                .providers
                .iter()
                .map(|p| {
                    serde_json::json!({
                        "slug": p.slug,
                        "kind": p.kind,
                        "enabled": p.enabled,
                        "model_count": p.models.len(),
                        "has_api_key": p.api_key_encrypted.is_some(),
                    })
                })
                .collect())
        })
    })
}

/// Create ai_get_default_model callback: `raisin.ai.getDefaultModel(useCase)`
///
/// Returns the default model ID for a specific use case, or None if no default is configured.
pub fn create_ai_get_default_model(
    ai_config_store: Option<Arc<dyn TenantAIConfigStore>>,
    tenant_id: String,
) -> AIGetDefaultModelCallback {
    Arc::new(move |use_case_str: String| {
        let store = ai_config_store.clone();
        let tenant = tenant_id.clone();

        Box::pin(async move {
            // Check if AI is configured
            let store = store.ok_or_else(|| {
                raisin_error::Error::Backend("AI operations not configured".to_string())
            })?;

            // Parse use case from string
            let use_case = match use_case_str.as_str() {
                "embedding" => raisin_ai::config::AIUseCase::Embedding,
                "chat" => raisin_ai::config::AIUseCase::Chat,
                "agent" => raisin_ai::config::AIUseCase::Agent,
                "completion" => raisin_ai::config::AIUseCase::Completion,
                "classification" => raisin_ai::config::AIUseCase::Classification,
                _ => {
                    return Err(raisin_error::Error::Validation(format!(
                        "Invalid use case: {}",
                        use_case_str
                    )))
                }
            };

            // Get tenant AI config
            let config = store.get_config(&tenant).await.map_err(|e| {
                raisin_error::Error::Backend(format!("Failed to get AI config: {}", e))
            })?;

            // Find default model for the use case
            for provider_config in config.providers {
                if !provider_config.enabled {
                    continue;
                }

                for model in provider_config.models {
                    if model.use_cases.contains(&use_case) && model.is_default {
                        return Ok(Some(model.model_id));
                    }
                }
            }

            Ok(None)
        })
    })
}

/// Create ai_embed callback: `raisin.ai.embed(request)`
///
/// Generates vector embeddings for text or image input.
pub fn create_ai_embed(
    ai_config_store: Option<Arc<dyn TenantAIConfigStore>>,
    tenant_id: String,
) -> AIEmbedCallback {
    Arc::new(move |request_json: Value| {
        let store = ai_config_store.clone();
        let tenant = tenant_id.clone();

        Box::pin(async move {
            // Check if AI is configured
            let store = store.ok_or_else(|| {
                raisin_error::Error::Backend("AI operations not configured".to_string())
            })?;

            // Parse request
            let model = request_json
                .get("model")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    raisin_error::Error::Validation("Missing 'model' in embed request".to_string())
                })?
                .to_string();

            let input = request_json
                .get("input")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    raisin_error::Error::Validation("Missing 'input' in embed request".to_string())
                })?
                .to_string();

            // Use shared factory to create provider
            let provider = create_provider_for_model(store.as_ref(), &tenant, &model).await?;

            // Strip the provider slug from the model name before sending to the API —
            // it routes the call, the upstream never sees it.
            //
            // The split is checked against this tenant's slugs rather than taken at the
            // first colon: `nomic-embed-text:latest` and `text-embedding-3:small` are
            // whole model names, and splitting them blindly asks the provider to embed
            // with a model called `latest`.
            let api_model = match store.get_config(&tenant).await {
                Ok(config) => config.parse_model_id(&model).1.to_string(),
                Err(_) => model.clone(),
            };

            // Generate embedding with stripped model name
            let embedding = provider
                .generate_embedding(&input, &api_model)
                .await
                .map_err(|e| {
                    raisin_error::Error::Backend(format!("Embedding generation failed: {}", e))
                })?;

            let dimensions = embedding.len();

            // Return response
            Ok(serde_json::json!({
                "embedding": embedding,
                "model": model,
                "dimensions": dimensions
            }))
        })
    })
}

#[cfg(test)]
mod reasoning_tests {
    use super::*;
    use raisin_ai::types::{CompletionResponse, Message};

    fn response(reasoning: Option<&str>) -> CompletionResponse {
        CompletionResponse {
            reasoning: reasoning.map(String::from),
            message: Message::assistant("hi"),
            model: "m".into(),
            usage: None,
            stop_reason: Some("stop".into()),
        }
    }

    #[test]
    fn reasoning_is_in_the_response_only_when_asked_for() {
        let shown = build_response_json(&response(Some("because")), true);
        assert_eq!(shown["thinking"], "because");
        let hidden = build_response_json(&response(Some("because")), false);
        assert!(hidden.get("thinking").is_none());
        let none = build_response_json(&response(None), true);
        assert!(none.get("thinking").is_none());
    }

    /// Run chunks through the same steps the streaming path does.
    async fn run(chunks: Vec<Value>, show_reasoning: bool) -> (Vec<ConversationEvent>, Value) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        for mut c in chunks {
            if !show_reasoning {
                strip_reasoning(&mut c);
            }
            tx.send(c).await.unwrap();
        }
        drop(tx);
        let mut events = Vec::new();
        let mut tool_map = std::collections::HashMap::new();
        let mut response = streaming::accumulate_stream(
            &mut rx,
            |event| {
                if let Some(e) = conversation_event(event, "t".into(), show_reasoning) {
                    events.push(e);
                }
                async {}
            },
            &mut tool_map,
        )
        .await;
        drop_thinking_unless_shown(&mut response, show_reasoning);
        (events, response)
    }

    fn thoughts(events: &[ConversationEvent]) -> usize {
        events
            .iter()
            .filter(|e| matches!(e, ConversationEvent::ThoughtChunk { .. }))
            .count()
    }

    fn sources() -> Vec<(&'static str, Vec<Value>)> {
        vec![
            (
                "flat reasoning (reasoning_content / reasoning)",
                vec![
                    serde_json::json!({ "delta": "", "reasoning": "secret" }),
                    serde_json::json!({ "delta": "answer" }),
                ],
            ),
            (
                "envelope delta.reasoning",
                vec![
                    serde_json::json!({ "delta": { "reasoning": "secret" } }),
                    serde_json::json!({ "delta": "answer" }),
                ],
            ),
            (
                "think tags",
                vec![serde_json::json!({ "delta": "<think>secret</think>answer" })],
            ),
            (
                "content_type thinking",
                vec![
                    serde_json::json!({ "delta": "secret", "content_type": "thinking" }),
                    serde_json::json!({ "delta": "answer" }),
                ],
            ),
        ]
    }

    #[tokio::test]
    async fn hidden_reasoning_emits_nothing_and_stays_out_of_content_for_every_source() {
        for (name, chunks) in sources() {
            let (events, response) = run(chunks, false).await;
            assert_eq!(thoughts(&events), 0, "{name}: a thought event leaked");
            assert!(
                response.get("thinking").is_none(),
                "{name}: thinking returned"
            );
            assert_eq!(
                response["content"], "answer",
                "{name}: reasoning in content"
            );
        }
    }

    #[tokio::test]
    async fn shown_reasoning_is_emitted_and_returned_for_every_source() {
        for (name, chunks) in sources() {
            let (events, response) = run(chunks, true).await;
            assert!(thoughts(&events) > 0, "{name}: no thought event");
            assert_eq!(response["thinking"], "secret", "{name}");
            assert_eq!(response["content"], "answer", "{name}");
        }
    }

    #[test]
    fn stream_chunks_lose_reasoning_unless_asked_for() {
        let mut chunk = serde_json::json!({ "delta": "x", "reasoning": "secret" });
        strip_reasoning(&mut chunk);
        assert!(chunk.get("reasoning").is_none());
        assert_eq!(chunk["delta"], "x");
        let mut env = serde_json::json!({ "delta": { "content": "x", "reasoning": "secret" } });
        strip_reasoning(&mut env);
        assert!(env["delta"].get("reasoning").is_none());
        assert_eq!(env["delta"]["content"], "x");
    }
}

//! AIProviderTrait implementation for GroqProvider.

use async_trait::async_trait;
use futures::stream::Stream;
use std::pin::Pin;

use crate::model_cache::ModelInfo;
use crate::provider::{AIProviderTrait, ProviderError, Result};
use crate::types::{
    CompletionRequest, CompletionResponse, FunctionCall, Message, Role, StreamChunk, ToolCall,
    Usage,
};
use crate::utils::strip_markdown_fences;

use crate::providers::structured_output::{is_schema_request, salvage_failed_generation};

use super::types::*;
use super::GroqProvider;

/// Parse Llama-style tool calls from a failed_generation error message.
///
/// Delegates to the shared [`crate::tool_call_extraction`] module which handles
/// `<function=name>{args}</function>` patterns (including hyphenated names).
fn parse_llama_tool_calls(error_msg: &str) -> Option<Vec<ToolCall>> {
    crate::tool_call_extraction::extract_tool_calls_from_content(error_msg)
}

/// The same request with the forced-tool structured output removed entirely.
///
/// Groq's `JsonSchema` conversion is a synthetic tool plus a pinned
/// `tool_choice`, and a model that answers in content rather than calling it
/// fails the request outright. When the answer cannot be salvaged from the
/// error, asking again WITHOUT any `response_format` or tool forcing is what
/// makes the call succeed rather than merely fail informatively. It must not
/// be `json_object`: OpenAI-compatible gateways behind a custom base URL
/// (Infomaniak, for one) now refuse that mode outright. The schema is already
/// described to the model in the prompt by every caller that asked for one, and
/// the callers parse tolerantly.
fn as_plain_request(request: &CompletionRequest) -> CompletionRequest {
    let mut fallback = request.clone();
    fallback.response_format = None;
    fallback
}

#[async_trait]
impl AIProviderTrait for GroqProvider {
    async fn complete(&self, request: CompletionRequest) -> Result<CompletionResponse> {
        // Images are carried (`convert_message` writes them as `image_url`
        // parts). A model that cannot read them answers with its own error,
        // which is the loud failure `reject_unsupported_images` exists for.
        Self::validate_chat_model(&request.model)?;

        let groq_request = Self::build_chat_request(&request, false);
        let response = match self.send_api_request(&groq_request).await {
            Ok(resp) => resp,
            Err(ProviderError::RequestFailed(ref msg)) if msg.contains("<function=") => {
                if let Some(tool_calls) = parse_llama_tool_calls(msg) {
                    return Ok(CompletionResponse {
                        reasoning: None,
                        message: Message::assistant("").with_tool_calls(tool_calls),
                        model: request.model.clone(),
                        usage: None,
                        stop_reason: Some("tool_calls".to_string()),
                    });
                }
                return Err(ProviderError::RequestFailed(msg.clone()));
            }
            // Structured output that the model answered in CONTENT. Groq rejects
            // the request because the pinned `tool_choice` was not honoured, and
            // returns the model's answer only in `failed_generation`. Recover it
            // if it is JSON; otherwise ask again as a plain request, with no
            // response_format and no forced tool.
            Err(ProviderError::RequestFailed(ref msg))
                if is_schema_request(request.response_format.as_ref()) =>
            {
                if let Some(json) = salvage_failed_generation(msg) {
                    tracing::debug!(
                        target: "groq",
                        model = %request.model,
                        "structured output salvaged from failed_generation"
                    );
                    return Ok(CompletionResponse {
                        reasoning: None,
                        message: Message::assistant(json),
                        model: request.model.clone(),
                        usage: None,
                        stop_reason: Some("stop".to_string()),
                    });
                }
                tracing::debug!(
                    target: "groq",
                    model = %request.model,
                    "structured output rejected and unsalvageable; retrying without response_format"
                );
                let retry = Self::build_chat_request(&as_plain_request(&request), false);
                match self.send_api_request(&retry).await {
                    Ok(resp) => resp,
                    // Report the ORIGINAL failure. The retry's own error is a
                    // consequence of this one and naming it would send whoever
                    // reads the log looking in the wrong place.
                    Err(_) => return Err(ProviderError::RequestFailed(msg.clone())),
                }
            }
            Err(e) => return Err(e),
        };

        let groq_response: GroqChatResponse = response
            .json()
            .await
            .map_err(|e| ProviderError::DeserializationError(e.to_string()))?;

        let choice =
            groq_response.choices.into_iter().next().ok_or_else(|| {
                ProviderError::RequestFailed("No choices in response".to_string())
            })?;

        let tool_calls = choice.message.tool_calls.map(|calls| {
            calls
                .into_iter()
                .map(|tc| ToolCall {
                    id: tc.id,
                    call_type: tc.call_type,
                    function: FunctionCall {
                        name: tc.function.name,
                        arguments: tc.function.arguments,
                    },
                    index: None,
                })
                .collect()
        });

        let stop_reason = choice.finish_reason.or(Some("stop".to_string()));

        let reasoning = crate::providers::reasoning::pick(
            choice.message.reasoning_content.as_deref(),
            choice.message.reasoning.as_deref(),
        );
        let raw_content = choice.message.content.unwrap_or_default();
        let content = if request.response_format.is_some() {
            strip_markdown_fences(&raw_content)
        } else {
            raw_content
        };

        let mut response = CompletionResponse {
            reasoning,
            message: Message {
                role: Role::Assistant,
                content,
                content_parts: None,
                tool_calls,
                tool_call_id: None,
                name: None,
            },
            model: groq_response.model,
            usage: Some(Usage {
                prompt_tokens: groq_response.usage.prompt_tokens,
                completion_tokens: groq_response.usage.completion_tokens,
                total_tokens: groq_response.usage.total_tokens,
            }),
            stop_reason,
        };

        let found =
            Self::extract_structured_output(&mut response, request.response_format.as_ref());

        // The same guard Anthropic needs, as a backstop here. Groq's API rejects
        // an uncalled forced tool, so this should be unreachable on the primary
        // path — but the plain retry above returns through here too, and a
        // non-JSON answer must not be handed back as if it were structured.
        if crate::providers::structured_output::structured_output_missing(
            &response,
            request.response_format.as_ref(),
            found,
        ) {
            let preview: String = response.message.content.chars().take(200).collect();
            return Err(ProviderError::RequestFailed(format!(
                "Structured output was requested but the reply is not JSON. Model: {}. \
                 Reply began: {}",
                request.model, preview
            )));
        }

        Ok(response)
    }

    fn provider_name(&self) -> &str {
        "groq"
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn supports_tools(&self) -> bool {
        true
    }

    fn available_models(&self) -> Vec<String> {
        // Static fallback only — the authoritative list comes from
        // `list_available_models()` (Groq's live /models endpoint). Keep this to
        // a couple of currently-supported models; do not reintroduce a large
        // hardcoded list, as Groq decommissions models regularly.
        vec![
            "llama-3.3-70b-versatile".to_string(),
            "llama-3.1-8b-instant".to_string(),
        ]
    }

    async fn list_available_models(&self) -> Result<Vec<ModelInfo>> {
        if let Some(cached) = self.cache.get("groq").await {
            return Ok(cached);
        }

        let models = self.fetch_models().await?;
        self.cache.put("groq", models.clone()).await;

        Ok(models)
    }

    async fn generate_embedding(&self, _text: &str, _model: &str) -> Result<Vec<f32>> {
        Err(ProviderError::UnsupportedOperation(
            "Groq does not support embeddings. Use OpenAI or other providers for embeddings."
                .to_string(),
        ))
    }

    async fn stream_complete(
        &self,
        request: CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamChunk>> + Send>>> {
        use futures::stream::StreamExt;

        Self::validate_chat_model(&request.model)?;

        let groq_request = Self::build_chat_request(&request, true);
        let response = match self.send_api_request(&groq_request).await {
            Ok(resp) => resp,
            Err(ProviderError::RequestFailed(ref msg)) if msg.contains("<function=") => {
                if let Some(tool_calls) = parse_llama_tool_calls(msg) {
                    // Emit tool calls as stream chunks followed by a stop chunk
                    let chunks: Vec<Result<StreamChunk>> = tool_calls
                        .into_iter()
                        .enumerate()
                        .map(|(i, tc)| {
                            Ok(StreamChunk {
                                reasoning: None,
                                delta: String::new(),
                                tool_calls: Some(vec![ToolCall {
                                    index: Some(i),
                                    ..tc
                                }]),
                                usage: None,
                                stop_reason: None,
                                model: None,
                            })
                        })
                        .chain(std::iter::once(Ok(StreamChunk {
                            reasoning: None,
                            delta: String::new(),
                            tool_calls: None,
                            usage: None,
                            stop_reason: Some("tool_calls".to_string()),
                            model: Some(request.model.clone()),
                        })))
                        .collect();
                    return Ok(Box::pin(futures::stream::iter(chunks)));
                }
                return Err(ProviderError::RequestFailed(msg.clone()));
            }
            // Same recovery as `complete`. A salvaged answer arrives as one
            // delta plus a stop chunk — the request never streamed, so there is
            // nothing to interleave, and a consumer that concatenates deltas
            // sees exactly what the non-streaming path returns.
            Err(ProviderError::RequestFailed(ref msg))
                if is_schema_request(request.response_format.as_ref()) =>
            {
                if let Some(json) = salvage_failed_generation(msg) {
                    return Ok(Box::pin(futures::stream::iter(vec![
                        Ok(StreamChunk {
                            reasoning: None,
                            delta: json,
                            tool_calls: None,
                            usage: None,
                            stop_reason: None,
                            model: Some(request.model.clone()),
                        }),
                        Ok(StreamChunk {
                            reasoning: None,
                            delta: String::new(),
                            tool_calls: None,
                            usage: None,
                            stop_reason: Some("stop".to_string()),
                            model: Some(request.model.clone()),
                        }),
                    ])));
                }
                let retry = Self::build_chat_request(&as_plain_request(&request), true);
                match self.send_api_request(&retry).await {
                    Ok(resp) => resp,
                    Err(_) => return Err(ProviderError::RequestFailed(msg.clone())),
                }
            }
            Err(e) => return Err(e),
        };

        let stream = crate::providers::sse::buffered_text_stream(
            response
                .bytes_stream()
                .map(|result| result.map_err(|e| ProviderError::NetworkError(e.to_string()))),
        )
        .flat_map(|result| {
            let chunks: Vec<Result<StreamChunk>> = match result {
                Err(e) => vec![Err(e)],
                Ok(text) => parse_groq_sse_events(&text),
            };
            futures::stream::iter(chunks)
        });

        Ok(Box::pin(stream))
    }
}

/// Parse SSE events from Groq's OpenAI-compatible streaming response.
pub(super) fn parse_groq_sse_events(text: &str) -> Vec<Result<StreamChunk>> {
    use crate::providers::sse::parse_sse_data_lines;

    parse_sse_data_lines(text)
        .into_iter()
        .flat_map(parse_groq_chunk)
        .collect()
}

/// Convert a single Groq SSE data payload into zero or more `StreamChunk`s.
fn parse_groq_chunk(data: &str) -> Vec<Result<StreamChunk>> {
    let mut chunks = Vec::new();

    let chunk: GroqStreamChunk = match serde_json::from_str(data) {
        Ok(c) => c,
        Err(_) => return chunks,
    };

    // Groq sends usage nested in `x_groq.usage` on the final streaming chunk;
    // a top-level `usage` (OpenAI stream_options style) is also accepted.
    let chunk_usage = chunk
        .usage
        .as_ref()
        .or_else(|| chunk.x_groq.as_ref().and_then(|x| x.usage.as_ref()));

    // Track whether usage was attached to a finish chunk so the usage-only
    // handling below doesn't double-report it.
    let mut usage_taken = false;

    for choice in &chunk.choices {
        if let Some(reasoning) = crate::providers::reasoning::pick(
            choice.delta.reasoning_content.as_deref(),
            choice.delta.reasoning.as_deref(),
        ) {
            chunks.push(Ok(StreamChunk {
                reasoning: Some(reasoning),
                delta: String::new(),
                tool_calls: None,
                usage: None,
                stop_reason: None,
                model: None,
            }));
        }
        if let Some(content) = &choice.delta.content {
            if !content.is_empty() {
                chunks.push(Ok(StreamChunk {
                    reasoning: None,
                    delta: content.clone(),
                    tool_calls: None,
                    usage: None,
                    stop_reason: None,
                    model: None,
                }));
            }
        }

        if let Some(tool_calls) = &choice.delta.tool_calls {
            for tc in tool_calls {
                let id = tc.id.clone().unwrap_or_default();
                let (name, arguments) = match &tc.function {
                    Some(f) => (
                        f.name.clone().unwrap_or_default(),
                        f.arguments.clone().unwrap_or_default(),
                    ),
                    None => (String::new(), String::new()),
                };

                chunks.push(Ok(StreamChunk {
                    reasoning: None,
                    delta: String::new(),
                    tool_calls: Some(vec![ToolCall {
                        id,
                        call_type: "function".to_string(),
                        function: FunctionCall { name, arguments },
                        index: Some(tc.index),
                    }]),
                    usage: None,
                    stop_reason: None,
                    model: None,
                }));
            }
        }

        if let Some(reason) = &choice.finish_reason {
            usage_taken = usage_taken || chunk_usage.is_some();
            chunks.push(Ok(StreamChunk {
                reasoning: None,
                delta: String::new(),
                tool_calls: None,
                usage: chunk_usage.map(|u| Usage {
                    prompt_tokens: u.prompt_tokens,
                    completion_tokens: u.completion_tokens,
                    total_tokens: u.total_tokens,
                }),
                stop_reason: Some(reason.clone()),
                model: chunk.model.clone(),
            }));
        }
    }

    // Usage may also arrive on a trailing chunk with an empty `choices` array
    // (OpenAI `stream_options.include_usage` style) or on a chunk whose
    // choices carry no finish_reason. Emit a usage-only chunk so stream
    // accumulation still captures token counts.
    if !usage_taken {
        if let Some(u) = chunk_usage {
            chunks.push(Ok(StreamChunk {
                reasoning: None,
                delta: String::new(),
                tool_calls: None,
                usage: Some(Usage {
                    prompt_tokens: u.prompt_tokens,
                    completion_tokens: u.completion_tokens,
                    total_tokens: u.total_tokens,
                }),
                stop_reason: None,
                model: chunk.model.clone(),
            }));
        }
    }

    chunks
}

#[cfg(test)]
mod fallback_tests {
    use super::*;
    use crate::types::{JsonSchemaSpec, ResponseFormat};

    #[test]
    fn plain_retry_drops_response_format_and_never_json_object() {
        let mut req = CompletionRequest::new("m".to_string(), vec![Message::user("hi")]);
        req.response_format = Some(ResponseFormat::JsonSchema {
            schema: JsonSchemaSpec {
                name: Some("x".to_string()),
                schema: serde_json::json!({"type": "object"}),
                strict: false,
            },
        });
        let retry = as_plain_request(&req);
        assert!(retry.response_format.is_none());
        let built = GroqProvider::build_chat_request(&retry, false);
        let body = serde_json::to_string(&built).unwrap();
        assert!(!body.contains("json_object"));
        assert!(!body.contains("response_format"));
        assert!(built.tool_choice.is_none());
    }
}

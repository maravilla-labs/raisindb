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

//! Main function execution orchestration.
//!
//! This module contains the primary execution logic that ties together
//! code loading, API callbacks, and the QuickJS runtime.

use std::sync::Arc;

use tracing::debug;

use raisin_binary::BinaryStorage;
use raisin_error::Result;
use raisin_models::auth::AuthContext;
use raisin_models::nodes::properties::PropertyValue;
use raisin_storage::transactional::TransactionalStorage;
use raisin_storage::{NodeRepository, Storage, StorageScope};

use super::callbacks;
use super::code_loader;
use super::module_cache;
use super::types::{ExecutionDependencies, FunctionExecutionConfig, FunctionExecutionResult};

/// Resolve the module set a function may import, via the module cache.
///
/// On a miss (and always, when the cache is disabled) this does exactly what the
/// executor did inline before: a prefix scan for siblings, then one scan per
/// external `../dir/` reference. Both loaders are best-effort — a failure yields
/// an empty set rather than failing the invocation, matching the previous
/// `unwrap_or_default()` behaviour.
#[allow(clippy::too_many_arguments)]
async fn load_module_set<S, B>(
    deps: &ExecutionDependencies<S, B>,
    tenant_id: &str,
    repo_id: &str,
    branch: &str,
    functions_workspace: &str,
    function_path: &str,
    entry_code: &str,
    entry_file_name: &str,
) -> std::collections::HashMap<String, String>
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    if let Some(cached) = module_cache::get(
        tenant_id,
        repo_id,
        branch,
        functions_workspace,
        function_path,
    ) {
        debug!(
            function = %function_path,
            modules = cached.len(),
            "Module set served from cache"
        );
        return (*cached).clone();
    }

    let mut modules = code_loader::load_sibling_files(
        deps.storage.as_ref(),
        deps.binary_storage.as_ref(),
        tenant_id,
        repo_id,
        branch,
        functions_workspace,
        function_path,
        entry_file_name,
    )
    .await
    .unwrap_or_default();

    let external_files = code_loader::load_external_modules(
        deps.storage.as_ref(),
        deps.binary_storage.as_ref(),
        tenant_id,
        repo_id,
        branch,
        functions_workspace,
        function_path,
        entry_code,
        &modules,
    )
    .await
    .unwrap_or_default();
    modules.extend(external_files);

    module_cache::put(
        tenant_id,
        repo_id,
        branch,
        functions_workspace,
        function_path,
        Arc::new(modules.clone()),
    );

    modules
}
use crate::api::{FunctionApi, RaisinFunctionApi};
use crate::executor::FunctionExecutor;
use crate::types::{ExecutionContext, FunctionCaller, FunctionLanguage, LoadedFunction};

/// Execute a function given its path and context.
///
/// This is the main entry point for function execution. It:
/// 1. Loads the function node from storage
/// 2. Resolves the entry file and loads the code
/// 3. Creates API callbacks with all dependencies
/// 4. Executes the function via QuickJS/Starlark runtime
/// 5. Returns the execution result
///
/// The `auth_context` parameter controls RLS filtering for API operations:
/// - `None`: Operations run without auth (system context, no RLS filtering)
/// - `Some(auth)`: Operations are filtered based on user's permissions
#[allow(clippy::too_many_arguments)]
pub async fn execute_function<S, B>(
    deps: &ExecutionDependencies<S, B>,
    config: &FunctionExecutionConfig,
    function_path: &str,
    execution_id: &str,
    input: serde_json::Value,
    tenant_id: &str,
    repo_id: &str,
    branch: &str,
    workspace: &str,
    auth_context: Option<AuthContext>,
    log_emitter: Option<raisin_storage::LogEmitter>,
) -> Result<FunctionExecutionResult>
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    // The flow step that started THIS call, if any: installed only by the
    // function-execution job handler (see `raisin_rocksdb::FLOW_RUN`). Taken
    // here and the scope reset, so a function this one calls in turn (same
    // task) does not inherit it. Nothing in `input` or `auth_context` can set it.
    let flow = raisin_rocksdb::FLOW_RUN
        .try_with(|f| f.clone())
        .ok()
        .flatten();
    // Same for the originating caller of a nested `raisin.functions.call`.
    let nested_caller: Option<FunctionCaller> = raisin_rocksdb::NESTED_CALLER
        .try_with(|c| c.clone())
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value::<FunctionCaller>(v).ok())
        .map(|mut c| {
            c.nested = true;
            c
        });
    // Set only by the job handler of a `raisin.functions.callPure` job; reset
    // for whatever this function calls in turn.
    let isolated_call = raisin_rocksdb::ISOLATED_CALL
        .try_with(|i| *i)
        .unwrap_or(false);
    raisin_rocksdb::ISOLATED_CALL
        .scope(false, async {
            raisin_rocksdb::NESTED_CALLER
                .scope(
                    None,
                    raisin_rocksdb::FLOW_RUN.scope(
                        None,
                        execute_function_in_scope(
                            deps,
                            config,
                            function_path,
                            execution_id,
                            input,
                            tenant_id,
                            repo_id,
                            branch,
                            workspace,
                            auth_context,
                            log_emitter,
                            flow,
                            nested_caller,
                            isolated_call,
                        ),
                    ),
                )
                .await
        })
        .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_function_in_scope<S, B>(
    deps: &ExecutionDependencies<S, B>,
    config: &FunctionExecutionConfig,
    function_path: &str,
    execution_id: &str,
    input: serde_json::Value,
    tenant_id: &str,
    repo_id: &str,
    branch: &str,
    workspace: &str,
    auth_context: Option<AuthContext>,
    log_emitter: Option<raisin_storage::LogEmitter>,
    flow: Option<raisin_rocksdb::FlowRunContext>,
    nested_caller: Option<FunctionCaller>,
    isolated_call: bool,
) -> Result<FunctionExecutionResult>
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    let start_time = std::time::Instant::now();

    // A caller whose AuthContext came through a job (an invoke that waits for
    // completion, a scheduled run) arrives with its roles but WITHOUT its
    // resolved permissions: they are `#[serde(skip)]`. Row-level security
    // treats such a context as holding no grants, so a signed-in non-superadmin
    // read rows over SQL fine and then found none of them inside the function.
    let auth_context = rehydrate_permissions(deps, tenant_id, repo_id, auth_context).await;

    // 1. Load function node
    let func_node = code_loader::load_function_node(
        deps.storage.as_ref(),
        tenant_id,
        repo_id,
        branch,
        &config.functions_workspace,
        function_path,
    )
    .await?;

    // 1a. Isolated execution. A node marked `execution: isolated` runs ONLY
    // through `raisin.functions.callPure`, and `callPure` runs ONLY such a
    // node. Both directions are enforced here, the one point every invocation
    // path (HTTP, WS, MCP, triggers, flows, nested calls) funnels through, so
    // neither a direct invoke of an isolated function nor a `callPure` of an
    // ordinary one can slip past. An isolated call gets no identity, no caller,
    // no flow and no admin escalation, whatever the node or the job carried.
    let node_isolated = is_isolated_node(&func_node);
    if node_isolated && !isolated_call {
        return Err(raisin_error::Error::Validation(format!(
            "Function '{function_path}' is isolated (execution: isolated): it runs only through raisin.functions.callPure"
        )));
    }
    if isolated_call && !node_isolated {
        return Err(raisin_error::Error::Validation(format!(
            "raisin.functions.callPure refuses '{function_path}': the function is not marked execution: isolated"
        )));
    }
    let (auth_context, nested_caller, flow) = if isolated_call {
        (None, None, None)
    } else {
        (auth_context, nested_caller, flow)
    };

    // 1b. Remote MCP proxy: no code to load, no runtime to spin up.
    //
    // Placed here on purpose — BEFORE `load_function_code`, which resolves the
    // entry file and parses `language`. A proxy has neither: its `language` is
    // a placeholder the schema requires, and an unrecognised value there is a
    // hard error. Because every execution path funnels through this function,
    // this single branch serves the JS chat path, `raisin.functions.execute()`,
    // the flow runtime and the HTTP invoke endpoint alike.
    if let Some(proxy) = super::remote_tool::proxy_block(&func_node) {
        return super::remote_tool::invoke_remote_tool(
            deps,
            &proxy,
            function_path,
            execution_id,
            input,
            tenant_id,
            repo_id,
            branch,
            start_time,
        )
        .await;
    }

    // 2. Load code and metadata
    let (code, metadata) = code_loader::load_function_code(
        deps.storage.as_ref(),
        deps.binary_storage.as_ref(),
        tenant_id,
        repo_id,
        branch,
        &config.functions_workspace,
        &func_node,
        function_path,
    )
    .await?;

    // 2a. Enforce the function's declared `execution_context`. This is the ONE
    // point every invocation path (HTTP, MCP, WS, triggers, flow runtime, JS
    // chat) funnels through, so it is the one place this needs enforcing.
    //
    // "system" strips the CALLER'S identity — whatever AuthContext they
    // threaded in, regardless of how privileged they were — but keeps their
    // `agent` provenance marker for attribution, matching the convention
    // trigger evaluation already established (`AuthContext::system()
    // .with_agent(marker)`). A function that opted into System must not be
    // reachable with elevated rights just because an admin happened to invoke
    // it. "user" (the default) passes the caller's real AuthContext through
    // unchanged, including `None` for an anonymous or not-yet-wired caller:
    // RLS then narrows to whatever that identity (or lack of one) can see,
    // rather than silently promoting to System.
    // Who asked, before "system" replaces the identity the function runs as.
    // A nested `raisin.functions.call` carries its parent's caller instead
    // (marked `nested`), so the callee does not read as anonymous.
    let caller = nested_caller
        .unwrap_or_else(|| crate::types::FunctionCaller::from_auth(auth_context.as_ref()));
    let auth_context = match metadata.execution_context {
        // An isolated call never takes an identity, not even the system's.
        _ if isolated_call => None,
        crate::types::FunctionExecutionContext::System => {
            let system = AuthContext::system();
            Some(match auth_context.and_then(|a| a.agent) {
                Some(agent) => system.with_agent(agent),
                None => system,
            })
        }
        crate::types::FunctionExecutionContext::User => auth_context,
    };

    // 2b/2c. Resolve the module set: sibling files plus anything reachable via
    // `../dir/` imports. This is a subtree prefix scan plus one scan per external
    // dir plus a binary read per non-inline file — all of it repeated on every
    // invocation for a set that only changes when the function is edited, hence
    // the cache. Disabled by default; see `module_cache`.
    //
    // A wasm component has no module set at all: its imports were linked when
    // it was built, and there is no source to scan for `../dir/` specifiers.
    // Running the scan anyway would be a subtree scan per invocation that can
    // only ever return files the runtime cannot use.
    let entry_file_name = metadata.entry_file_path().to_string();
    let sibling_files = if metadata.language == FunctionLanguage::Wasm {
        std::collections::HashMap::new()
    } else {
        load_module_set(
            deps,
            tenant_id,
            repo_id,
            branch,
            &config.functions_workspace,
            function_path,
            code.as_text().unwrap_or(""),
            &entry_file_name,
        )
        .await
    };

    // 3. Create API callbacks
    // We need to clone the Arc to create callbacks with proper lifetimes
    let deps_arc = Arc::new(ExecutionDependencies {
        storage: deps.storage.clone(),
        binary_storage: deps.binary_storage.clone(),
        indexing_engine: deps.indexing_engine.clone(),
        hnsw_engine: deps.hnsw_engine.clone(),
        http_client: deps.http_client.clone(),
        ai_config_store: deps.ai_config_store.clone(),
        job_registry: deps.job_registry.clone(),
        job_data_store: deps.job_data_store.clone(),
        lock_manager: deps.lock_manager.clone(),
        secret_store: deps.secret_store.clone(),
        identity_repo: deps.identity_repo.clone(),
        schema_stats_cache: deps.schema_stats_cache.clone(),
        // Carried, not dropped. This struct is REBUILT from the deps the caller
        // handed us, so hard-coding `None` here discarded a resolver the caller
        // had — and every field above is cloned from `deps` precisely because
        // the caller's wiring is the answer.
        //
        // The symptom was specific and misleading: a trigger-run function
        // calling `getResource('file')` on a mounted asset got "the
        // virtual-mount sync engine is not running", on a server where it was
        // running perfectly. The message described this process's wiring, not
        // the deployment, and pointed the reader at the sync engine rather than
        // at the line that threw its resolver away.
        mount_content: deps.mount_content.clone(),
    });

    // Check if function requires admin escalation (from function metadata)
    let requires_admin = !isolated_call
        && func_node
            .properties
            .get("requiresAdmin")
            .and_then(|v| match v {
                PropertyValue::Boolean(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(false);

    let mut api_callbacks = callbacks::create_production_callbacks(
        deps_arc,
        tenant_id.to_string(),
        repo_id.to_string(),
        branch.to_string(),
        auth_context.clone(),
    );
    // A caller that records this execution's model usage (an agent run's tool
    // call: raisin_storage::jobs::ai_usage) gets each completion's usage.
    if raisin_storage::jobs::ai_usage::is_tracked(execution_id) {
        if let Some(inner) = api_callbacks.ai_completion.take() {
            api_callbacks.ai_completion = Some(track_completion_usage(inner, execution_id));
        }
    }

    // 4. Create execution context
    // Parse event data from input (supports both flow_input wrapper and direct format)
    let event_data = if let Some(flow_input) = input.get("flow_input") {
        flow_input.get("event").cloned()
    } else {
        // Direct input format (backwards compatibility)
        input.get("event").cloned()
    };

    debug!(
        function_path = %function_path,
        input = %serde_json::to_string_pretty(&input).unwrap_or_else(|_| "null".to_string()),
        event_data = ?event_data,
        "Executing function"
    );

    // Determine actor from auth context or default to "system"
    let actor = auth_context
        .as_ref()
        .and_then(|a| a.user_id.as_ref())
        .map(|s| s.as_str())
        .unwrap_or("system");

    // Adopt the CALLER'S execution id rather than minting a second one.
    // `ExecutionContext::new` mints its own, so the id this function reports in
    // its `ExecutionResult` (and that the job registry and the invoke response
    // carry) used to differ from the `raisin.context.execution_id` the function
    // itself observed. One invoke, two ids, and no way to join a log line to a
    // response.
    let mut exec_context = ExecutionContext::new(tenant_id, repo_id, branch, actor)
        .with_policy(if isolated_call {
            crate::types::ExecutionPolicy::Isolated
        } else {
            crate::types::ExecutionPolicy::Standard
        })
        .with_execution_id(execution_id)
        .with_workspace(workspace)
        .with_input(input)
        .with_admin_escalation(requires_admin)
        .with_caller(Some(caller))
        .with_function_path(function_path)
        .with_flow(flow.map(|f| crate::types::FlowRun {
            instance_id: f.instance_id,
            step_id: f.step_id,
            flow_path: f.flow_path,
            attempt: f.attempt,
        }));

    // Set log emitter for real-time log streaming
    if let Some(emitter) = log_emitter {
        exec_context = exec_context.with_log_emitter(emitter);
    }

    // Set auth context if provided
    if let Some(auth) = auth_context {
        exec_context = exec_context.with_auth(auth);
    }

    // Populate event_data if available from input
    if let Some(event) = event_data {
        exec_context = exec_context.with_event_data(event);
    }

    // 5. Create API with callbacks
    // Use the function's network_policy from metadata instead of global config
    // The secret and email policies come from the same function node as the
    // network policy; without them the API denies every raisin.secrets.* and
    // raisin.email.* call. There is more than one site that builds this API
    // (see also the WS function and sql_query handlers) — missing one degrades
    // that transport alone, which is invisible until a function is executed
    // through it.
    let api: Arc<dyn FunctionApi> = Arc::new(
        RaisinFunctionApi::new(
            exec_context.clone(),
            metadata.network_policy.clone(),
            api_callbacks,
        )
        .with_secret_policy(metadata.secret_policy.clone())
        .with_email_policy(metadata.email_policy.clone())
        .with_identity_policy(metadata.identity_policy.clone())
        .with_system_reads(requires_admin),
    );

    // 6. Create loaded function with sibling files for module resolution
    let loaded_function = LoadedFunction::with_files(
        metadata,
        code,
        sibling_files,
        function_path.to_string(),
        func_node.id.clone(),
        workspace.to_string(),
    );

    // 7. Execute
    let executor = FunctionExecutor::new();
    let result = executor.execute(&loaded_function, exec_context, api).await;

    // 8. Convert result
    let duration_ms = start_time.elapsed().as_millis() as u64;

    match result {
        Ok(exec_result) => {
            tracing::info!(
                execution_id = %execution_id,
                success = exec_result.success,
                duration_ms = duration_ms,
                "Function execution completed"
            );
            Ok(FunctionExecutionResult {
                execution_id: execution_id.to_string(),
                success: exec_result.success,
                result: exec_result.output,
                error: exec_result.error.map(|e| e.message),
                duration_ms,
                logs: exec_result
                    .logs
                    .iter()
                    .map(|l| format!("[{}] {}", l.level, l.message))
                    .collect(),
            })
        }
        Err(e) => {
            tracing::error!(
                execution_id = %execution_id,
                error = %e,
                duration_ms = duration_ms,
                "Function execution failed"
            );
            Ok(FunctionExecutionResult {
                execution_id: execution_id.to_string(),
                success: false,
                result: None,
                error: Some(e.to_string()),
                duration_ms,
                logs: vec![format!("[error] {}", e)],
            })
        }
    }
}

/// Re-resolve the permissions of a user context that lost them in transit.
///
/// Only a signed-in user context with no resolved permissions is touched; the
/// system, anonymous and already-resolved contexts pass through unchanged. The
/// local `raisin:User` node id (carried across the job boundary) is the exact
/// key; the identity id is the fallback. When nothing resolves the context is
/// returned as it was: it stays as restricted as before, never wider.
async fn rehydrate_permissions<S, B>(
    deps: &ExecutionDependencies<S, B>,
    tenant_id: &str,
    repo_id: &str,
    auth: Option<AuthContext>,
) -> Option<AuthContext>
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    let Some(ctx) = auth else { return None };
    if ctx.is_resolved() || ctx.is_anonymous || ctx.is_anonymous_principal() {
        return Some(ctx);
    }
    // A steward acting for a ward holds the ward's rights through the stewardship
    // resolver, not the steward's own roles. Resolving by the carried user id would
    // hand such a run the steward's full permission set; it keeps running restricted.
    if ctx.acting_as_ward.is_some() || ctx.active_stewardship_source.is_some() {
        return Some(ctx);
    }
    let service = raisin_core::PermissionService::new(deps.storage.clone());
    let resolved = if let Some(node_id) = ctx.local_user_id.as_deref() {
        service
            .resolve_for_user_id(tenant_id, repo_id, "main", node_id)
            .await
    } else if let Some(identity) = ctx.user_id.as_deref() {
        service
            .resolve_for_identity_id(tenant_id, repo_id, "main", identity)
            .await
    } else {
        return Some(ctx);
    };
    match resolved {
        Ok(Some(perms)) => {
            // Keep what the context already knew (home, agent, impersonation);
            // `with_permissions` refreshes roles, groups and email.
            Some(ctx.with_permissions(perms))
        }
        Ok(None) => Some(ctx),
        Err(e) => {
            tracing::warn!(error = %e, "could not re-resolve caller permissions; running restricted");
            Some(ctx)
        }
    }
}

/// Create the function executor callback for the job system.
///
/// The callback now accepts an optional `AuthContext` parameter to control
/// RLS filtering for API operations during function execution:
/// - `None`: Operations run without auth (system context, no RLS filtering)
/// - `Some(auth)`: Operations are filtered based on user's permissions
///
/// For AI agent tool calls, the auth context is determined by the agent's
/// `execution_context` configuration ("user" vs "system").
pub fn create_function_executor<S, B>(
    deps: Arc<ExecutionDependencies<S, B>>,
    config: FunctionExecutionConfig,
) -> raisin_rocksdb::FunctionExecutorCallback
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    Arc::new(
        move |function_path: String,
              execution_id: String,
              input: serde_json::Value,
              tenant_id: String,
              repo_id: String,
              branch: String,
              workspace: String,
              auth_context: Option<AuthContext>,
              log_emitter: Option<raisin_storage::LogEmitter>| {
            let deps = deps.clone();
            let config = config.clone();

            Box::pin(async move {
                execute_function(
                    &deps,
                    &config,
                    &function_path,
                    &execution_id,
                    input,
                    &tenant_id,
                    &repo_id,
                    &branch,
                    &workspace,
                    auth_context,
                    log_emitter,
                )
                .await
            })
        },
    )
}

/// Create the function enabled checker callback for the job system.
pub fn create_function_checker<S>(
    storage: Arc<S>,
    functions_workspace: String,
) -> raisin_rocksdb::FunctionEnabledChecker
where
    S: Storage + 'static,
{
    Arc::new(
        move |function_path: String,
              tenant_id: String,
              repo_id: String,
              branch: String,
              _workspace: String| {
            let storage = storage.clone();
            let functions_ws = functions_workspace.clone();

            Box::pin(async move {
                let func_node = storage
                    .nodes()
                    .get_by_path(
                        StorageScope::new(&tenant_id, &repo_id, &branch, &functions_ws),
                        &function_path,
                        None,
                    )
                    .await?;

                if let Some(node) = func_node {
                    let enabled = node
                        .properties
                        .get("enabled")
                        .and_then(|v| match v {
                            PropertyValue::Boolean(b) => Some(*b),
                            _ => None,
                        })
                        .unwrap_or(true); // Default to enabled

                    Ok(enabled)
                } else {
                    Err(raisin_error::Error::NotFound(format!(
                        "Function not found: {}",
                        function_path
                    )))
                }
            })
        },
    )
}

/// `inner`, adding each successful completion's usage to `execution_id`'s
/// tracked totals. Only the server-made execution id of THIS execution is
/// ever used; the function cannot name another.
fn track_completion_usage(
    inner: crate::api::AICompletionCallback,
    execution_id: &str,
) -> crate::api::AICompletionCallback {
    let execution_id = execution_id.to_string();
    std::sync::Arc::new(move |request: serde_json::Value| {
        let inner = inner.clone();
        let execution_id = execution_id.clone();
        Box::pin(async move {
            let requested_model = request
                .get("model")
                .and_then(|m| m.as_str())
                .map(str::to_string);
            let response = inner(request).await?;
            if let Some(call) = completion_usage(&response, requested_model) {
                raisin_storage::jobs::ai_usage::add(&execution_id, call);
            }
            Ok(response)
        })
    })
}

/// The usage a completion response reports (`prompt_tokens`/`completion_tokens`
/// or `input_tokens`/`output_tokens`), or `None` when it reports none.
fn completion_usage(
    response: &serde_json::Value,
    requested_model: Option<String>,
) -> Option<raisin_storage::jobs::ai_usage::ModelCall> {
    let usage = response.get("usage").filter(|u| u.is_object())?;
    let n = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| usage.get(*k).and_then(|v| v.as_u64()))
            .unwrap_or(0)
    };
    let input_tokens = n(&["prompt_tokens", "input_tokens"]);
    let output_tokens = n(&["completion_tokens", "output_tokens"]);
    if input_tokens == 0 && output_tokens == 0 {
        return None;
    }
    let model = response
        .get("model")
        .and_then(|m| m.as_str())
        .map(str::to_string)
        .or(requested_model)
        .unwrap_or_else(|| "unknown".to_string());
    Some(raisin_storage::jobs::ai_usage::ModelCall {
        model,
        input_tokens,
        output_tokens,
    })
}

#[cfg(test)]
mod usage_tracking_tests {
    use super::*;
    use raisin_storage::jobs::ai_usage;

    #[test]
    fn both_usage_spellings_are_read() {
        let a = completion_usage(
            &serde_json::json!({"model": "gpt", "usage": {"prompt_tokens": 10, "completion_tokens": 3}}),
            None,
        )
        .unwrap();
        assert_eq!(
            (a.model.as_str(), a.input_tokens, a.output_tokens),
            ("gpt", 10, 3)
        );
        let b = completion_usage(
            &serde_json::json!({"usage": {"input_tokens": 7, "output_tokens": 2}}),
            Some("asked".into()),
        )
        .unwrap();
        assert_eq!(
            (b.model.as_str(), b.input_tokens, b.output_tokens),
            ("asked", 7, 2)
        );
        assert!(completion_usage(&serde_json::json!({"content": "x"}), None).is_none());
    }

    #[tokio::test]
    async fn the_wrapper_adds_to_its_own_execution_only() {
        let inner: crate::api::AICompletionCallback = std::sync::Arc::new(|_req| {
            Box::pin(async {
                Ok(
                    serde_json::json!({"model": "m", "usage": {"prompt_tokens": 100, "completion_tokens": 20}}),
                )
            })
        });
        let mine = ai_usage::track("usage-wrap-test#0");
        let other = ai_usage::track("usage-wrap-test-other#0");
        let wrapped = track_completion_usage(inner, "usage-wrap-test#0");
        wrapped(serde_json::json!({"model": "m"})).await.unwrap();
        wrapped(serde_json::json!({"model": "m"})).await.unwrap();
        assert_eq!(mine.take().total_tokens(), 240);
        assert_eq!(other.take().total_tokens(), 0);
    }
}

#[cfg(test)]
mod flow_scope_tests {
    use raisin_rocksdb::{FlowRunContext, FLOW_RUN};

    fn run() -> FlowRunContext {
        FlowRunContext {
            instance_id: "i".into(),
            step_id: "s".into(),
            flow_path: None,
            attempt: 0,
        }
    }

    fn observed() -> Option<FlowRunContext> {
        FLOW_RUN.try_with(|f| f.clone()).ok().flatten()
    }

    /// Outside the job handler's scope (a direct HTTP/WS invoke) there is none.
    #[tokio::test]
    async fn a_call_outside_the_job_handler_has_no_flow_run() {
        assert!(observed().is_none());
    }

    /// `execute_function` re-scopes to `None`, so a function the flow function
    /// calls (same task) does not inherit the flow context.
    #[tokio::test]
    async fn a_nested_scope_of_none_hides_the_flow_run() {
        FLOW_RUN
            .scope(Some(run()), async {
                assert_eq!(observed(), Some(run()));
                FLOW_RUN
                    .scope(None, async { assert!(observed().is_none()) })
                    .await;
            })
            .await;
    }
}

/// Whether a function node is marked `execution: isolated`.
pub(crate) fn is_isolated_node(node: &raisin_models::nodes::Node) -> bool {
    matches!(
        node.properties.get("execution"),
        Some(PropertyValue::String(v)) if v == "isolated"
    )
}

#[cfg(test)]
mod isolated_tests {
    use super::*;
    use raisin_models::nodes::Node;

    fn node(execution: Option<&str>) -> Node {
        let mut n = Node::default();
        if let Some(v) = execution {
            n.properties
                .insert("execution".into(), PropertyValue::String(v.into()));
        }
        n
    }

    #[test]
    fn only_execution_isolated_marks_a_node() {
        assert!(is_isolated_node(&node(Some("isolated"))));
        assert!(!is_isolated_node(&node(None)));
        assert!(!is_isolated_node(&node(Some("pure"))));
        assert!(!is_isolated_node(&node(Some("Isolated"))));
    }
}

// SPDX-License-Identifier: BSL-1.1

//! Function invocation handler.
//!
//! Handles synchronous and asynchronous function invocation via the
//! HTTP API. Synchronous invocations execute inline and return the
//! result; asynchronous invocations register a background job.

use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{Path, Query, State},
    Extension, Json,
};
use raisin_functions::{ExecutionContext, ExecutionMode, FunctionExecutor};
use raisin_models::auth::AuthContext;

use crate::middleware::TenantInfo;
use crate::{error::ApiError, state::AppState};

use super::helpers::{
    build_loaded_function, find_function_node_on_branch, load_function_code_on_branch,
    map_storage_error, parse_execution_mode, property_as_bool,
};
use super::types::{
    InlineFunctionResult, InvokeFunctionQuery, InvokeFunctionRequest, InvokeFunctionResponse,
};
use super::{DEFAULT_BRANCH, FUNCTIONS_WORKSPACE};

#[cfg(feature = "storage-rocksdb")]
use super::api_factory::build_function_api_on_branch;
#[cfg(feature = "storage-rocksdb")]
use raisin_storage::jobs::{JobContext, JobId, JobInfo, JobStatus, JobType};

/// Invoke a function.
///
/// The auth context is extracted from the request middleware and passed to the
/// function execution. This enables RLS filtering based on the calling user's
/// permissions.
#[cfg(feature = "storage-rocksdb")]
pub async fn invoke_function(
    State(state): State<AppState>,
    Extension(tenant_info): Extension<TenantInfo>,
    Path((repo, name)): Path<(String, String)>,
    Query(query): Query<InvokeFunctionQuery>,
    auth: Option<Extension<AuthContext>>,
    Json(req): Json<InvokeFunctionRequest>,
) -> Result<Json<InvokeFunctionResponse>, ApiError> {
    let rocksdb = state
        .rocksdb_storage
        .as_ref()
        .ok_or_else(|| ApiError::internal("RocksDB storage not available"))?
        .clone();

    let tenant_id = tenant_info.tenant_id.as_str();

    // Extract auth context from request (must also be used for the node
    // lookup - an anonymous lookup is RLS-filtered to nothing -> 404)
    let auth_context = auth.map(|Extension(ctx)| ctx);

    // Phase timing for the sync path. `duration_ms` in the response covers the
    // function's own execution only, so without this the rest of the handler is
    // invisible and "invoke is slow" cannot be attributed to a step.
    // The branch the function runs AGAINST: its SQL, node reads and search
    // all use it. This was hard-coded to `main`, so a site reading its publish
    // branch had every function answer from working content — search returned
    // hits for documents that were never published.
    let branch = req
        .branch
        .clone()
        .or(query.branch)
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| DEFAULT_BRANCH.to_string());
    if branch != DEFAULT_BRANCH {
        use raisin_storage::{BranchRepository, Storage};
        let exists = state
            .storage()
            .branches()
            .get_branch(tenant_id, &repo, &branch)
            .await
            .map_err(map_storage_error)?
            .is_some();
        if !exists {
            return Err(ApiError::not_found(format!("Branch '{branch}' not found")));
        }
    }

    let t_lookup = std::time::Instant::now();
    // Found as the system: whether the caller may RUN it is `execute`, decided
    // below — not whether they may READ it, which is a separate grant.
    let (function_node, code_branch) = resolve_function(
        &state,
        tenant_id,
        &repo,
        &branch,
        &name,
        Some(&AuthContext::system()),
    )
    .await?;
    let lookup_ms = t_lookup.elapsed().as_micros() as f64 / 1000.0;

    // Invoking needs `execute` on the function node (see
    // `raisin_core::services::function_invoke_access`).
    if let Err(refusal) = raisin_core::services::function_invoke_access::authorize_invoke(
        auth_context.as_ref(),
        &function_node,
        &code_branch,
    ) {
        use raisin_core::services::function_invoke_access::InvokeRefusal;
        let status = match refusal {
            InvokeRefusal::Unauthenticated => axum::http::StatusCode::UNAUTHORIZED,
            InvokeRefusal::Forbidden => axum::http::StatusCode::FORBIDDEN,
        };
        return Err(ApiError::new(status, "FORBIDDEN", refusal.to_string()));
    }

    let execution_mode = parse_execution_mode(function_node.properties.get("execution_mode"));
    if req.sync && !execution_mode.allows_sync() {
        return Err(ApiError::validation_failed(format!(
            "Function '{name}' does not support synchronous execution \
             (its execution_mode is {execution_mode}; set sync or both)"
        )));
    }
    if req.sync && req.wait_for_completion {
        return Err(ApiError::validation_failed(
            "wait_for_completion cannot be used with sync=true",
        ));
    }

    // ONE id per invoke. It goes into the response, into the registered job
    // (async) and into the ExecutionContext the function observes as
    // `raisin.context.execution_id`, so a log line can be joined to a response.
    // Minting it here and letting `ExecutionContext::new` mint another inside
    // is what produced two ids for one call.
    let execution_id = nanoid::nanoid!();

    if req.sync {
        // A SYNCHRONOUS invocation registers no job.
        //
        // It runs inline and returns its result in the response, so the job
        // record served only as history — at a cost of six storage operations
        // per call (`job_data_store` put, register, mark running, set result,
        // mark completed, `job_data_store` delete). That is ~0.3 ms of latency
        // but it is a write on every request, which is write amplification an
        // HTTP API layer cannot afford at volume: WAL, compaction, and a job
        // table that grows with traffic rather than with work.
        //
        // CONSEQUENCE, deliberate: sync invocations no longer appear in
        // `GET /api/functions/{repo}/{name}/executions`, which lists job
        // records. Async invocations (`sync: false`) still register and still
        // appear, unchanged. To restore history for sync calls, write ONE
        // already-terminal job record here instead of the six-step dance.
        let t_exec = std::time::Instant::now();
        match execute_function_inline(
            &state,
            tenant_id,
            &repo,
            &branch,
            &code_branch,
            &function_node,
            req.input,
            req.timeout_ms,
            auth_context,
            execution_id.clone(),
        )
        .await
        {
            Ok(result) => {
                tracing::debug!(
                    target: "invoke_timing",
                    lookup_ms,
                    exec_ms = t_exec.elapsed().as_micros() as f64 / 1000.0,
                    reported_ms = result.duration_ms,
                    "sync invoke phases"
                );
                let response = InvokeFunctionResponse {
                    execution_id: result.execution_id.clone(),
                    sync: true,
                    result: result.result.clone(),
                    error: result.error.clone(),
                    // No job is registered for a sync call, so there is no id
                    // to report. The field is already `Option`.
                    job_id: None,
                    duration_ms: Some(result.duration_ms),
                    logs: Some(result.logs.clone()),
                    status: Some("completed".to_string()),
                    completed: Some(true),
                    timed_out: Some(false),
                    waited: Some(true),
                };
                Ok(Json(response))
            }
            Err(err) => Err(err),
        }
    } else {
        // Asynchronous: the job IS the delivery mechanism, so it is registered
        // here rather than for every invocation.
        // A job loads the function from the branch it runs on, so an async
        // invoke on a branch needs the function to exist there.
        if code_branch != branch {
            return Err(ApiError::validation_failed(format!(
                "Function '{name}' does not exist on branch '{branch}'; an asynchronous \
                 invocation loads it from the branch it runs on. Invoke with sync=true, \
                 or make the function available on that branch."
            )));
        }
        let job_id = register_function_job(
            &rocksdb,
            tenant_id,
            &repo,
            &branch,
            &function_node.path,
            req.input.clone(),
            execution_id.clone(),
            auth_context.as_ref(),
        )
        .await?;

        if req.wait_for_completion {
            let wait_timeout_ms = req.wait_timeout_ms.unwrap_or(60_000).clamp(1_000, 300_000);
            let waited_job =
                wait_for_job_terminal_state(&rocksdb, &job_id, wait_timeout_ms).await?;

            let (status, completed, timed_out, result, error, duration_ms, logs) = match waited_job
            {
                WaitedJob::Completed(job_info) => {
                    let (result, error, duration_ms, logs) = extract_result_fields(&job_info);
                    (
                        Some(job_status_to_string(&job_info.status)),
                        Some(true),
                        Some(false),
                        result,
                        error,
                        duration_ms,
                        logs,
                    )
                }
                WaitedJob::TimedOut => (
                    Some("running".to_string()),
                    Some(false),
                    Some(true),
                    None,
                    None,
                    None,
                    None,
                ),
            };

            return Ok(Json(InvokeFunctionResponse {
                execution_id: execution_id,
                sync: false,
                result,
                error,
                job_id: Some(job_id.to_string()),
                duration_ms,
                logs,
                status,
                completed,
                timed_out,
                waited: Some(true),
            }));
        }

        Ok(Json(InvokeFunctionResponse {
            execution_id: execution_id,
            sync: false,
            result: None,
            error: None,
            job_id: Some(job_id.to_string()),
            duration_ms: None,
            logs: None,
            status: Some("scheduled".to_string()),
            completed: Some(false),
            timed_out: Some(false),
            waited: Some(false),
        }))
    }
}

/// Invoke function stub when RocksDB is not available.
#[cfg(not(feature = "storage-rocksdb"))]
pub async fn invoke_function(
    State(_state): State<AppState>,
    Path((_repo, name)): Path<(String, String)>,
    Json(_req): Json<InvokeFunctionRequest>,
) -> Result<Json<InvokeFunctionResponse>, ApiError> {
    Err(ApiError::internal(format!(
        "Function '{}' cannot be invoked without RocksDB backend",
        name
    )))
}

/// Find the function to run for `branch`: on that branch, or on `main`.
///
/// Returns the node and the branch it was found on, which is where its code is
/// loaded from. Functions are deployed to `main`; a publish branch usually
/// carries content only, and requiring every function to be published before
/// it could serve that branch would make invoke-on-branch useless. A branch
/// that does carry its own version of the function gets that version.
#[cfg(feature = "storage-rocksdb")]
async fn resolve_function(
    state: &AppState,
    tenant_id: &str,
    repo: &str,
    branch: &str,
    name: &str,
    auth_context: Option<&AuthContext>,
) -> Result<(raisin_models::nodes::Node, String), ApiError> {
    if branch != DEFAULT_BRANCH {
        if let Ok(node) =
            find_function_node_on_branch(state, tenant_id, repo, branch, name, auth_context).await
        {
            return Ok((node, branch.to_string()));
        }
    }
    let node =
        find_function_node_on_branch(state, tenant_id, repo, DEFAULT_BRANCH, name, auth_context)
            .await?;
    Ok((node, DEFAULT_BRANCH.to_string()))
}

// ============================================================================
// Job registration and inline execution
// ============================================================================

/// Register a background job for function execution tracking.
#[cfg(feature = "storage-rocksdb")]
async fn register_function_job(
    rocksdb: &Arc<raisin_rocksdb::RocksDBStorage>,
    tenant_id: &str,
    repo_id: &str,
    branch: &str,
    function_path: &str,
    input: serde_json::Value,
    execution_id: String,
    auth_context: Option<&AuthContext>,
) -> Result<JobId, ApiError> {
    use raisin_hlc::HLC;
    use std::collections::HashMap;

    let mut metadata = HashMap::new();
    metadata.insert("input".to_string(), input);

    // Persist the caller's auth context so the async job executes with the
    // same permissions as the HTTP caller. Without this, async invocations
    // run with no auth context and RLS-gated operations fail with
    // "No auth context set" — unlike sync invocations (which thread auth
    // directly) and WebSocket invokeSync (which builds auth from the token).
    if let Some(auth) = auth_context {
        if let Ok(serialized) = serde_json::to_value(auth) {
            metadata.insert("auth_context".to_string(), serialized);
        }
    }

    let context = JobContext {
        tenant_id: tenant_id.to_string(),
        repo_id: repo_id.to_string(),
        branch: branch.to_string(),
        workspace_id: FUNCTIONS_WORKSPACE.into(),
        revision: HLC::new(0, 0),
        metadata,
    };

    // Store job context BEFORE registering so dispatch can never observe
    // the job without its context.
    let job_id = raisin_storage::jobs::JobId::new();
    rocksdb
        .job_data_store()
        .put(&job_id, &context)
        .map_err(|e| ApiError::internal(e.to_string()))?;

    rocksdb
        .job_registry()
        .register_job_with_id(
            job_id.clone(),
            JobType::FunctionExecution {
                function_path: function_path.to_string(),
                trigger_name: Some("http".into()),
                execution_id,
            },
            tenant_id.to_string(),
            None,
            None,
            None,
        )
        .await
        .map_err(map_storage_error)?;

    Ok(job_id)
}

#[cfg(feature = "storage-rocksdb")]
enum WaitedJob {
    Completed(JobInfo),
    TimedOut,
}

#[cfg(feature = "storage-rocksdb")]
async fn wait_for_job_terminal_state(
    rocksdb: &Arc<raisin_rocksdb::RocksDBStorage>,
    job_id: &JobId,
    wait_timeout_ms: u64,
) -> Result<WaitedJob, ApiError> {
    let poll = async {
        let mut attempt = 0u32;
        loop {
            let info = rocksdb
                .job_registry()
                .get_job_info(job_id)
                .await
                .map_err(map_storage_error)?;

            if !matches!(
                info.status,
                JobStatus::Running | JobStatus::Executing | JobStatus::Scheduled
            ) {
                return Ok::<WaitedJob, ApiError>(WaitedJob::Completed(info));
            }

            tokio::time::sleep(raisin_storage::jobs::poll_delay(attempt)).await;
            attempt = attempt.saturating_add(1);
        }
    };

    match tokio::time::timeout(Duration::from_millis(wait_timeout_ms), poll).await {
        Ok(result) => result,
        Err(_) => Ok(WaitedJob::TimedOut),
    }
}

#[cfg(feature = "storage-rocksdb")]
fn job_status_to_string(status: &JobStatus) -> String {
    match status {
        JobStatus::Scheduled => "scheduled".to_string(),
        JobStatus::Running => "running".to_string(),
        JobStatus::Executing => "executing".to_string(),
        JobStatus::Completed => "completed".to_string(),
        JobStatus::Cancelled => "cancelled".to_string(),
        JobStatus::Failed(_) => "failed".to_string(),
    }
}

#[cfg(feature = "storage-rocksdb")]
fn extract_result_fields(
    job_info: &JobInfo,
) -> (
    Option<serde_json::Value>,
    Option<String>,
    Option<u64>,
    Option<Vec<String>>,
) {
    let mut result = None;
    let mut error = job_info.error.clone();
    let mut duration_ms = None;
    let mut logs = None;

    if let Some(payload) = &job_info.result {
        if let Some(obj) = payload.as_object() {
            result = obj.get("result").cloned();

            if error.is_none() {
                if let Some(err) = obj.get("error").and_then(|v| v.as_str()) {
                    error = Some(err.to_string());
                } else if obj.get("success").and_then(|v| v.as_bool()) == Some(false) {
                    error = Some("Function execution failed".to_string());
                }
            }

            duration_ms = obj.get("duration_ms").and_then(|v| v.as_u64());
            logs = obj.get("logs").and_then(|v| {
                v.as_array().map(|items| {
                    items
                        .iter()
                        .filter_map(|entry| entry.as_str().map(ToString::to_string))
                        .collect::<Vec<String>>()
                })
            });
        } else {
            result = Some(payload.clone());
        }
    }

    if error.is_none() {
        if let JobStatus::Failed(msg) = &job_info.status {
            error = Some(msg.clone());
        }
    }

    (result, error, duration_ms, logs)
}

/// Persist the result of inline function execution to the job store.
#[cfg(feature = "storage-rocksdb")]
async fn persist_job_result(
    rocksdb: &Arc<raisin_rocksdb::RocksDBStorage>,
    tenant_id: &str,
    job_id: &JobId,
    result: &InlineFunctionResult,
) -> Result<(), ApiError> {
    let result_json = serde_json::to_value(result)
        .map_err(|e| ApiError::internal(format!("Failed to serialize result: {}", e)))?;
    rocksdb
        .job_registry()
        .set_result(job_id, result_json)
        .await
        .map_err(map_storage_error)?;
    rocksdb
        .job_registry()
        .mark_completed(job_id)
        .await
        .map_err(map_storage_error)?;
    let _ = rocksdb.job_data_store().delete(tenant_id, job_id);
    Ok(())
}

/// Execute a function synchronously (inline) and return the result.
#[cfg(feature = "storage-rocksdb")]
async fn execute_function_inline(
    state: &AppState,
    tenant_id: &str,
    repo: &str,
    // The branch the function runs against.
    branch: &str,
    // The branch its node and code were found on (`resolve_function`).
    code_branch: &str,
    node: &raisin_models::nodes::Node,
    input: serde_json::Value,
    timeout_override: Option<u64>,
    auth_context: Option<AuthContext>,
    // The id the caller has already published in its response. Threaded in
    // rather than minted here so the function's own
    // `raisin.context.execution_id` matches it.
    execution_id: String,
) -> Result<InlineFunctionResult, ApiError> {
    let code = load_function_code_on_branch(state, tenant_id, repo, code_branch, node).await?;
    let mut loaded = build_loaded_function(node, code)?;

    // Module files for ES6 `import` resolution. The QuickJS loader is rebuilt
    // per execution against `loaded.files`, so without this a function whose
    // entry imports anything fails at declare time — while the SAME function
    // works when run from a trigger or flow, which goes through `code_loader`
    // in the job executor. That inconsistency is very hard to diagnose from the
    // outside, so every path that builds a LoadedFunction must fill this in.
    //
    // A wasm component is the exception: its imports were linked when it was
    // built, so the scan could only ever return files the runtime cannot use —
    // the same skip `execution/executor.rs` and `run_file.rs` make, for the same
    // reason.
    if loaded.metadata.language != raisin_functions::FunctionLanguage::Wasm {
        loaded.files = super::load_function_modules_on_branch(
            state,
            tenant_id,
            repo,
            code_branch,
            &node.path,
            loaded.metadata.entry_file_path(),
            loaded.code.as_text().unwrap_or(""),
        )
        .await;
    }

    if let Some(timeout) = timeout_override {
        loaded.metadata.resource_limits.timeout_ms = timeout;
    }

    // Check if function requires admin escalation (from function metadata)
    let requires_admin = property_as_bool(node.properties.get("requiresAdmin")).unwrap_or(false);

    // Enforce the function's declared `execution_context`: "system" strips
    // whatever AuthContext the HTTP caller carried, regardless of how
    // privileged that caller was, but keeps their `agent` marker for
    // attribution (matches trigger evaluation's established convention).
    // "user" (the default) leaves it as the caller's real identity, threaded
    // in from `optional_auth_middleware` above. Mirrors the same branch in
    // `execution::executor::execute_function` — this path is a second,
    // hand-rolled funnel that does not go through it.
    // Who asked, before "system" replaces the identity the function runs as.
    let caller = raisin_functions::types::FunctionCaller::from_auth(auth_context.as_ref());
    let auth_context = match loaded.metadata.execution_context {
        raisin_functions::types::FunctionExecutionContext::System => {
            let system = AuthContext::system();
            Some(match auth_context.and_then(|a| a.agent) {
                Some(agent) => system.with_agent(agent),
                None => system,
            })
        }
        raisin_functions::types::FunctionExecutionContext::User => auth_context,
    };

    // Determine actor from auth context or default to "system"
    let actor = auth_context
        .as_ref()
        .and_then(|a| a.user_id.as_ref())
        .map(|s| s.as_str())
        .unwrap_or("system");

    let mut context = ExecutionContext::new(tenant_id, repo, branch, actor)
        .with_execution_id(execution_id)
        .with_workspace(FUNCTIONS_WORKSPACE)
        .with_input(input)
        .with_admin_escalation(requires_admin);

    // Clone auth context for transaction callbacks before moving into context
    let tx_auth_context = auth_context.clone();

    // Set auth context if provided
    if let Some(auth) = auth_context {
        context = context.with_auth(auth);
    }

    tracing::debug!(
        http_enabled = loaded.metadata.network_policy.http_enabled,
        allowed_urls = ?loaded.metadata.network_policy.allowed_urls,
        "execute_function_inline: network policy"
    );
    let mut api = build_function_api_on_branch(
        state,
        tenant_id,
        repo,
        branch,
        &loaded.metadata,
        tx_auth_context,
        Some(caller),
    );
    // just built, so not shared yet
    if let Some(api) = std::sync::Arc::get_mut(&mut api) {
        api.set_system_reads(requires_admin);
    }
    let executor = FunctionExecutor::new();

    let result = executor
        .execute(&loaded, context.clone(), api.clone())
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let logs = result
        .logs
        .iter()
        .map(|entry| format!("[{}] {}", entry.level, entry.message))
        .chain(
            api.get_logs()
                .into_iter()
                .map(|entry| format!("[{}] {}", entry.level, entry.message)),
        )
        .collect();

    Ok(InlineFunctionResult {
        execution_id: context.execution_id,
        success: result.success,
        result: result.output.clone(),
        error: result.error.map(|e| format!("{}", e)),
        duration_ms: result.stats.duration_ms,
        logs,
    })
}

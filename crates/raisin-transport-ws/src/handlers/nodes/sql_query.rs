// SPDX-License-Identifier: BSL-1.1

//! SQL query execution handler for WebSocket transport.

use parking_lot::RwLock;
use raisin_storage::{
    scope::RepoScope, transactional::TransactionalStorage, RepositoryManagementRepository,
    WorkspaceRepository,
};
use std::sync::Arc;

use crate::{
    error::WsError,
    handler::WsState,
    protocol::{RequestEnvelope, ResponseEnvelope, SqlQueryPayload},
};

/// Handle SQL query
pub async fn handle_sql_query<S, B>(
    state: &Arc<WsState<S, B>>,
    connection_state: &Arc<RwLock<crate::connection::ConnectionState>>,
    request: RequestEnvelope,
) -> Result<Option<ResponseEnvelope>, WsError>
where
    S: raisin_storage::Storage + TransactionalStorage + 'static,
    B: raisin_binary::BinaryStorage + 'static,
{
    #[cfg(feature = "storage-rocksdb")]
    {
        use futures::StreamExt;
        use raisin_sql_execution::{QueryEngine, StaticCatalog};

        let payload: SqlQueryPayload = serde_json::from_value(request.payload.clone())?;

        // Extract and validate context
        let tenant_id = request.context.tenant_id.clone();
        let repo = request
            .context
            .repository
            .ok_or_else(|| WsError::InvalidRequest("Repository required".to_string()))?;

        // Extract auth context and session branch for identity user authorization
        let (auth_context, session_branch) = {
            let conn = connection_state.read();
            let auth = conn.auth_context().cloned();
            let branch = conn.session_branch();
            tracing::info!(
                "[handle_sql_query] Extracted auth_context from connection: user_id={:?}, has_auth={}",
                auth.as_ref().and_then(|a| a.user_id.as_ref()),
                auth.is_some()
            );
            (auth, branch)
        };

        // Fetch repository to get config with locale fallback chains
        let repository = state
            .storage
            .repository_management()
            .get_repository(&tenant_id, &repo)
            .await?
            .ok_or_else(|| WsError::InvalidRequest(format!("Repository '{}' not found", repo)))?;

        // Determine effective branch: request context > session branch > repository default
        let branch = request
            .context
            .branch
            .or(session_branch)
            .unwrap_or_else(|| repository.config.default_branch.clone());

        // Shared, cached catalog — this used to list every workspace per query.
        let catalog =
            raisin_sql_execution::workspace_catalog(state.storage.as_ref(), &tenant_id, &repo)
                .await?;

        // Create QueryEngine with storage, catalog, and repository config for locale translation
        // Note: WS handler doesn't have job registrar, so bulk ops execute synchronously
        let mut engine = QueryEngine::new(state.storage.clone(), &tenant_id, &repo, &branch)
            .with_catalog(catalog)
            .with_repository_config(repository.config.clone());

        // Wire the indexing engines so full-text (FULLTEXT_MATCH) and vector SQL
        // work over WebSocket, mirroring the HTTP and pgwire paths. Without this,
        // such queries fail with "Full-text search requires an indexing engine".
        #[cfg(feature = "storage-rocksdb")]
        {
            if let Some(ref idx) = state.indexing_engine {
                engine = engine.with_indexing_engine(idx.clone());
            }
            if let Some(ref hnsw) = state.hnsw_engine {
                engine = engine.with_hnsw_engine(hnsw.clone());
            }
        }

        // Wire schema stats cache for data-driven selectivity estimation
        if let Some(ref cache) = state.schema_stats_cache {
            engine = engine.with_schema_stats_cache(cache.clone());
        }

        // Clone auth context before consuming — callback needs it for function node lookups
        let callback_auth = auth_context.clone();

        // Apply auth context if present (for identity user RLS)
        if let Some(auth) = auth_context {
            engine = engine.with_auth(auth);
        }

        // Wire INVOKE/INVOKE_SYNC callbacks for function execution from SQL
        let invoke_cb = build_invoke_callback(state, &tenant_id, &repo, callback_auth.clone());
        let invoke_sync_cb = build_invoke_sync_callback(state, &tenant_id, &repo, callback_auth);
        engine = engine
            .with_function_invoke(invoke_cb)
            .with_function_invoke_sync(invoke_sync_cb);

        // Parameters are bound by the engine, which plans a parameterized
        // statement once for all its values (plan Phase 13d). Placeholders the
        // parameters cannot fill are refused here, as the substitution did.
        if let Some(ref params) = payload.params {
            raisin_sql_execution::substitute_params_with(&payload.query, params, &|_| {
                String::new()
            })
            .map_err(|e| {
                WsError::InvalidRequest(format!("Parameter substitution failed: {}", e))
            })?;
        }

        // Execute query (supports single or multiple statements for transactions)
        // QueryEngine returns RowStream in all cases - for async bulk ops (if job registrar
        // were configured), it would return a single row with job_id, status, message columns
        let stream = match payload.params {
            Some(ref params) => {
                engine
                    .execute_batch_with_params(
                        &payload.query,
                        params,
                        &raisin_sql_execution::format_param_value,
                    )
                    .await
            }
            None => engine.execute_batch(&payload.query).await,
        };
        let mut stream =
            stream.map_err(|e| WsError::OperationError(format!("SQL query failed: {}", e)))?;

        // Check if USE BRANCH was executed and update session branch
        if let Some(new_branch) = engine.take_pending_session_branch().await {
            tracing::info!("WebSocket SQL: Setting session branch to: {}", new_branch);
            connection_state.read().set_session_branch(new_branch);
        }

        // Collect all rows from the stream
        let mut rows = Vec::new();
        while let Some(row) = stream.next().await {
            let row =
                row.map_err(|e| WsError::OperationError(format!("Failed to fetch row: {}", e)))?;

            // Convert row to JSON
            let mut json_row = serde_json::Map::new();
            for (col_name, prop_value) in &row.columns {
                json_row.insert(col_name.clone(), serde_json::to_value(prop_value)?);
            }
            rows.push(serde_json::Value::Object(json_row));
        }

        // Extract column names from first row (or empty if no results)
        let columns: Vec<String> = rows
            .first()
            .and_then(|r| r.as_object())
            .map(|obj| obj.keys().cloned().collect())
            .unwrap_or_default();

        let result = serde_json::json!({
            "columns": columns,
            "rows": rows,
            "row_count": rows.len(),
        });

        Ok(Some(ResponseEnvelope::success(request.request_id, result)))
    }

    #[cfg(not(feature = "storage-rocksdb"))]
    {
        Ok(Some(ResponseEnvelope::error(
            request.request_id,
            "NOT_SUPPORTED".to_string(),
            "SQL queries only supported with RocksDB backend".to_string(),
        )))
    }
}

// ============================================================================
// INVOKE callback builder (async background jobs)
// ============================================================================

/// Build an `INVOKE` callback for async function execution from SQL.
///
/// Registers a `FunctionExecution` job and returns `(execution_id, job_id)`.
#[cfg(feature = "storage-rocksdb")]
fn build_invoke_callback<S, B>(
    state: &Arc<WsState<S, B>>,
    tenant_id: &str,
    repo: &str,
    auth_context: Option<raisin_models::auth::AuthContext>,
) -> raisin_sql_execution::FunctionInvokeCallback
where
    S: raisin_storage::Storage + TransactionalStorage + 'static,
    B: raisin_binary::BinaryStorage + 'static,
{
    let ws_state = state.clone();
    let ws_tenant = tenant_id.to_string();
    let ws_repo = repo.to_string();

    Arc::new(
        move |path: String, input: serde_json::Value, workspace: Option<String>| {
            let caller = auth_context.clone();
            let ws_state = ws_state.clone();
            let ws_tenant = ws_tenant.clone();
            let ws_repo = ws_repo.clone();

            Box::pin(async move {
                let rocksdb = ws_state.rocksdb_storage.as_ref().ok_or_else(|| {
                    raisin_error::Error::Backend("RocksDB storage not available".into())
                })?;
                let ws = workspace.as_deref().unwrap_or("functions");

                // Find function node via canonical code_loader
                let function_node = raisin_functions::execution::code_loader::find_function(
                    &*ws_state.storage,
                    &ws_tenant,
                    &ws_repo,
                    "main",
                    ws,
                    &path,
                )
                .await
                .map_err(|e| {
                    raisin_error::Error::Backend(format!("Failed to find function: {}", e))
                })?;

                // Invoking needs `execute` on the function node, for the
                // caller as this request resolved it (see
                // `raisin_core::services::function_invoke_access`).
                raisin_core::services::function_invoke_access::authorize_invoke_in(
                    caller.as_ref(),
                    &function_node,
                    ws,
                    "main",
                )
                .map_err(|refusal| raisin_error::Error::Forbidden(refusal.to_string()))?;

                // Register background job
                let execution_id = nanoid::nanoid!();
                let job_type = raisin_storage::jobs::JobType::FunctionExecution {
                    function_path: function_node.path.clone(),
                    trigger_name: Some("sql".into()),
                    execution_id: execution_id.clone(),
                };

                let mut metadata = std::collections::HashMap::new();
                metadata.insert("input".to_string(), input);
                // The job runs as the caller unless the function declares
                // "system" (the job handler decides), like the other async
                // invoke paths. Without this it ran with no identity at all.
                if let Some(auth) = caller.as_ref() {
                    if let Ok(serialized) = serde_json::to_value(auth) {
                        metadata.insert("auth_context".to_string(), serialized);
                    }
                }

                let context = raisin_storage::jobs::JobContext {
                    tenant_id: ws_tenant.clone(),
                    repo_id: ws_repo.clone(),
                    branch: "main".to_string(),
                    workspace_id: ws.to_string(),
                    revision: raisin_hlc::HLC::new(0, 0),
                    metadata,
                };

                // Store job context BEFORE registering so dispatch can never
                // observe the job without its context.
                let job_id = raisin_storage::jobs::JobId::new();
                rocksdb
                    .job_data_store()
                    .put(&job_id, &context)
                    .map_err(|e| {
                        raisin_error::Error::Backend(format!("Failed to store job context: {}", e))
                    })?;

                rocksdb
                    .job_registry()
                    .register_job_with_id(
                        job_id.clone(),
                        job_type,
                        ws_tenant.clone(),
                        None,
                        None,
                        None,
                    )
                    .await
                    .map_err(|e| {
                        raisin_error::Error::Backend(format!("Failed to register job: {}", e))
                    })?;

                Ok((execution_id, job_id.to_string()))
            })
        },
    )
}

// ============================================================================
// INVOKE_SYNC callback builder
// ============================================================================

/// Build an `INVOKE_SYNC` callback for inline function execution from SQL.
///
/// Uses the canonical `code_loader::find_function` and `code_loader::load_function_code`
/// for function lookup and code loading, and `create_production_callbacks` for API wiring.
#[cfg(feature = "storage-rocksdb")]
fn build_invoke_sync_callback<S, B>(
    state: &Arc<WsState<S, B>>,
    tenant_id: &str,
    repo: &str,
    auth_context: Option<raisin_models::auth::AuthContext>,
) -> raisin_sql_execution::FunctionInvokeSyncCallback
where
    S: raisin_storage::Storage + TransactionalStorage + 'static,
    B: raisin_binary::BinaryStorage + 'static,
{
    let ws_state = state.clone();
    let ws_tenant = tenant_id.to_string();
    let ws_repo = repo.to_string();

    Arc::new(
        move |path: String, input: serde_json::Value, workspace: Option<String>| {
            let caller = auth_context.clone();
            let ws_state = ws_state.clone();
            let ws_tenant = ws_tenant.clone();
            let ws_repo = ws_repo.clone();

            Box::pin(async move {
                let ws = workspace.as_deref().unwrap_or("functions");

                // Find function node via canonical code_loader
                let function_node = raisin_functions::execution::code_loader::find_function(
                    &*ws_state.storage,
                    &ws_tenant,
                    &ws_repo,
                    "main",
                    ws,
                    &path,
                )
                .await
                .map_err(|e| {
                    raisin_error::Error::Backend(format!("Failed to find function: {}", e))
                })?;

                // Invoking needs `execute` on the function node, for the
                // caller as this request resolved it (see
                // `raisin_core::services::function_invoke_access`).
                raisin_core::services::function_invoke_access::authorize_invoke_in(
                    caller.as_ref(),
                    &function_node,
                    ws,
                    "main",
                )
                .map_err(|refusal| raisin_error::Error::Forbidden(refusal.to_string()))?;

                // Load function code via canonical code_loader (resolves entry_file property)
                let (code, metadata) =
                    raisin_functions::execution::code_loader::load_function_code(
                        &*ws_state.storage,
                        &*ws_state.bin,
                        &ws_tenant,
                        &ws_repo,
                        "main",
                        ws,
                        &function_node,
                        &function_node.path,
                    )
                    .await
                    .map_err(|e| {
                        raisin_error::Error::Backend(format!("Failed to load function code: {}", e))
                    })?;

                let mut loaded = raisin_functions::LoadedFunction::new(
                    metadata,
                    code,
                    function_node.path.clone(),
                    function_node.id.clone(),
                    function_node
                        .workspace
                        .clone()
                        .unwrap_or_else(|| "functions".into()),
                );

                // The CALLER's workspace, not a constant: a query may name
                // another one, and scanning `functions` would find nothing
                // there. See `crate::handlers::function_modules`.
                loaded.files = crate::handlers::function_modules::load_function_modules(
                    &*ws_state.storage,
                    &*ws_state.bin,
                    &ws_tenant,
                    &ws_repo,
                    "main",
                    ws,
                    &function_node.path,
                    loaded.metadata.entry_file_path(),
                    loaded.code.as_text().unwrap_or(""),
                )
                .await;

                // Run as the function declares: "system" elevated, "user" (the
                // default) as the caller. This path ran every function as the
                // system, whatever it declared.
                let run_auth = match loaded.metadata.execution_context {
                    raisin_functions::types::FunctionExecutionContext::System => {
                        Some(raisin_models::auth::AuthContext::system())
                    }
                    raisin_functions::types::FunctionExecutionContext::User => caller.clone(),
                };
                let run_caller =
                    raisin_functions::types::FunctionCaller::from_auth(caller.as_ref());

                // Build execution context
                let mut context =
                    raisin_functions::ExecutionContext::new(&ws_tenant, &ws_repo, "main", "system")
                        .with_workspace(ws)
                        .with_input(input);
                if let Some(auth) = run_auth.clone() {
                    context = context.with_auth(auth);
                }

                // Build API via canonical create_production_callbacks
                let deps = Arc::new(raisin_functions::execution::ExecutionDependencies {
                    storage: ws_state.storage.clone(),
                    // This path is generic over the storage backend, so it cannot reach
                    // the RocksDB-specific sync engine. A function invoked here that reads
                    // a mounted asset's expired bytes is told the fetch is unavailable
                    // rather than seeing a missing file. The paths that matter for that —
                    // background jobs and HTTP invoke — do supply it.
                    mount_content: None,
                    binary_storage: ws_state.bin.clone(),
                    indexing_engine: ws_state.indexing_engine.clone(),
                    hnsw_engine: ws_state.hnsw_engine.clone(),
                    http_client: raisin_functions::shared_http_client(),
                    ai_config_store: None,
                    // Same job-system deps as job-driven executions — keeps the
                    // callback surface (functions.execute / flows.run /
                    // scheduler.*) uniform. The accessors live on the concrete
                    // RocksDB storage, so wire them from the feature-gated
                    // handle (same pattern as the HTTP transport).
                    job_registry: ws_state
                        .rocksdb_storage
                        .as_ref()
                        .map(|s| s.job_registry().clone()),
                    job_data_store: ws_state
                        .rocksdb_storage
                        .as_ref()
                        .map(|s| s.job_data_store().clone()),
                    lock_manager: ws_state.lock_manager.clone(),
                    // Like the job-system deps above, the accessor lives on the
                    // concrete RocksDB storage. None when no master keyring is
                    // configured; a present store is not a grant, the
                    // function's own SecretPolicy still gates every call.
                    secret_store: ws_state
                        .rocksdb_storage
                        .as_ref()
                        .and_then(|s| s.secret_store().ok()),
                    identity_repo: ws_state
                        .rocksdb_storage
                        .as_ref()
                        .map(|s| Arc::new(s.identity_repository())),
                    identity_token_storage: ws_state.rocksdb_storage.clone(),
                    schema_stats_cache: ws_state.schema_stats_cache.clone(),
                });

                let callbacks = raisin_functions::execution::callbacks::create_production_callbacks(
                    deps,
                    ws_tenant.clone(),
                    ws_repo.clone(),
                    "main".to_string(),
                    run_auth,
                );

                let api = Arc::new(
                    raisin_functions::RaisinFunctionApi::new(
                        raisin_functions::ExecutionContext::new(
                            &ws_tenant, &ws_repo, "main", "system",
                        )
                        .with_workspace("functions")
                        .with_caller(Some(run_caller)),
                        loaded.metadata.network_policy.clone(),
                        callbacks,
                    )
                    .with_secret_policy(loaded.metadata.secret_policy.clone())
                    .with_email_policy(loaded.metadata.email_policy.clone())
                    .with_identity_policy(loaded.metadata.identity_policy.clone()),
                );

                // Execute function
                let executor = raisin_functions::FunctionExecutor::new();
                let result = executor.execute(&loaded, context, api).await.map_err(|e| {
                    raisin_error::Error::Backend(format!("Function execution failed: {}", e))
                })?;

                match result.output {
                    Some(output) => Ok(output),
                    None => {
                        if let Some(err) = result.error {
                            Err(raisin_error::Error::Backend(format!(
                                "Function '{}' failed: {}",
                                path, err
                            )))
                        } else {
                            Ok(serde_json::Value::Null)
                        }
                    }
                }
            })
        },
    )
}

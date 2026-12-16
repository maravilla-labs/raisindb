// SPDX-License-Identifier: BSL-1.1

//! Branch-aware `FunctionApi` factory for the MCP transport.
//!
//! The MCP server descriptor and its built-in data tools read and write content
//! through a [`RaisinFunctionApi`] — the same RLS-scoped callback API surface
//! server-side functions run against. Unlike the functions HTTP handler (which
//! hard-codes the `main` branch), the MCP route carries an explicit `{branch}`
//! path segment, so this factory threads that branch through every callback.

use std::sync::Arc;

use raisin_functions::{
    execution::callbacks::create_production_callbacks, execution::ExecutionDependencies,
    types::FunctionCaller, ExecutionContext, NetworkPolicy, RaisinFunctionApi, SecretPolicy,
};
use raisin_models::auth::AuthContext;

use crate::state::AppState;

/// Build a branch-scoped [`RaisinFunctionApi`] for MCP data access.
///
/// Every node CRUD / SQL / transaction callback is scoped to `tenant_id`,
/// `repo`, and `branch`, and RLS-filtered by `auth_context`. The execution
/// context's default workspace is the MCP session's `workspace`; individual
/// data tools pass an explicit workspace to each call regardless.
#[cfg(feature = "storage-rocksdb")]
pub(super) fn build_mcp_function_api(
    state: &AppState,
    tenant_id: &str,
    repo: &str,
    branch: &str,
    workspace: &str,
    network_policy: NetworkPolicy,
    // The function's declared secret policy; `SecretPolicy::default()` denies
    // every `raisin.secrets.*` call (correct for the data/discovery backends,
    // which execute no function node of their own).
    secret_policy: SecretPolicy,
    auth_context: Option<AuthContext>,
    // Who invoked the tool (`raisin.context.caller` of nested calls made
    // through this API). Taken from the ORIGINAL request auth, so a
    // `system`-context tool still knows its caller; `None` for discovery.
    caller: Option<FunctionCaller>,
) -> Arc<RaisinFunctionApi> {
    let repo_id = repo.to_string();
    let tenant = tenant_id.to_string();
    let branch_owned = branch.to_string();

    // AI config store (used by ai.* callbacks; harmless when unused by tools).
    let ai_config_store: Option<Arc<dyn raisin_ai::TenantAIConfigStore>> =
        Some(Arc::new(state.storage.tenant_ai_config_repository()));

    let deps = Arc::new(ExecutionDependencies {
        storage: state.storage.clone(),
        // Mounted assets: reading one's bytes must work here too, or
        // `getBinary()` succeeds in a job and fails over HTTP/WS for the same
        // asset. Resolved at call time — see ExecutionDependencies.
        mount_content: Some({
            let s = state.storage.clone();
            std::sync::Arc::new(move || s.virtual_mount_sync_handler())
        }),
        binary_storage: state.bin.clone(),
        indexing_engine: state.indexing_engine.clone(),
        hnsw_engine: state.hnsw_engine.clone(),
        http_client: raisin_functions::shared_http_client(),
        ai_config_store,
        // Same job-system deps as job-driven executions — keeps the callback
        // surface (functions.execute / flows.run / scheduler.*) uniform.
        job_registry: Some(state.storage.job_registry().clone()),
        job_data_store: Some(state.storage.job_data_store().clone()),
        lock_manager: state.lock_manager.clone(),
        // None when no master keyring is configured. A present store is not a
        // grant — the function's own SecretPolicy still gates every call.
        secret_store: state.storage.secret_store().ok(),
        identity_repo: Some(Arc::new(state.storage.identity_repository())),
        identity_token_storage: Some(state.storage.clone()),
        schema_stats_cache: state.schema_stats_cache.clone(),
    });

    let callbacks = create_production_callbacks(deps, tenant, repo_id, branch_owned, auth_context);

    Arc::new(
        RaisinFunctionApi::new(
            ExecutionContext::new(tenant_id, repo, branch, "system")
                .with_workspace(workspace)
                .with_caller(caller),
            network_policy,
            callbacks,
        )
        .with_secret_policy(secret_policy),
    )
}

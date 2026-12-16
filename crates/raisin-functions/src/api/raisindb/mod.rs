// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! RaisinDB FunctionApi implementation
//!
//! This module provides the real FunctionApi implementation that connects
//! to RaisinDB backend services through callbacks. The callbacks are provided
//! by the transport layer which has access to node services, SQL engine, etc.
//!
//! The implementation is split into submodules by operation category:
//! - `nodes` - Node CRUD and query operations
//! - `sql` - SQL query and execute operations
//! - `ai` - AI completion, models, and embedding operations
//! - `tasks` - Human task lifecycle operations
//! - `tx` - Transaction operations
//! - `http` - HTTP request operations with network policy
//! - `events` - Event emission operations
//! - `resources` - Binary resource and PDF operations
//! - `admin` - Admin-escalated node and SQL operations
//! - `context` - Date/time, logging, and execution context
//! - `functions` - Function-to-function call operations

mod admin;
mod agent_runs;
mod agent_runs_children;
mod ai_ops;
mod branches;
mod context;
mod crypto;
mod email;
mod email_attachments;
mod events;
mod functions;
mod http;
mod identities;
mod imap;
mod integrations;
mod locks;
mod network_policy;
mod node_dev;
mod nodes;
mod packages;
mod platform;
mod resources;
mod scheduler;
mod secrets;
mod sql;
mod tasks;
mod tx;

#[cfg(test)]
mod tests;

use async_trait::async_trait;
use raisin_error::Result;
use raisin_models::auth::AuthContext;
use serde_json::Value;
use std::sync::{Arc, Mutex};

use super::callbacks::RaisinFunctionApiCallbacks;
use super::FunctionApi;
use crate::types::{
    EmailPolicy, ExecutionContext, IdentityPolicy, LogEntry, NetworkPolicy, SecretPolicy,
};

/// Real FunctionApi implementation for RaisinDB
///
/// This implementation uses callbacks provided by the transport layer
/// to perform actual operations against RaisinDB services.
pub struct RaisinFunctionApi {
    /// Execution context
    pub(crate) context: ExecutionContext,
    /// Network policy for HTTP access control
    pub(crate) network_policy: NetworkPolicy,
    /// Secret policy for `raisin.secrets.*` access control.
    ///
    /// Not a constructor argument, deliberately: [`SecretPolicy::default`]
    /// denies everything, so a call site that has not thought about secrets
    /// gets no secrets rather than silently inheriting someone else's grant.
    /// Opt in with [`RaisinFunctionApi::with_secret_policy`].
    pub(crate) secret_policy: SecretPolicy,
    /// Outbound-email policy for `raisin.email.*` access control.
    ///
    /// Not a constructor argument for the same reason `secret_policy` is not:
    /// [`EmailPolicy::default`] denies everything, so a call site that has not
    /// thought about email cannot send any. Opt in with
    /// [`RaisinFunctionApi::with_email_policy`].
    pub(crate) email_policy: EmailPolicy,
    /// Tenant-identity policy for `raisin.identities.*` access control.
    ///
    /// Not a constructor argument for the same reason the others are not:
    /// [`IdentityPolicy::default`] denies everything. Opt in with
    /// [`RaisinFunctionApi::with_identity_policy`].
    pub(crate) identity_policy: IdentityPolicy,
    /// Callbacks for operations
    pub(crate) callbacks: RaisinFunctionApiCallbacks,
    /// The function node declares `requiresAdmin`: its admin node reads run as
    /// the system. Set only from that declaration, never from the execution
    /// context (a surface may allow `asAdmin()` for its own reasons).
    system_reads: bool,
    /// Captured logs
    pub(crate) logs: Arc<Mutex<Vec<LogEntry>>>,
    /// The function node this API runs for, bound by the executor when the
    /// context was built without it (see `FunctionApi::bind_function_path`).
    pub(crate) bound_function_path: std::sync::OnceLock<String>,
}

impl RaisinFunctionApi {
    /// Create a new RaisinFunctionApi
    pub fn new(
        context: ExecutionContext,
        network_policy: NetworkPolicy,
        callbacks: RaisinFunctionApiCallbacks,
    ) -> Self {
        tracing::trace!(
            http_enabled = network_policy.http_enabled,
            allowed_urls = ?network_policy.allowed_urls,
            "RaisinFunctionApi::new"
        );
        Self {
            context,
            network_policy,
            secret_policy: SecretPolicy::default(),
            email_policy: EmailPolicy::default(),
            identity_policy: IdentityPolicy::default(),
            callbacks,
            system_reads: false,
            logs: Arc::new(Mutex::new(Vec::new())),
            bound_function_path: std::sync::OnceLock::new(),
        }
    }

    /// Let the admin node reads run as the system: pass what the function node
    /// declares as `requiresAdmin`.
    pub fn with_system_reads(mut self, requires_admin: bool) -> Self {
        self.system_reads = requires_admin;
        self
    }

    /// [`Self::with_system_reads`] for an API that is already built.
    pub fn set_system_reads(&mut self, requires_admin: bool) {
        self.system_reads = requires_admin;
    }

    /// Grant this API surface the function's declared secret policy.
    ///
    /// Without it the API denies every `raisin.secrets.*` call, which is the
    /// intended state for any surface that does not load a function node (and
    /// therefore has no declared grant to honour).
    pub fn with_secret_policy(mut self, policy: SecretPolicy) -> Self {
        self.secret_policy = policy;
        self
    }

    /// Grant this API surface the function's declared email policy.
    ///
    /// Without it the API refuses every `raisin.email.*` call, which is the
    /// intended state for any surface that does not load a function node (and
    /// therefore has no declared grant to honour). NOTE there is more than one
    /// place that builds this API from a `FunctionMetadata` — the executor and
    /// the WS handlers — and missing one silently degrades that transport to
    /// "email never works", with no error until a function tries to send.
    pub fn with_email_policy(mut self, policy: EmailPolicy) -> Self {
        self.email_policy = policy;
        self
    }

    /// Grant this API surface the function's declared identity policy.
    ///
    /// Without it the API refuses every `raisin.identities.*` call. The same
    /// caveat as [`with_email_policy`](Self::with_email_policy) applies: every
    /// site that builds this API from a `FunctionMetadata` must call it, or
    /// that transport alone silently loses the binding.
    pub fn with_identity_policy(mut self, policy: IdentityPolicy) -> Self {
        self.identity_policy = policy;
        self
    }

    /// Refuse `what` when this execution runs on an agent sandbox branch.
    ///
    /// A sandbox branch confines everything stored in a branch (nodes, SQL,
    /// transactions, locks and inventory, secrets, tasks, triggers). What the
    /// engine cannot keep inside a branch (mail, schedules, flows, runs,
    /// identities, plugins, outbound writes) would act on real state, so it is
    /// refused here, the one door every runtime's host call goes through.
    pub(crate) fn refuse_on_sandbox(&self, what: &str) -> Result<()> {
        if raisin_storage::agent_sandbox::is_agent_sandbox(&self.context.branch) {
            return Err(raisin_error::Error::Forbidden(format!(
                "{what} is not available on an agent sandbox branch ({}): it cannot be kept inside the branch",
                self.context.branch
            )));
        }
        Ok(())
    }

    /// On an agent sandbox, a branch-taking WRITE may only name the execution
    /// branch itself: `main` (or any other branch) as a source or target would
    /// let a trial reach state outside its sandbox. Off a sandbox this is a
    /// no-op, so nothing else changes behavior.
    pub(crate) fn require_own_branch(&self, what: &str, named: &[&str]) -> Result<()> {
        if !raisin_storage::agent_sandbox::is_agent_sandbox(&self.context.branch) {
            return Ok(());
        }
        match named.iter().find(|b| **b != self.context.branch) {
            None => Ok(()),
            Some(other) => Err(raisin_error::Error::Forbidden(format!(
                "{what} may only name the agent sandbox branch itself ({}), not '{other}'",
                self.context.branch
            ))),
        }
    }

    /// Get captured logs
    pub fn get_logs(&self) -> Vec<LogEntry> {
        self.logs.lock().unwrap().clone()
    }

    /// Get the execution context
    pub fn context(&self) -> &ExecutionContext {
        &self.context
    }

    /// Get the auth context (if set)
    pub fn auth_context(&self) -> Option<&AuthContext> {
        self.context.auth_context.as_ref()
    }

    /// Check if this function is allowed to escalate to admin context
    pub fn allows_admin_escalation(&self) -> bool {
        self.context.allows_admin_escalation
    }
}

#[async_trait]
impl FunctionApi for RaisinFunctionApi {
    // ========== Node Operations ==========

    async fn node_get(&self, workspace: &str, path: &str) -> Result<Option<Value>> {
        self.impl_node_get(workspace, path).await
    }

    async fn node_get_by_id(&self, workspace: &str, id: &str) -> Result<Option<Value>> {
        self.impl_node_get_by_id(workspace, id).await
    }

    async fn node_history(
        &self,
        workspace: &str,
        node_id: &str,
        limit: Option<u32>,
    ) -> Result<Vec<Value>> {
        self.impl_node_history(workspace, node_id, limit).await
    }

    async fn node_create(&self, workspace: &str, parent_path: &str, data: Value) -> Result<Value> {
        self.impl_node_create(workspace, parent_path, data).await
    }

    async fn node_update(&self, workspace: &str, path: &str, data: Value) -> Result<Value> {
        self.impl_node_update(workspace, path, data).await
    }

    async fn node_delete(&self, workspace: &str, path: &str) -> Result<()> {
        self.impl_node_delete(workspace, path).await
    }

    async fn node_update_property(
        &self,
        workspace: &str,
        node_path: &str,
        property_path: &str,
        value: Value,
    ) -> Result<()> {
        self.impl_node_update_property(workspace, node_path, property_path, value)
            .await
    }

    async fn node_move(
        &self,
        workspace: &str,
        node_path: &str,
        new_parent_path: &str,
    ) -> Result<Value> {
        self.impl_node_move(workspace, node_path, new_parent_path)
            .await
    }

    async fn node_query(&self, workspace: &str, query: Value) -> Result<Vec<Value>> {
        self.impl_node_query(workspace, query).await
    }

    async fn node_get_children(
        &self,
        workspace: &str,
        parent_path: &str,
        limit: Option<u32>,
    ) -> Result<Vec<Value>> {
        self.impl_node_get_children(workspace, parent_path, limit)
            .await
    }

    async fn node_apply_child_order(
        &self,
        workspace: &str,
        parent_path: &str,
        source_branch: &str,
        target_branch: &str,
    ) -> Result<()> {
        self.require_own_branch(
            "raisin.nodes.applyChildOrder",
            &[source_branch, target_branch],
        )?;
        self.impl_node_apply_child_order(workspace, parent_path, source_branch, target_branch)
            .await
    }

    async fn node_reorder_child(
        &self,
        workspace: &str,
        parent_path: &str,
        child_name: &str,
        position: u32,
    ) -> Result<()> {
        self.impl_node_reorder_child(workspace, parent_path, child_name, position)
            .await
    }

    async fn node_move_child_relative(
        &self,
        workspace: &str,
        parent_path: &str,
        child_name: &str,
        reference_child_name: &str,
        before: bool,
    ) -> Result<()> {
        self.impl_node_move_child_relative(
            workspace,
            parent_path,
            child_name,
            reference_child_name,
            before,
        )
        .await
    }

    // ========== SQL Operations ==========

    async fn sql_query(&self, sql: &str, params: Vec<Value>) -> Result<Value> {
        self.impl_sql_query(sql, params).await
    }

    async fn sql_execute(&self, sql: &str, params: Vec<Value>) -> Result<i64> {
        self.impl_sql_execute(sql, params).await
    }

    // ========== HTTP Operations ==========

    async fn http_request(&self, method: &str, url: &str, options: Value) -> Result<Value> {
        // Reading is harmless; anything that writes to the outside world is not.
        if !matches!(method.to_ascii_uppercase().as_str(), "GET" | "HEAD") {
            self.refuse_on_sandbox("raisin.http (only GET and HEAD)")?;
        }
        self.impl_http_request(method, url, options).await
    }

    // ========== Plugin Bindings ==========

    async fn plugin_call(&self, method: &str, args: Value) -> Result<Value> {
        self.refuse_on_sandbox("raisin.plugins")?;
        // Trusted-core dispatch: look the method up in the registered plugin
        // handlers. NO network_policy gate — plugin bindings are the sanctioned
        // path to internal services (the callback holds the endpoint/creds).
        match self.callbacks.plugin_callbacks.get(method) {
            Some(cb) => {
                let ctx = crate::api::PluginCallContext {
                    tenant_id: self.context.tenant_id.clone(),
                    repo_id: self.context.repo_id.clone(),
                    branch: self.context.branch.clone(),
                    workspace_id: self.context.workspace_id.clone(),
                };
                cb(ctx, args).await
            }
            None => Err(raisin_error::Error::Validation(format!(
                "No plugin binding registered for '{}'",
                method
            ))),
        }
    }

    // ========== Event Operations ==========

    async fn emit_event(&self, event_type: &str, data: Value) -> Result<()> {
        if event_type.starts_with("conversation:") {
            self.refuse_on_sandbox("raisin.events.emit (conversation events)")?;
        }
        self.impl_emit_event(event_type, data).await
    }

    // ========== AI Operations ==========

    async fn ai_completion(&self, request: Value) -> Result<Value> {
        self.impl_ai_completion(request).await
    }

    async fn ai_list_models(&self) -> Result<Vec<Value>> {
        self.impl_ai_list_models().await
    }

    async fn ai_list_providers(&self) -> Result<Vec<Value>> {
        self.impl_ai_list_providers().await
    }

    async fn ai_get_default_model(&self, use_case: &str) -> Result<Option<String>> {
        self.impl_ai_get_default_model(use_case).await
    }

    async fn ai_embed(&self, request: Value) -> Result<Value> {
        self.impl_ai_embed(request).await
    }

    // ========== Resource Operations ==========

    async fn resource_get_binary(&self, storage_key: &str) -> Result<String> {
        self.impl_resource_get_binary(storage_key).await
    }

    async fn node_add_resource(
        &self,
        workspace: &str,
        node_path: &str,
        property_path: &str,
        upload_data: Value,
    ) -> Result<Value> {
        self.impl_node_add_resource(workspace, node_path, property_path, upload_data)
            .await
    }

    async fn asset_set_extraction(
        &self,
        workspace: &str,
        node_ref: &str,
        text: &str,
        options: Value,
    ) -> Result<Value> {
        self.impl_asset_set_extraction(workspace, node_ref, text, options)
            .await
    }

    async fn asset_reextract(&self, workspace: &str, node_ref: &str) -> Result<Value> {
        self.impl_asset_reextract(workspace, node_ref).await
    }

    async fn asset_public_url(&self, workspace: &str, path: &str, options: Value) -> Result<Value> {
        self.impl_asset_public_url(workspace, path, options).await
    }

    async fn asset_ensure_content(&self, workspace: &str, node_ref: &str) -> Result<Value> {
        self.impl_asset_ensure_content(workspace, node_ref).await
    }

    async fn asset_signed_url(
        &self,
        workspace: &str,
        node_ref: &str,
        options: Value,
    ) -> Result<Value> {
        self.impl_asset_signed_url(workspace, node_ref, options)
            .await
    }

    async fn pdf_process_from_storage(&self, storage_key: &str, options: Value) -> Result<Value> {
        self.impl_pdf_process_from_storage(storage_key, options)
            .await
    }

    // ========== Task Operations ==========

    async fn task_create(&self, request: Value) -> Result<Value> {
        self.impl_task_create(request).await
    }

    async fn task_update(&self, task_id: &str, updates: Value) -> Result<Value> {
        self.impl_task_update(task_id, updates).await
    }

    async fn task_complete(&self, task_id: &str, response: Value) -> Result<Value> {
        self.impl_task_complete(task_id, response).await
    }

    async fn task_query(&self, query: Value) -> Result<Vec<Value>> {
        self.impl_task_query(query).await
    }

    // ========== Function Operations ==========

    async fn function_execute(
        &self,
        function_path: &str,
        arguments: Value,
        context: super::FunctionExecuteContext,
    ) -> Result<Value> {
        self.impl_function_execute(function_path, arguments, context)
            .await
    }

    async fn function_call(&self, function_path: &str, arguments: Value) -> Result<Value> {
        self.impl_function_call(function_path, arguments).await
    }

    fn bind_function_path(&self, function_path: &str) {
        let _ = self.bound_function_path.set(function_path.to_string());
    }

    async fn function_call_pure(&self, function_path: &str, arguments: Value) -> Result<Value> {
        self.impl_function_call_pure(function_path, arguments).await
    }

    // ========== Flow Operations ==========

    async fn flow_run(&self, flow_path: &str, input: Value) -> Result<Value> {
        self.refuse_on_sandbox("raisin.flows.run")?;
        self.impl_flow_run(flow_path, input).await
    }

    // ========== Durable Agent Runs ==========

    async fn agent_runs_call(&self, method: &str, args: Value) -> Result<Value> {
        self.refuse_on_sandbox("raisin.agentRuns")?;
        self.impl_agent_runs_call(method, args).await
    }

    // ========== Node Development Surface ==========

    async fn node_dev_call(&self, method: &str, args: Value) -> Result<Value> {
        self.refuse_on_sandbox("raisin.nodeDev")?;
        self.impl_node_dev_call(method, args).await
    }

    // ========== Package Builds ==========

    async fn packages_call(&self, method: &str, args: Value) -> Result<Value> {
        self.refuse_on_sandbox("raisin.packages")?;
        self.impl_packages_call(method, args).await
    }

    // ========== Scheduled Invocation Operations ==========

    async fn scheduler_schedule(&self, request: Value) -> Result<Value> {
        self.refuse_on_sandbox("raisin.scheduler.schedule")?;
        self.impl_scheduler_schedule(request).await
    }

    async fn platform_hook(&self, name: &str, payload: Value) -> Result<Value> {
        self.refuse_on_sandbox("raisin.platform")?;
        self.impl_platform_hook(name, payload).await
    }

    async fn scheduler_cancel(&self, job_id_or_key: &str) -> Result<Value> {
        self.refuse_on_sandbox("raisin.scheduler.cancel")?;
        self.impl_scheduler_cancel(job_id_or_key).await
    }

    async fn scheduler_list(&self, filter: Value) -> Result<Value> {
        self.refuse_on_sandbox("raisin.scheduler.list")?;
        self.impl_scheduler_list(filter).await
    }

    async fn scheduler_get(&self, job_id_or_key: &str) -> Result<Value> {
        self.refuse_on_sandbox("raisin.scheduler.get")?;
        self.impl_scheduler_get(job_id_or_key).await
    }

    // ========== Branch Operations ==========

    async fn branch_diff(&self, branch: &str, base_branch: &str) -> Result<Value> {
        self.impl_branch_diff(branch, base_branch).await
    }

    async fn branch_compare(&self, branch: &str, base_branch: &str) -> Result<Value> {
        self.impl_branch_compare(branch, base_branch).await
    }

    async fn branch_reset(&self, branch: &str, from_branch: &str) -> Result<Value> {
        self.impl_branch_reset(branch, from_branch).await
    }

    async fn branch_copy_nodes(
        &self,
        source_branch: &str,
        target_branch: &str,
        opts: Value,
    ) -> Result<Value> {
        self.refuse_on_sandbox("raisin.branches.copyNodes")?;
        self.impl_branch_copy_nodes(source_branch, target_branch, opts)
            .await
    }

    // ========== Date/Time Operations ==========

    fn date_now(&self) -> String {
        self.impl_date_now()
    }

    fn date_timestamp(&self) -> i64 {
        self.impl_date_timestamp()
    }

    fn date_timestamp_millis(&self) -> i64 {
        self.impl_date_timestamp_millis()
    }

    fn date_parse(&self, date_str: &str, format: Option<&str>) -> Result<i64> {
        self.impl_date_parse(date_str, format)
    }

    fn date_format(&self, timestamp: i64, format: Option<&str>) -> Result<String> {
        self.impl_date_format(timestamp, format)
    }

    fn date_add_days(&self, timestamp: i64, days: i64) -> Result<i64> {
        self.impl_date_add_days(timestamp, days)
    }

    fn date_diff_days(&self, ts1: i64, ts2: i64) -> i64 {
        self.impl_date_diff_days(ts1, ts2)
    }

    fn date_to_zone(&self, timestamp: i64, time_zone: &str) -> Result<Value> {
        self.impl_date_to_zone(timestamp, time_zone)
    }

    fn date_from_zone(
        &self,
        year: i64,
        month: i64,
        day: i64,
        hour: i64,
        minute: i64,
        second: i64,
        time_zone: &str,
    ) -> Result<i64> {
        self.impl_date_from_zone(year, month, day, hour, minute, second, time_zone)
    }

    fn log(&self, level: &str, message: &str) {
        self.impl_log(level, message);
    }

    fn get_context(&self) -> Value {
        self.impl_get_context()
    }

    // ========== Transaction Operations ==========

    async fn tx_begin(&self) -> Result<String> {
        self.impl_tx_begin().await
    }

    async fn tx_commit(&self, tx_id: &str) -> Result<()> {
        self.impl_tx_commit(tx_id).await
    }

    async fn tx_rollback(&self, tx_id: &str) -> Result<()> {
        self.impl_tx_rollback(tx_id).await
    }

    async fn tx_set_actor(&self, tx_id: &str, actor: &str) -> Result<()> {
        self.impl_tx_set_actor(tx_id, actor).await
    }

    async fn tx_set_message(&self, tx_id: &str, message: &str) -> Result<()> {
        self.impl_tx_set_message(tx_id, message).await
    }

    async fn tx_create(
        &self,
        tx_id: &str,
        workspace: &str,
        parent_path: &str,
        data: Value,
    ) -> Result<Value> {
        self.impl_tx_create(tx_id, workspace, parent_path, data)
            .await
    }

    async fn tx_add(&self, tx_id: &str, workspace: &str, data: Value) -> Result<Value> {
        self.impl_tx_add(tx_id, workspace, data).await
    }

    async fn tx_put(&self, tx_id: &str, workspace: &str, data: Value) -> Result<()> {
        self.impl_tx_put(tx_id, workspace, data).await
    }

    async fn tx_upsert(&self, tx_id: &str, workspace: &str, data: Value) -> Result<()> {
        self.impl_tx_upsert(tx_id, workspace, data).await
    }

    async fn tx_create_deep(
        &self,
        tx_id: &str,
        workspace: &str,
        parent_path: &str,
        data: Value,
        parent_node_type: &str,
    ) -> Result<Value> {
        self.impl_tx_create_deep(tx_id, workspace, parent_path, data, parent_node_type)
            .await
    }

    async fn tx_upsert_deep(
        &self,
        tx_id: &str,
        workspace: &str,
        data: Value,
        parent_node_type: &str,
    ) -> Result<()> {
        self.impl_tx_upsert_deep(tx_id, workspace, data, parent_node_type)
            .await
    }

    async fn tx_update(&self, tx_id: &str, workspace: &str, path: &str, data: Value) -> Result<()> {
        self.impl_tx_update(tx_id, workspace, path, data).await
    }

    async fn tx_delete(&self, tx_id: &str, workspace: &str, path: &str) -> Result<()> {
        self.impl_tx_delete(tx_id, workspace, path).await
    }

    async fn tx_delete_by_id(&self, tx_id: &str, workspace: &str, id: &str) -> Result<()> {
        self.impl_tx_delete_by_id(tx_id, workspace, id).await
    }

    async fn tx_get(&self, tx_id: &str, workspace: &str, id: &str) -> Result<Option<Value>> {
        self.impl_tx_get(tx_id, workspace, id).await
    }

    async fn tx_get_by_path(
        &self,
        tx_id: &str,
        workspace: &str,
        path: &str,
    ) -> Result<Option<Value>> {
        self.impl_tx_get_by_path(tx_id, workspace, path).await
    }

    async fn tx_list_children(
        &self,
        tx_id: &str,
        workspace: &str,
        parent_path: &str,
    ) -> Result<Vec<Value>> {
        self.impl_tx_list_children(tx_id, workspace, parent_path)
            .await
    }

    async fn tx_move(
        &self,
        tx_id: &str,
        workspace: &str,
        node_path: &str,
        new_parent_path: &str,
    ) -> Result<Value> {
        self.impl_tx_move(tx_id, workspace, node_path, new_parent_path)
            .await
    }

    async fn tx_update_property(
        &self,
        tx_id: &str,
        workspace: &str,
        node_path: &str,
        property_path: &str,
        value: Value,
    ) -> Result<()> {
        self.impl_tx_update_property(tx_id, workspace, node_path, property_path, value)
            .await
    }

    // ========== Admin Escalation ==========

    fn allows_admin_escalation(&self) -> bool {
        self.context.allows_admin_escalation
    }

    // ========== Admin Node Operations ==========

    async fn admin_node_get(&self, workspace: &str, path: &str) -> Result<Option<Value>> {
        self.impl_admin_node_get(workspace, path).await
    }

    async fn admin_node_get_by_id(&self, workspace: &str, id: &str) -> Result<Option<Value>> {
        self.impl_admin_node_get_by_id(workspace, id).await
    }

    async fn admin_node_create(
        &self,
        workspace: &str,
        parent_path: &str,
        data: Value,
    ) -> Result<Value> {
        self.impl_admin_node_create(workspace, parent_path, data)
            .await
    }

    async fn admin_node_update(&self, workspace: &str, path: &str, data: Value) -> Result<Value> {
        self.impl_admin_node_update(workspace, path, data).await
    }

    async fn admin_node_delete(&self, workspace: &str, path: &str) -> Result<()> {
        self.impl_admin_node_delete(workspace, path).await
    }

    async fn admin_node_update_property(
        &self,
        workspace: &str,
        node_path: &str,
        property_path: &str,
        value: Value,
    ) -> Result<()> {
        self.impl_admin_node_update_property(workspace, node_path, property_path, value)
            .await
    }

    async fn admin_node_query(&self, workspace: &str, query: Value) -> Result<Vec<Value>> {
        self.impl_admin_node_query(workspace, query).await
    }

    async fn admin_node_get_children(
        &self,
        workspace: &str,
        parent_path: &str,
        limit: Option<u32>,
    ) -> Result<Vec<Value>> {
        self.impl_admin_node_get_children(workspace, parent_path, limit)
            .await
    }

    // ========== Admin SQL Operations ==========

    async fn admin_sql_query(&self, sql: &str, params: Vec<Value>) -> Result<Value> {
        self.impl_admin_sql_query(sql, params).await
    }

    // ========== Lock / Inventory Operations ==========

    async fn lock_acquire(
        &self,
        key: &str,
        ttl_ms: i64,
        owner: Option<String>,
    ) -> Result<Option<Value>> {
        self.impl_lock_acquire(key, ttl_ms, owner).await
    }

    async fn lock_release(&self, key: &str, token: i64) -> Result<bool> {
        self.impl_lock_release(key, token).await
    }

    async fn lock_renew(&self, key: &str, token: i64, ttl_ms: i64) -> Result<bool> {
        self.impl_lock_renew(key, token, ttl_ms).await
    }

    async fn inventory_claim(&self, pool: &str, n: i64, capacity: i64) -> Result<Option<Value>> {
        self.impl_inventory_claim(pool, n, capacity).await
    }

    async fn inventory_release(&self, pool: &str, n: i64) -> Result<i64> {
        self.impl_inventory_release(pool, n).await
    }

    // ========== Secret Operations ==========

    async fn secret_get(&self, spec: &str, version: Option<i64>) -> Result<String> {
        self.impl_secret_get(spec, version).await
    }

    async fn secret_resolve(&self, value: &str) -> Result<String> {
        self.impl_secret_resolve(value).await
    }

    async fn secret_put(&self, name: &str, value: &str) -> Result<Value> {
        self.impl_secret_put(name, value).await
    }

    async fn secret_list(&self) -> Result<Vec<Value>> {
        self.impl_secret_list().await
    }

    async fn secret_rotate(&self, name: &str, value: &str) -> Result<Value> {
        self.impl_secret_rotate(name, value).await
    }

    async fn secret_delete(&self, name: &str) -> Result<Value> {
        self.impl_secret_delete(name).await
    }

    // ========== Integration / Mount Operations ==========

    async fn integrations_sync_now(&self, mount_id: &str, mode: Option<&str>) -> Result<Value> {
        self.refuse_on_sandbox("raisin.integrations.syncNow")?;
        self.impl_integrations_sync_now(mount_id, mode).await
    }

    // ========== IMAP Operations ==========

    async fn imap_fetch_since(
        &self,
        conn: Value,
        since_uid: i64,
        opts: Option<Value>,
    ) -> Result<Value> {
        self.refuse_on_sandbox("raisin.imap")?;
        self.impl_imap_fetch_since(conn, since_uid, opts).await
    }

    async fn imap_list_mailboxes(&self, conn: Value) -> Result<Value> {
        self.refuse_on_sandbox("raisin.imap")?;
        self.impl_imap_list_mailboxes(conn).await
    }

    async fn imap_fetch_message(
        &self,
        conn: Value,
        uid: i64,
        opts: Option<Value>,
    ) -> Result<Value> {
        self.refuse_on_sandbox("raisin.imap")?;
        self.impl_imap_fetch_message(conn, uid, opts).await
    }

    // ========== Email (native transactional email) ==========

    async fn email_send(&self, message: Value) -> Result<Value> {
        self.refuse_on_sandbox("raisin.email.send")?;
        self.impl_email_send(message).await
    }

    async fn email_providers(&self) -> Result<Value> {
        self.impl_email_providers().await
    }

    // ========== Identities (tenant auth records) ==========

    async fn identity_find_by_email(&self, email: &str) -> Result<Option<Value>> {
        self.impl_identity_find_by_email(email).await
    }

    async fn identity_update(&self, id: &str, patch: Value) -> Result<Value> {
        self.refuse_on_sandbox("raisin.identities.update")?;
        self.impl_identity_update(id, patch).await
    }

    async fn identity_create(&self, email: &str, opts: Value) -> Result<Value> {
        self.refuse_on_sandbox("raisin.identities.create")?;
        self.impl_identity_create(email, opts).await
    }

    // ========== Crypto (native primitives) ==========

    async fn crypto_verify_jwt(&self, token: &str, opts: Value) -> Result<Value> {
        self.impl_crypto_verify_jwt(token, opts).await
    }

    async fn crypto_random_bytes(&self, n: u32) -> Result<String> {
        self.impl_crypto_random_bytes(n).await
    }

    async fn crypto_hash(&self, input: &str, alg: Option<&str>) -> Result<String> {
        self.impl_crypto_hash(input, alg).await
    }

    async fn crypto_generate_key_pair(&self, alg: Option<&str>) -> Result<Value> {
        self.impl_crypto_generate_key_pair(alg).await
    }

    async fn crypto_sign_jwt(
        &self,
        claims: Value,
        private_jwk: Value,
        opts: Value,
    ) -> Result<String> {
        self.impl_crypto_sign_jwt(claims, private_jwk, opts).await
    }

    // ========== Admin SQL (continued) ==========

    async fn admin_sql_execute(&self, sql: &str, params: Vec<Value>) -> Result<i64> {
        self.impl_admin_sql_execute(sql, params).await
    }
}

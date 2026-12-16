// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! FunctionApi trait definition
//!
//! This module defines the API surface exposed to user-defined functions.
//! The API mirrors the structure of raisin-client-js for familiarity.

use async_trait::async_trait;
use raisin_error::Result;
use serde_json::Value;

use super::callbacks::FunctionExecuteContext;

/// API surface exposed to functions
///
/// This trait defines all operations available to user-defined functions.
/// Implementations provide access to RaisinDB features in a sandboxed manner.
///
/// # JavaScript API Shape
///
/// In JavaScript functions, this is exposed as the `raisin` global object:
///
/// ```javascript
/// // Node operations
/// const node = await raisin.nodes.get("default", "/my-path");
/// await raisin.nodes.create("default", "/parent", { type: "Page", properties: {} });
/// await raisin.nodes.update("default", "/my-path", { properties: { title: "New" } });
/// await raisin.nodes.delete("default", "/my-path");
/// const nodes = await raisin.nodes.query("default", { node_type: "Page", limit: 10 });
///
/// // SQL operations
/// const result = await raisin.sql.query("SELECT * FROM nodes WHERE node_type = $1", ["Page"]);
/// const count = await raisin.sql.execute("UPDATE nodes SET properties = $1 WHERE id = $2", [props, id]);
///
/// // HTTP operations (allowlisted URLs only)
/// const response = await raisin.http.fetch("https://api.example.com/data", {
///     method: "POST",
///     body: { key: "value" },
///     headers: { "Authorization": "Bearer token" }
/// });
///
/// // AI operations
/// const response = await raisin.ai.completion({
///     model: "gpt-4o",
///     messages: [
///         { role: "system", content: "You are helpful" },
///         { role: "user", content: "Hello!" }
///     ],
///     temperature: 0.7,
///     max_tokens: 1000
/// });
/// const models = await raisin.ai.listModels();
/// const defaultModel = await raisin.ai.getDefaultModel("chat");
///
/// // Events
/// await raisin.events.emit("custom:event", { data: "value" });
///
/// // Logging
/// console.log("Info message");
/// console.error("Error message");
///
/// // Context
/// const tenant = raisin.context.tenant_id;
/// const branch = raisin.context.branch;
/// ```
#[async_trait]
pub trait FunctionApi: Send + Sync {
    // ========== Node Operations ==========

    /// Get a node by path
    async fn node_get(&self, workspace: &str, path: &str) -> Result<Option<Value>>;

    /// Get a node by ID
    async fn node_get_by_id(&self, workspace: &str, id: &str) -> Result<Option<Value>>;

    /// List a node's revision history (git-style "file history"), newest first.
    ///
    /// Returns an array of revision entries (`revision`, `updated_at`,
    /// `updated_by`, `deleted`). `limit` caps the number returned.
    async fn node_history(
        &self,
        workspace: &str,
        node_id: &str,
        limit: Option<u32>,
    ) -> Result<Vec<Value>>;

    /// Create a new node
    async fn node_create(&self, workspace: &str, parent_path: &str, data: Value) -> Result<Value>;

    /// Update a node
    async fn node_update(&self, workspace: &str, path: &str, data: Value) -> Result<Value>;

    /// Delete a node
    async fn node_delete(&self, workspace: &str, path: &str) -> Result<()>;

    /// Update a specific property on a node by path
    async fn node_update_property(
        &self,
        workspace: &str,
        node_path: &str,
        property_path: &str,
        value: Value,
    ) -> Result<()>;

    /// Move a node to a new parent path
    async fn node_move(
        &self,
        workspace: &str,
        node_path: &str,
        new_parent_path: &str,
    ) -> Result<Value>;

    /// Query nodes
    async fn node_query(&self, workspace: &str, query: Value) -> Result<Vec<Value>>;

    /// Get children of a node
    async fn node_get_children(
        &self,
        workspace: &str,
        parent_path: &str,
        limit: Option<u32>,
    ) -> Result<Vec<Value>>;

    /// Replay a parent's child order from `source_branch` onto `target_branch`.
    ///
    /// Used by selective publish flows to carry node sibling-order across
    /// branches (a per-node SQL UPSERT publish never touches the ordering index).
    async fn node_apply_child_order(
        &self,
        workspace: &str,
        parent_path: &str,
        source_branch: &str,
        target_branch: &str,
    ) -> Result<()>;

    /// Move a child to a position among its siblings (editorial ordering).
    ///
    /// Positions are 0-based and a position past the end appends. The ordering
    /// index owns the fractional order key — callers name a position, not a key.
    ///
    /// `before`/`after` name a sibling to sit next to instead of an index; see
    /// [`Self::node_move_child_relative`].
    async fn node_reorder_child(
        &self,
        workspace: &str,
        parent_path: &str,
        child_name: &str,
        position: u32,
    ) -> Result<()>;

    /// Move a child so it sits immediately before or after a named sibling.
    ///
    /// `before` selects which side: `true` places `child_name` before
    /// `reference_child_name`, `false` after it.
    async fn node_move_child_relative(
        &self,
        workspace: &str,
        parent_path: &str,
        child_name: &str,
        reference_child_name: &str,
        before: bool,
    ) -> Result<()>;

    // ========== SQL Operations ==========

    /// Execute a SQL query and return results
    async fn sql_query(&self, sql: &str, params: Vec<Value>) -> Result<Value>;

    /// Execute a SQL statement (INSERT, UPDATE, DELETE)
    async fn sql_execute(&self, sql: &str, params: Vec<Value>) -> Result<i64>;

    // ========== HTTP Operations ==========

    /// Make an HTTP request to an allowlisted URL
    async fn http_request(&self, method: &str, url: &str, options: Value) -> Result<Value>;

    // ========== Plugin Bindings ==========

    /// Dispatch a `raisin.<ns>.<method>` call contributed by a registered
    /// [`crate::plugin::FunctionBindingPlugin`]. `method` is the logical
    /// `"<ns>.<method>"` name and `args` is the guest's positional-args JSON
    /// array. Default: no plugin bound → error. Runs in trusted core and is NOT
    /// subject to the tenant `network_policy`.
    async fn plugin_call(&self, method: &str, _args: Value) -> Result<Value> {
        Err(raisin_error::Error::Validation(format!(
            "No plugin binding registered for '{}'",
            method
        )))
    }

    // ========== Event Operations ==========

    /// Emit a custom event
    async fn emit_event(&self, event_type: &str, data: Value) -> Result<()>;

    // ========== AI Operations ==========

    /// Call AI completion
    async fn ai_completion(&self, request: Value) -> Result<Value>;

    /// List available AI models
    async fn ai_list_models(&self) -> Result<Vec<Value>>;

    /// List the tenant's configured AI providers (slug, kind, enabled, model count)
    async fn ai_list_providers(&self) -> Result<Vec<Value>>;

    /// Get default model for a use case
    async fn ai_get_default_model(&self, use_case: &str) -> Result<Option<String>>;

    /// Generate embeddings for text or image input
    async fn ai_embed(&self, request: Value) -> Result<Value>;

    // ========== Resource Operations ==========

    /// Get binary data from storage by key
    async fn resource_get_binary(&self, storage_key: &str) -> Result<String>;

    /// Upload and attach a resource to a node property
    async fn node_add_resource(
        &self,
        workspace: &str,
        node_path: &str,
        property_path: &str,
        upload_data: Value,
    ) -> Result<Value>;

    // ========== PDF Operations ==========

    /// Process a PDF file from storage (storage-key based, no base64 overhead)
    async fn pdf_process_from_storage(&self, storage_key: &str, options: Value) -> Result<Value>;

    /// Store an EXTRACTION ARTIFACT for text produced above this process.
    ///
    /// The landing place for a format core cannot read — a `.docx` converted to
    /// markdown by a media plugin. The extraction properties are engine-owned,
    /// so a function cannot write them directly; this is the sanctioned door,
    /// and it is narrow on purpose: it takes the text and nothing else that
    /// core already knows. The fingerprint is computed server-side (a second
    /// producer of it is a re-extraction loop) and chunking is left to the
    /// ordinary `node:updated` indexing path (a second chunker would have to
    /// reproduce the index id grammar).
    ///
    /// Default: not configured. A build without the callback says so rather
    /// than reporting a success that stored nothing.
    async fn asset_set_extraction(
        &self,
        _workspace: &str,
        _node_ref: &str,
        _text: &str,
        _options: Value,
    ) -> Result<Value> {
        Err(raisin_error::Error::Validation(
            "Asset extraction writeback is not configured on this server".to_string(),
        ))
    }

    /// Clear an asset's extraction record so the pipeline reads it again.
    ///
    /// # Why this needs a server primitive at all
    ///
    /// Re-running extraction means re-opening the enqueue gate, which compares
    /// the stored `__extract_fingerprint` against the binary. That property is
    /// SHIELDED (`is_shielded_property_key`): the write path preserves it
    /// against every actor but the extractor, precisely so a client cannot
    /// claim a binary was read when it was not. So a function cannot clear it
    /// by writing the node — the write silently keeps the old value and the
    /// gate stays shut.
    ///
    /// Clearing it here, as the extraction actor, lets the ordinary
    /// `node:updated` path re-enqueue exactly as a fresh upload would.
    ///
    /// Default: not configured, so a build without the callback says so rather
    /// than reporting a success that changed nothing.
    async fn asset_reextract(&self, _workspace: &str, _node_ref: &str) -> Result<Value> {
        Err(raisin_error::Error::Validation(
            "Asset re-extraction is not configured on this server".to_string(),
        ))
    }

    /// Mint a signed, absolute URL for an asset's bytes.
    ///
    /// # Why the engine mints it
    ///
    /// The alternative is `getBinary()` plus base64, which holds the buffer,
    /// its base64 expansion and the JS string in the isolate at once — three
    /// copies of the file, and a 1.5 MB video was enough to end a production
    /// run with `[JS] out of memory`. With a URL the bytes stream server-side
    /// and never enter the isolate.
    ///
    /// A function cannot mint it itself: `raisin.http.fetch` refuses loopback
    /// for every function, so it cannot call this server's own `raisin:sign`
    /// endpoint, and relaxing that would open the address space for all tenant
    /// code rather than for us.
    ///
    /// # What it grants
    ///
    /// A bearer grant on ONE asset property for a short window. RLS is applied
    /// at mint time against the calling function's auth context, so it never
    /// exceeds what that caller can already read; a node the caller cannot see
    /// answers `NotFound`, identically to one that does not exist.
    ///
    /// Default: not configured, so a build without the callback says so rather
    /// than returning a URL nobody signed.
    async fn asset_signed_url(
        &self,
        _workspace: &str,
        _node_ref: &str,
        _options: Value,
    ) -> Result<Value> {
        Err(raisin_error::Error::Validation(
            "Signed asset URLs are not configured on this server".to_string(),
        ))
    }

    /// The anonymous address of a PUBLISHED asset on this tenant's public
    /// origin: `{ url, origin, repo, branch, workspace, path }`.
    ///
    /// The origin is operator configuration keyed by the tenant (never a
    /// request header or caller input), the branch is `publish` unless the
    /// operator widens it, and the answer is identical for every caller.
    /// Fails closed when the server has no public origin configured.
    async fn asset_public_url(
        &self,
        _workspace: &str,
        _path: &str,
        _options: Value,
    ) -> Result<Value> {
        Err(raisin_error::Error::Validation(
            "Public asset URLs are not configured on this server".to_string(),
        ))
    }

    /// Ensure a mount-owned asset's bytes are held locally, fetching if not.
    ///
    /// A virtual mount syncs metadata only and a cached copy expires once
    /// nothing needs it, so a healthy mounted document routinely has no `file`.
    /// This is what makes `resource.getBinary()` work on one anyway — it is
    /// called by the wrapper when the property is missing, NOT by function
    /// authors, so reading a mounted asset stays identical to reading a local
    /// one.
    ///
    /// Idempotent and cheap when the bytes are already there: the engine
    /// answers `already_present` without calling the provider.
    async fn asset_ensure_content(&self, _workspace: &str, _node_ref: &str) -> Result<Value> {
        Err(raisin_error::Error::Validation(
            "Mount content fetch is not configured on this server".to_string(),
        ))
    }

    // ========== Task Operations ==========

    /// Create a human task in a user's inbox (fire-and-forget)
    async fn task_create(&self, request: Value) -> Result<Value>;

    /// Update a task
    async fn task_update(&self, task_id: &str, updates: Value) -> Result<Value>;

    /// Complete a task with a response
    async fn task_complete(&self, task_id: &str, response: Value) -> Result<Value>;

    /// Query tasks
    async fn task_query(&self, query: Value) -> Result<Vec<Value>>;

    // ========== Function Operations ==========

    /// Execute another function with tool call lifecycle management
    async fn function_execute(
        &self,
        function_path: &str,
        arguments: Value,
        context: FunctionExecuteContext,
    ) -> Result<Value>;

    /// Call another function directly (function-to-function calls)
    async fn function_call(&self, function_path: &str, arguments: Value) -> Result<Value>;

    /// Tell the API which function node it runs for. The executor calls this
    /// for every execution (`FunctionExecutor::execute`), whatever the
    /// transport built the API: HTTP/WS invoke, webhook and MCP build theirs
    /// without the node path, and a nested `raisin.functions.call` would then
    /// name no calling function (`context.caller.caller_function`), for a
    /// WebAssembly caller as for any other. The first path bound wins.
    fn bind_function_path(&self, _function_path: &str) {}

    /// Call an ISOLATED function (`execution: isolated` on its node) with no
    /// identity and no host calls at all (`raisin.functions.callPure`). The
    /// callee sees nothing but `arguments`.
    async fn function_call_pure(&self, function_path: &str, arguments: Value) -> Result<Value>;

    // ========== Flow Operations ==========

    /// Start a `raisin:Flow` by path (fire-and-forget).
    ///
    /// Returns `{ instance_id, job_id, status: "queued" }` - the flow runs
    /// asynchronously via the job system; poll the flow instance API to
    /// observe progress.
    async fn flow_run(&self, flow_path: &str, input: Value) -> Result<Value> {
        let _ = input;
        Err(raisin_error::Error::Validation(format!(
            "Flow execution is not available in this runtime (flow: {})",
            flow_path
        )))
    }

    // ========== Durable Agent Runs ==========

    /// `raisin.agent_runs.*`: create, read, read events of, and control a
    /// durable agent run in this function's repository, as the function's
    /// caller. `method` is one of `create | get | events | control |
    /// deliver`; `args` is that call's request object (the same shapes as
    /// `/api/agent-runs`).
    async fn agent_runs_call(&self, method: &str, args: Value) -> Result<Value> {
        let _ = args;
        Err(raisin_error::Error::Validation(format!(
            "Agent runs are not available in this runtime (agent_runs.{method})"
        )))
    }

    // ========== Node Development Surface ==========

    /// `raisin.node_dev.*`: typed stat/list/read/diff/watch, atomic
    /// changesets (dry_run/propose/commit/discard/apply) and branch
    /// fork/diff/merge/discard over this repository's node hierarchy, as the
    /// function's caller. `method` is one of
    /// `raisin_core::services::node_dev::dispatch::METHODS`; `args` is the
    /// request object (the same shapes as `/api/node-dev`).
    async fn node_dev_call(&self, method: &str, args: Value) -> Result<Value> {
        let _ = args;
        Err(raisin_error::Error::Validation(format!(
            "The node-development surface is not available in this runtime (node_dev.{method})"
        )))
    }

    // ========== Package Builds ==========

    /// `raisin.packages.*`: start, cancel or query a streaming package build
    /// (`createFromSelection`, `cancel`, `status`). See
    /// `raisin_rocksdb::package_build::call` for the request and result
    /// shapes.
    async fn packages_call(&self, method: &str, args: Value) -> Result<Value> {
        let _ = args;
        Err(raisin_error::Error::Validation(format!(
            "engine_unsupported: package builds are not available in this runtime (method: {method})"
        )))
    }

    // ========== Scheduled Invocation Operations ==========

    /// Schedule a one-shot invocation of a function or flow at a fixed time.
    ///
    /// `request`: `{ targetKind, targetPath, input?, runAt (RFC3339),
    /// externalKey?, branch?, workspace?, maxRetries? }`.
    /// Returns `{ job_id, invocation_id, status: "scheduled", run_at }`.
    async fn scheduler_schedule(&self, request: Value) -> Result<Value> {
        let _ = request;
        Err(raisin_error::Error::Validation(
            "Scheduled invocations are not available in this runtime".to_string(),
        ))
    }

    /// Fire an operator-configured platform hook (`[platform.hooks.<name>]`).
    ///
    /// Returns `{ ok, status, body }`.
    async fn platform_hook(&self, name: &str, payload: Value) -> Result<Value> {
        let _ = payload;
        Err(raisin_error::Error::Validation(format!(
            "Platform hooks are not available in this runtime (hook: {})",
            name
        )))
    }

    /// Cancel a pending scheduled invocation by job id or external key.
    ///
    /// Returns `{ job_id, status: "cancelled" }`.
    async fn scheduler_cancel(&self, job_id_or_key: &str) -> Result<Value> {
        Err(raisin_error::Error::Validation(format!(
            "Scheduled invocations are not available in this runtime (id: {})",
            job_id_or_key
        )))
    }

    /// List this repository's scheduled invocations.
    ///
    /// `filter`: `{ externalKey?, status? }`. Returns `{ invocations: [...] }`.
    async fn scheduler_list(&self, filter: Value) -> Result<Value> {
        let _ = filter;
        Err(raisin_error::Error::Validation(
            "Scheduled invocations are not available in this runtime".to_string(),
        ))
    }

    /// Fetch a single scheduled invocation by job id or external key.
    async fn scheduler_get(&self, job_id_or_key: &str) -> Result<Value> {
        Err(raisin_error::Error::Validation(format!(
            "Scheduled invocations are not available in this runtime (id: {})",
            job_id_or_key
        )))
    }

    // ========== Branch Operations ==========

    /// Per-node diff of `branch` relative to `base_branch`'s merge-base.
    ///
    /// Returns `{ common_ancestor, added: [...], modified: [...], deleted: [...] }`
    /// where each entry is `{ node_id, workspace, path, operation, translation_locale? }`.
    async fn branch_diff(&self, branch: &str, base_branch: &str) -> Result<Value> {
        let _ = base_branch;
        Err(raisin_error::Error::Validation(format!(
            "Branch diff is not available in this runtime (branch: {})",
            branch
        )))
    }

    /// Branch divergence (ahead/behind counts) of `branch` relative to `base_branch`.
    ///
    /// Returns `{ ahead, behind, common_ancestor }`.
    async fn branch_compare(&self, branch: &str, base_branch: &str) -> Result<Value> {
        let _ = base_branch;
        Err(raisin_error::Error::Validation(format!(
            "Branch compare is not available in this runtime (branch: {})",
            branch
        )))
    }

    /// Copy a node set from `source_branch` onto `target_branch`, preserving
    /// node ids, in one atomic commit (branch promotion).
    ///
    /// `opts`: `{ workspace, roots: [paths], recursive?, deleteMissing? }`.
    /// Returns `{ copied, deleted, revision, changes: [...] }`.
    async fn branch_copy_nodes(
        &self,
        source_branch: &str,
        target_branch: &str,
        opts: Value,
    ) -> Result<Value> {
        let _ = (target_branch, opts);
        Err(raisin_error::Error::Validation(format!(
            "Branch node copy is not available in this runtime (branch: {})",
            source_branch
        )))
    }

    /// Reset an agent sandbox branch to another branch's current state (its
    /// data and head together). System callers only, and only for
    /// `agent_sandbox/*` targets. Returns the branch record.
    async fn branch_reset(&self, branch: &str, from_branch: &str) -> Result<Value> {
        let _ = from_branch;
        Err(raisin_error::Error::Validation(format!(
            "Branch reset is not available in this runtime (branch: {})",
            branch
        )))
    }

    // ========== Transaction Operations ==========

    /// Begin a new transaction, returns transaction ID
    async fn tx_begin(&self) -> Result<String>;

    /// Commit a transaction
    async fn tx_commit(&self, tx_id: &str) -> Result<()>;

    /// Rollback a transaction
    async fn tx_rollback(&self, tx_id: &str) -> Result<()>;

    /// Set actor for a transaction
    async fn tx_set_actor(&self, tx_id: &str, actor: &str) -> Result<()>;

    /// Set message for a transaction
    async fn tx_set_message(&self, tx_id: &str, message: &str) -> Result<()>;

    /// Create a node within a transaction (auto-generates ID, builds path from parent+name)
    async fn tx_create(
        &self,
        tx_id: &str,
        workspace: &str,
        parent_path: &str,
        data: Value,
    ) -> Result<Value>;

    /// Add a node within a transaction (uses provided path, auto-generates ID if missing)
    async fn tx_add(&self, tx_id: &str, workspace: &str, data: Value) -> Result<Value>;

    /// Put a node within a transaction (create or update by ID)
    async fn tx_put(&self, tx_id: &str, workspace: &str, data: Value) -> Result<()>;

    /// Upsert a node within a transaction (create or update by PATH)
    async fn tx_upsert(&self, tx_id: &str, workspace: &str, data: Value) -> Result<()>;

    /// Create a node within a transaction with deep parent creation
    async fn tx_create_deep(
        &self,
        tx_id: &str,
        workspace: &str,
        parent_path: &str,
        data: Value,
        parent_node_type: &str,
    ) -> Result<Value>;

    /// Upsert a node within a transaction with deep parent creation
    async fn tx_upsert_deep(
        &self,
        tx_id: &str,
        workspace: &str,
        data: Value,
        parent_node_type: &str,
    ) -> Result<()>;

    /// Update a node within a transaction
    async fn tx_update(&self, tx_id: &str, workspace: &str, path: &str, data: Value) -> Result<()>;

    /// Delete a node by path within a transaction
    async fn tx_delete(&self, tx_id: &str, workspace: &str, path: &str) -> Result<()>;

    /// Delete a node by ID within a transaction
    async fn tx_delete_by_id(&self, tx_id: &str, workspace: &str, id: &str) -> Result<()>;

    /// Get a node by ID within a transaction
    async fn tx_get(&self, tx_id: &str, workspace: &str, id: &str) -> Result<Option<Value>>;

    /// Get a node by path within a transaction
    async fn tx_get_by_path(
        &self,
        tx_id: &str,
        workspace: &str,
        path: &str,
    ) -> Result<Option<Value>>;

    /// List children within a transaction
    async fn tx_list_children(
        &self,
        tx_id: &str,
        workspace: &str,
        parent_path: &str,
    ) -> Result<Vec<Value>>;

    /// Move a node to a new parent within a transaction
    async fn tx_move(
        &self,
        tx_id: &str,
        workspace: &str,
        node_path: &str,
        new_parent_path: &str,
    ) -> Result<Value>;

    /// Update a specific property on a node within a transaction
    async fn tx_update_property(
        &self,
        tx_id: &str,
        workspace: &str,
        node_path: &str,
        property_path: &str,
        value: Value,
    ) -> Result<()>;

    // ========== Date/Time Operations ==========

    /// Get current UTC datetime as ISO 8601 string
    fn date_now(&self) -> String;

    /// Get current Unix timestamp in seconds
    fn date_timestamp(&self) -> i64;

    /// Get current Unix timestamp in milliseconds
    fn date_timestamp_millis(&self) -> i64;

    /// Parse a date string to Unix timestamp
    fn date_parse(&self, date_str: &str, format: Option<&str>) -> Result<i64>;

    /// Format a Unix timestamp to string
    fn date_format(&self, timestamp: i64, format: Option<&str>) -> Result<String>;

    /// Add days to a timestamp
    fn date_add_days(&self, timestamp: i64, days: i64) -> Result<i64>;

    /// Get difference in days between two timestamps
    fn date_diff_days(&self, ts1: i64, ts2: i64) -> i64;

    /// Wall-clock fields of an instant, in a named IANA zone.
    ///
    /// The sandbox has no `Intl` — measured, it is simply `undefined` — so a
    /// function cannot convert between UTC and a zone on its own, and anything
    /// scheduled "at 09:00" was really being scheduled at 09:00 UTC. That is
    /// wrong by an hour or two for most of the world and wrong TWICE A YEAR by a
    /// different amount, which is the part a fixed stored offset cannot fix.
    ///
    /// The host already depends on `chrono-tz` for exactly this (calendar
    /// recurrence expands "every Tuesday 09:00 Europe/Zurich" correctly across
    /// DST); this exposes the same knowledge to functions.
    ///
    /// Returns `{ year, month, day, hour, minute, second, weekday,
    /// offset_minutes }` — `weekday` 0=Sunday, `offset_minutes` east of UTC.
    fn date_to_zone(&self, _timestamp: i64, _time_zone: &str) -> Result<Value> {
        Err(raisin_error::Error::internal(
            "date.toZone is not available in this runtime",
        ))
    }

    /// The UTC instant for a wall-clock time in a named IANA zone.
    ///
    /// The inverse of [`Self::date_to_zone`], and the half a scheduler needs:
    /// "the next 09:00 in Europe/Zurich" is a wall-clock intention that only
    /// becomes an instant once the zone's offset on THAT DATE is known.
    ///
    /// A wall-clock time that does not exist (the hour skipped when clocks go
    /// forward) resolves to the instant the clock jumps to; one that happens
    /// twice (the repeated hour in autumn) resolves to the FIRST occurrence.
    /// Both are choices rather than errors: a daily rule must fire on the day
    /// the clocks change, not refuse.
    fn date_from_zone(
        &self,
        _year: i64,
        _month: i64,
        _day: i64,
        _hour: i64,
        _minute: i64,
        _second: i64,
        _time_zone: &str,
    ) -> Result<i64> {
        Err(raisin_error::Error::internal(
            "date.fromZone is not available in this runtime",
        ))
    }

    // ========== Logging ==========

    /// Log a message
    fn log(&self, level: &str, message: &str);

    // ========== Context ==========

    /// Get the current execution context
    fn get_context(&self) -> Value;

    // ========== Admin Escalation ==========

    /// Check if this function is allowed to escalate to admin context.
    fn allows_admin_escalation(&self) -> bool;

    // ========== Admin Node Operations ==========

    /// Get a node by path (admin context - bypasses RLS)
    async fn admin_node_get(&self, workspace: &str, path: &str) -> Result<Option<Value>>;

    /// Get a node by ID (admin context - bypasses RLS)
    async fn admin_node_get_by_id(&self, workspace: &str, id: &str) -> Result<Option<Value>>;

    /// Create a new node (admin context - bypasses permission checks)
    async fn admin_node_create(
        &self,
        workspace: &str,
        parent_path: &str,
        data: Value,
    ) -> Result<Value>;

    /// Update a node (admin context - bypasses permission checks)
    async fn admin_node_update(&self, workspace: &str, path: &str, data: Value) -> Result<Value>;

    /// Delete a node (admin context - bypasses permission checks)
    async fn admin_node_delete(&self, workspace: &str, path: &str) -> Result<()>;

    /// Update a property (admin context - bypasses permission checks)
    async fn admin_node_update_property(
        &self,
        workspace: &str,
        node_path: &str,
        property_path: &str,
        value: Value,
    ) -> Result<()>;

    /// Query nodes (admin context - bypasses RLS)
    async fn admin_node_query(&self, workspace: &str, query: Value) -> Result<Vec<Value>>;

    /// Get children of a node (admin context - bypasses RLS)
    async fn admin_node_get_children(
        &self,
        workspace: &str,
        parent_path: &str,
        limit: Option<u32>,
    ) -> Result<Vec<Value>>;

    // ========== Admin SQL Operations ==========

    /// Execute a SQL query (admin context - bypasses RLS)
    async fn admin_sql_query(&self, sql: &str, params: Vec<Value>) -> Result<Value>;

    /// Execute a SQL statement (admin context - bypasses permission checks)
    async fn admin_sql_execute(&self, sql: &str, params: Vec<Value>) -> Result<i64>;

    // ========== Lock / Inventory Operations ==========

    /// Try once to acquire a lease-lock on `key`. Returns the lock guard
    /// (`{ key, token, expires_at_ms }`) on success or `None` if held.
    async fn lock_acquire(
        &self,
        key: &str,
        ttl_ms: i64,
        owner: Option<String>,
    ) -> Result<Option<Value>>;

    /// Release a lease-lock held with the given fencing `token`. Returns whether
    /// the lock was actually released (false if already gone / not owner).
    async fn lock_release(&self, key: &str, token: i64) -> Result<bool>;

    /// Renew (extend) a lease-lock held with `token`. Returns false if the lease
    /// was already lost.
    async fn lock_renew(&self, key: &str, token: i64, ttl_ms: i64) -> Result<bool>;

    /// Atomically claim `n` units from inventory `pool` (seeded to `capacity` on
    /// first touch). Returns `{ remaining }` on success or `None` if sold out.
    async fn inventory_claim(&self, pool: &str, n: i64, capacity: i64) -> Result<Option<Value>>;

    /// Return `n` units to inventory `pool`. Returns the new remaining count.
    async fn inventory_release(&self, pool: &str, n: i64) -> Result<i64>;

    // ========== Secret Operations ==========

    /// Read a secret's plaintext.
    ///
    /// `spec` is EITHER a bare name (`"stripe_key"`) or a full reference
    /// (`"secret://node/01H8XY/api_key@1"`). The reference form is what the
    /// primary use case hands the caller: a node property in an
    /// `encrypted: true` field stores the reference, node reads never resolve
    /// it, so the function passes that exact string straight back here. Parsing
    /// goes through [`raisin_models::secret_ref`], never a hand-rolled split —
    /// a name may itself contain `@`.
    ///
    /// A version pinned in the reference is honoured. Passing an explicit
    /// `version` argument AS WELL is an error, not a precedence question: two
    /// stated versions cannot both be satisfied, and silently picking either
    /// could return a value an old node revision never held. Every call is
    /// gated by the
    /// function's [`SecretPolicy`](crate::types::SecretPolicy) on the PARSED
    /// name, BEFORE the store is touched, so the two spellings of one secret
    /// cannot get different answers. A denial is a hard error naming the secret
    /// — never an empty result a caller could mistake for "no such secret".
    ///
    /// The returned plaintext is the caller's to handle; it is never logged.
    async fn secret_get(&self, spec: &str, version: Option<i64>) -> Result<String>;

    /// Resolve a property value that MAY be a `secret://` reference.
    ///
    /// Returns the plaintext when `value` is a reference, and `value` unchanged
    /// when it is not — so a connector config field that is a literal on one
    /// deployment and a vaulted reference on another is consumed the same way.
    /// A reference that fails to resolve is an ERROR, never the input echoed
    /// back: that fallback would send the literal text `secret://stripe_key` to
    /// a provider as a credential.
    async fn secret_resolve(&self, value: &str) -> Result<String>;

    /// Append a new version of `name` and return `{ name, version }`.
    ///
    /// `name` accepts the reference spelling too, but a PINNED reference is
    /// refused: a write always appends, so `secret://k@1` cannot mean what it
    /// says. Never overwrites — a prior version stays readable through a pinned
    /// reference forever.
    async fn secret_put(&self, name: &str, value: &str) -> Result<Value>;

    /// Metadata for the newest version of every secret this function may see.
    ///
    /// Returns [`SecretMetadata`](raisin_rocksdb::secret_store::SecretMetadata)
    /// shapes — name, version, timestamps, tombstone flag — and NEVER ciphertext
    /// or plaintext. Filtered to names the policy allows, so a function cannot
    /// enumerate credentials it may not read.
    async fn secret_list(&self) -> Result<Vec<Value>>;

    /// Append a new version of `name`, stamped as a rotation. Returns
    /// `{ name, version }`. Anything holding a pinned `secret://name@N` keeps
    /// resolving to the old version.
    async fn secret_rotate(&self, name: &str, value: &str) -> Result<Value>;

    /// Append a tombstone for `name`. Prior versions stay readable through a
    /// pinned reference (MVCC time-travel reads depend on it). Returns
    /// `{ name, version }` — the tombstone's ordinal.
    async fn secret_delete(&self, name: &str) -> Result<Value>;

    // ========== Integration / Mount Operations ==========

    /// Trigger a "sync now" for a virtual mount (connector).
    ///
    /// Enqueues a one-shot `VirtualMountSync` job for `mount_id`, deduped per
    /// mount so a webhook storm collapses into a single in-flight sync. `mode`
    /// defaults to `"delta"` (pass `"full"` for a full re-sync).
    ///
    /// Returns `{ "job_id": String|null, "status": "queued"|"already_running" }`;
    /// `job_id` is `null` when an in-flight sync deduped the request.
    async fn integrations_sync_now(&self, mount_id: &str, mode: Option<&str>) -> Result<Value>;

    // ========== IMAP Operations (native protocol binding) ==========

    /// Fetch messages newer than a UID cursor from an IMAP mailbox.
    ///
    /// `conn` is `{ host, port, tls, username, password }` (password may be an
    /// app password or an OAuth2 access token — never logged). `since_uid` is
    /// the last-seen UID; only messages with a strictly greater UID are
    /// returned. `opts` may carry `{ mailbox?: string, limit?: number }`
    /// (mailbox defaults to `INBOX`, limit defaults to 200 and is hard-capped).
    ///
    /// Returns `{ messages: [...], highestUid, uidvalidity }`. The connection's
    /// host:port MUST be authorized by the function's network policy; an
    /// unauthorized host is refused before any socket is opened.
    async fn imap_fetch_since(
        &self,
        conn: Value,
        since_uid: i64,
        opts: Option<Value>,
    ) -> Result<Value>;

    /// List all mailboxes (folders) on an IMAP account. See
    /// [`imap_fetch_since`](Self::imap_fetch_since) for `conn` and policy rules.
    async fn imap_list_mailboxes(&self, conn: Value) -> Result<Value>;

    /// Fetch one full message by UID (headers, text, html, flags). `opts` may
    /// carry `{ mailbox?: string }`. See [`imap_fetch_since`](Self::imap_fetch_since)
    /// for `conn` and policy rules.
    async fn imap_fetch_message(&self, conn: Value, uid: i64, opts: Option<Value>)
        -> Result<Value>;

    // ========== Email Operations (native transactional email) ==========

    /// Send one transactional email through the tenant's configured provider.
    ///
    /// `message` is `{ to, subject, text, html?, provider? }` (`to` is one
    /// address or an array of them). The SENDER is not part of it: `from`,
    /// `reply_to` and the provider credential come from the tenant's
    /// `raisin:EmailConfig` node at `/config/email` in `raisin:system`, so a
    /// function cannot send as an address the tenant has not verified.
    ///
    /// `provider` names one of the tenant's configured senders (see
    /// [`email_providers`]); omitting it uses the tenant's default, which is
    /// what system mail such as the magic link does. An unknown name is an
    /// error, never a fall-back to the default — a typo must not silently move
    /// mail onto another account.
    ///
    /// Returns the receipt `{ message_id, provider, sender }` — the provider
    /// ACCEPTED the message; delivery is a later, separate event. Sending is
    /// refused (before any socket is opened) when email is not configured, not
    /// enabled, or the function's `secret_policy` does not grant the credential
    /// the config references.
    ///
    /// [`email_providers`]: Self::email_providers
    async fn email_send(&self, message: Value) -> Result<Value>;

    /// List the tenant's configured email senders.
    ///
    /// Returns `{ enabled, providers: [{ name, provider, from_address,
    /// enabled, default }] }` so a function can discover what it may name
    /// instead of hardcoding a string it cannot verify. Deliberately carries no
    /// credential and no `credential_ref`: a function that may send does not
    /// thereby get to enumerate the secret store.
    async fn email_providers(&self) -> Result<Value>;

    // ========== Identities (tenant auth records, not raisin:User nodes) ==========

    /// Look up a tenant identity by email.
    ///
    /// The address is normalised (trimmed, lowercased) before the lookup.
    /// Returns `{ id, email, email_verified, display_name, has_password }` or
    /// `None`. Gated by the function's
    /// [`IdentityPolicy`](crate::types::IdentityPolicy), which denies by
    /// default; a denial is a hard error naming the policy block that grants
    /// it — never `None`, which would read as "no such account".
    async fn identity_find_by_email(&self, email: &str) -> Result<Option<Value>>;

    /// Change an identity's `email`, `password` and/or `display_name`.
    ///
    /// `patch` is `{ email?, password?, display_name? }`. A new email is
    /// normalised and, if another identity already holds it, refused with
    /// `[identities:email_taken]`. A password gives an identity local
    /// credentials (so an account created by magic link can sign in with a
    /// password afterwards). `email_verified` is NOT settable: a rename proves
    /// typing, not possession — only the magic-link verify proves the address.
    /// When the email changes, the bound `raisin:User` node's `email` property
    /// follows. Returns the same shape as [`identity_find_by_email`].
    ///
    /// [`identity_find_by_email`]: FunctionApi::identity_find_by_email
    async fn identity_update(&self, id: &str, patch: Value) -> Result<Value>;

    /// Create a tenant identity for `email` (no password, unverified).
    ///
    /// Gated by [`IdentityPolicy`](crate::types::IdentityPolicy): needs
    /// `enabled` and `create`, and `sign_in_on_create` when `opts.sign_in` is
    /// set. `opts` accepts only `display_name` and `sign_in`. An address that
    /// already has an identity is refused with `[identities:exists]` and the
    /// existing identity is neither returned nor changed. With `sign_in: true`
    /// the result carries a one-time `sign_in_token` (valid 5 minutes) for the
    /// NEW identity, redeemable at `verify_path`.
    async fn identity_create(&self, email: &str, opts: Value) -> Result<Value>;

    // ========== Crypto Operations (native primitives) ==========

    /// Verify an RS256/ES256-signed JWT/OIDC token against a JWKS.
    ///
    /// `opts` is `{ jwks_url?, issuer?, audience?, algorithms? }`. The JWKS is
    /// fetched from `jwks_url` (host authorized against the function's network
    /// policy BEFORE any socket is opened, then briefly cached); the signature,
    /// `exp`/`nbf`, and — when supplied — `iss`/`aud` are checked.
    ///
    /// Returns `{ valid: bool, claims?: object, error?: string }`. An invalid
    /// token is reported as `{ valid: false, error }` (not a hard error); a hard
    /// error is reserved for policy denial and an unreachable JWKS endpoint. The
    /// token and decoded claims are never logged.
    ///
    /// This is a general primitive (any connector may use it to authenticate a
    /// signed push/webhook); it is not provider-specific.
    async fn crypto_verify_jwt(&self, token: &str, opts: Value) -> Result<Value>;

    /// `n` cryptographically secure random bytes, base64-encoded (1..=64).
    ///
    /// The runtime has no other CSPRNG: `crypto_uuid` is the only other source
    /// of entropy, and QuickJS's `Math.random` is not cryptographically strong.
    /// Anything unguessable — a ticket short code, a nonce, a one-time token —
    /// must come from here. Errors when `n` is outside the range.
    async fn crypto_random_bytes(&self, n: u32) -> Result<String>;

    /// Lowercase hex digest of `input`. `alg` is `"sha256"` (default) or
    /// `"sha512"`; anything else is an error rather than a silent fallback.
    ///
    /// Hex and lowercase because the peers that check these digests — webhook
    /// receivers comparing a signature header, content addresses — read hex,
    /// and a case mismatch fails verification silently.
    async fn crypto_hash(&self, input: &str, alg: Option<&str>) -> Result<String>;

    /// Whether `signature` is a valid Ed25519 signature over the UTF-8 bytes of `message` by `public_key` (both
    /// base64url, unpadded). Pure and offline, so every implementation shares this one.
    async fn crypto_verify_ed25519(
        &self,
        message: &str,
        signature: &str,
        public_key: &str,
    ) -> Result<bool> {
        crate::runtime::crypto::verify_ed25519(message, signature, public_key)
    }

    /// Generate a signing keypair; `alg` defaults to `"ES256"` (ECDSA P-256).
    ///
    /// Returns `{ alg, publicJwk, privateJwk }`. The private JWK is returned to
    /// the caller and never logged — where it is stored is the caller's
    /// decision. Publish only `publicJwk` (as a JWKS) to verifiers.
    async fn crypto_generate_key_pair(&self, alg: Option<&str>) -> Result<Value>;

    /// Sign `claims` into a compact JWS with an EC private JWK.
    ///
    /// `opts` is `{ alg?, kid?, expiresInSec? }`. The signature is JOSE `r||s`
    /// (64 raw bytes, base64url, unpadded) — the form `crypto_verify_jwt` and
    /// every other JOSE verifier accept, NOT ASN.1/DER. An explicit
    /// `expiresInSec` overrides any `exp` already in `claims`. A malformed key
    /// is a hard error whose message never names the offending component.
    async fn crypto_sign_jwt(
        &self,
        claims: Value,
        private_jwk: Value,
        opts: Value,
    ) -> Result<String>;
}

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

//! Node CRUD / query / workspace data tools backed by [`FunctionApi`].
//!
//! Reads and writes resolve against the caller's active workspace and branch via
//! the RLS-scoped backend, so every operation is tenant- and identity-scoped by
//! construction. `query_nodes` is implemented over SQL (the node-query callback
//! is intentionally SQL-delegating in the runtime); the remaining operations map
//! to the dedicated `FunctionApi` node methods.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::error::{McpError, Result};
use crate::identity::McpIdentity;
use crate::registry::{Tool, ToolDescriptor, ToolKind};

use super::DataBackend;

/// Largest result set `query_nodes` will return in one call.
const MAX_QUERY_LIMIT: u64 = 500;

/// The set of workspaces this server exposes (the data policy's `workspaces`).
/// Shared across the data tools so a caller may target any one of them.
pub(crate) type AllowedWorkspaces = Arc<Vec<String>>;

/// The `workspace` argument shared by every node data tool: an optional override
/// of the caller's active workspace, restricted to the server's exposed set.
pub(crate) fn workspace_arg_schema() -> Value {
    json!({
        "type": "string",
        "description": "Workspace to operate in. Defaults to the active workspace; must be one this server exposes (see list_workspaces)."
    })
}

/// Resolve the target workspace for a data-tool call: the `workspace` argument
/// when present (validated against the exposed set), else the active workspace.
pub(crate) fn resolve_workspace<'a>(
    args: &Value,
    identity: &'a McpIdentity,
    allowed: &[String],
) -> Result<std::borrow::Cow<'a, str>> {
    match args.get("workspace").and_then(Value::as_str) {
        Some(ws) if allowed.iter().any(|w| w == ws) => Ok(std::borrow::Cow::Owned(ws.to_string())),
        Some(ws) => Err(McpError::invalid_params(format!(
            "workspace `{ws}` is not exposed by this MCP server (allowed: {})",
            allowed.join(", ")
        ))),
        None => Ok(std::borrow::Cow::Borrowed(identity.workspace.as_str())),
    }
}

/// Node types a server's raw tools never show or touch: the data policy's
/// `exclude_node_types`. A node of such a type does not exist as far as these
/// tools are concerned (reads answer "not found", lists leave it out, writes
/// are refused as "not found"). The typed tools of the server are the only way
/// to it: they decide what of it may be shown (counts instead of people).
pub(crate) type HiddenTypes = Arc<Vec<String>>;

/// The node type of a node or row as the backend returns it.
pub(crate) fn node_type_of(node: &Value) -> Option<&str> {
    node.get("node_type")
        .or_else(|| node.get("nodeType"))
        .and_then(Value::as_str)
}

/// Whether `node` is of a hidden type. With types hidden, a node whose type
/// cannot be read counts as hidden: unknown is never shown.
pub(crate) fn is_hidden(hidden: &[String], node: &Value) -> bool {
    if hidden.is_empty() {
        return false;
    }
    match node_type_of(node) {
        Some(t) => hidden.iter().any(|h| h == t),
        None => true,
    }
}

/// A list of nodes (a bare array, or an object carrying `rows`) without the
/// hidden ones.
pub(crate) fn without_hidden(hidden: &[String], value: Value) -> Value {
    if hidden.is_empty() {
        return value;
    }
    match value {
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .filter(|n| !is_hidden(hidden, n))
                .collect(),
        ),
        Value::Object(mut map) => {
            if let Some(Value::Array(rows)) = map.remove("rows") {
                let kept: Vec<Value> = rows.into_iter().filter(|n| !is_hidden(hidden, n)).collect();
                map.insert("rows".into(), Value::Array(kept));
            }
            Value::Object(map)
        }
        other => other,
    }
}

/// The rows of a `sql_query` answer (a bare array, or an object carrying `rows`).
fn rows_of(v: &Value) -> &[Value] {
    match v {
        Value::Array(a) => a,
        Value::Object(m) => m
            .get("rows")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        _ => &[],
    }
}

/// `path` and every ancestor of it, nearest first (`/a/b/c` -> `/a/b/c`, `/a/b`, `/a`).
pub(crate) fn self_and_ancestors(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut p = path.trim_end_matches('/').to_string();
    while !p.is_empty() {
        out.push(p.clone());
        match p.rfind('/') {
            Some(i) => p.truncate(i),
            None => break,
        }
    }
    out
}

/// `$n, $n+1, ...` for `values`, appended to `params`.
fn marks(params: &mut Vec<Value>, values: impl IntoIterator<Item = String>) -> String {
    let mut out = Vec::new();
    for v in values {
        params.push(json!(v));
        out.push(format!("${}", params.len()));
    }
    out.join(", ")
}

/// Whether a node of a hidden type stands AT `path` or at any ANCESTOR of it: one statement, whatever the depth. A node
/// below a hidden one is as hidden as the node itself (a vote under a question names the question in its path).
pub(crate) async fn hidden_on_path(
    backend: &DataBackend,
    hidden: &[String],
    workspace: &str,
    path: &str,
) -> Result<bool> {
    if hidden.is_empty() {
        return Ok(false);
    }
    let paths = self_and_ancestors(path);
    if paths.is_empty() {
        return Ok(false);
    }
    let table = crate::sql::quote_workspace(workspace)?;
    let mut params = Vec::new();
    let at = marks(&mut params, paths);
    let types = marks(&mut params, hidden.iter().cloned());
    let sql =
        format!("SELECT path FROM {table} WHERE path IN ({at}) AND node_type IN ({types}) LIMIT 1");
    let rows = backend.sql_query(&sql, params).await?;
    Ok(!rows_of(&rows).is_empty())
}

/// Whether the SUBTREE below `path` holds a node of a hidden type: one statement.
pub(crate) async fn hidden_below(
    backend: &DataBackend,
    hidden: &[String],
    workspace: &str,
    path: &str,
) -> Result<bool> {
    if hidden.is_empty() {
        return Ok(false);
    }
    let table = crate::sql::quote_workspace(workspace)?;
    let mut params = vec![json!(format!("{}/%", path.trim_end_matches('/')))];
    let types = marks(&mut params, hidden.iter().cloned());
    let sql =
        format!("SELECT path FROM {table} WHERE path LIKE $1 AND node_type IN ({types}) LIMIT 1");
    let rows = backend.sql_query(&sql, params).await?;
    Ok(!rows_of(&rows).is_empty())
}

/// Refuse anything at `path` when it, or an ancestor, is of a hidden type, with the answer a missing node gets: the
/// tool must not confirm it exists (no existence oracle) and nothing may be created under it.
pub(crate) async fn refuse_hidden(
    backend: &DataBackend,
    hidden: &[String],
    workspace: &str,
    path: &str,
) -> Result<()> {
    if hidden_on_path(backend, hidden, workspace, path).await? {
        return Err(McpError::not_found(format!("node not found: {path}")));
    }
    Ok(())
}

/// [`refuse_hidden`] for a node that is deleted or moved WITH its subtree: also refused when a node of a hidden type
/// lies below it, because the cascade would delete or move that node too.
pub(crate) async fn refuse_hidden_subtree(
    backend: &DataBackend,
    hidden: &[String],
    workspace: &str,
    path: &str,
) -> Result<()> {
    refuse_hidden(backend, hidden, workspace, path).await?;
    if hidden_below(backend, hidden, workspace, path).await? {
        return Err(McpError::invalid_params(format!(
            "`{path}` holds records this MCP server's data tools do not manage; it cannot be deleted or moved here"
        )));
    }
    Ok(())
}

/// `get_node` — fetch a single node by path within a workspace.
pub struct GetNodeTool {
    backend: DataBackend,
    allowed: AllowedWorkspaces,
    hidden: HiddenTypes,
}

impl GetNodeTool {
    /// Wrap a data backend as the `get_node` tool.
    pub fn new(backend: DataBackend, allowed: AllowedWorkspaces) -> Self {
        Self {
            backend,
            allowed,
            hidden: HiddenTypes::default(),
        }
    }

    /// Node types this tool never shows or touches (the policy's `exclude_node_types`).
    pub fn with_hidden_types(mut self, hidden: HiddenTypes) -> Self {
        self.hidden = hidden;
        self
    }
}

impl Tool for GetNodeTool {
    fn name(&self) -> &str {
        "get_node"
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor::new(
            "get_node",
            "Fetch a single node by its path within a workspace.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute node path, e.g. \"/blog/post-1\"." },
                    "workspace": workspace_arg_schema()
                },
                "required": ["path"]
            }),
            ToolKind::Data,
        )
    }

    async fn call(&self, identity: &McpIdentity, args: Value) -> Result<Value> {
        let workspace = resolve_workspace(&args, identity, &self.allowed)?;
        let path = require_str(&args, "path")?;
        refuse_hidden(&self.backend, &self.hidden, &workspace, path).await?;
        match self.backend.node_get(&workspace, path).await? {
            Some(node) if !is_hidden(&self.hidden, &node) => Ok(node),
            _ => Err(McpError::not_found(format!("node not found: {path}"))),
        }
    }
}

/// `query_nodes` — list nodes of a type within a workspace.
pub struct QueryNodesTool {
    backend: DataBackend,
    allowed: AllowedWorkspaces,
    hidden: HiddenTypes,
}

impl QueryNodesTool {
    /// Wrap a data backend as the `query_nodes` tool.
    pub fn new(backend: DataBackend, allowed: AllowedWorkspaces) -> Self {
        Self {
            backend,
            allowed,
            hidden: HiddenTypes::default(),
        }
    }

    /// Node types this tool never shows or touches (the policy's `exclude_node_types`).
    pub fn with_hidden_types(mut self, hidden: HiddenTypes) -> Self {
        self.hidden = hidden;
        self
    }
}

impl Tool for QueryNodesTool {
    fn name(&self) -> &str {
        "query_nodes"
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor::new(
            "query_nodes",
            "List nodes in a workspace, optionally filtered by node type or parent path.",
            json!({
                "type": "object",
                "properties": {
                    "node_type": { "type": "string", "description": "Exact node type, e.g. \"raisin:Page\"." },
                    "parent_path": { "type": "string", "description": "Restrict to direct children of this path." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_QUERY_LIMIT, "description": "Maximum rows to return." },
                    "workspace": workspace_arg_schema()
                }
            }),
            ToolKind::Data,
        )
    }

    async fn call(&self, identity: &McpIdentity, args: Value) -> Result<Value> {
        let workspace = resolve_workspace(&args, identity, &self.allowed)?;
        let workspace = workspace.as_ref();
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(MAX_QUERY_LIMIT)
            .min(MAX_QUERY_LIMIT);

        let mut clauses: Vec<String> = Vec::new();
        let mut params: Vec<Value> = Vec::new();

        if let Some(node_type) = args.get("node_type").and_then(Value::as_str) {
            if self.hidden.iter().any(|h| h == node_type) {
                return Ok(json!([]));
            }
            params.push(json!(node_type));
            clauses.push(format!("node_type = ${}", params.len()));
        }
        if !self.hidden.is_empty() {
            let mut marks = Vec::with_capacity(self.hidden.len());
            for h in self.hidden.iter() {
                params.push(json!(h));
                marks.push(format!("${}", params.len()));
            }
            clauses.push(format!("node_type NOT IN ({})", marks.join(", ")));
        }
        if let Some(parent) = args.get("parent_path").and_then(Value::as_str) {
            if hidden_on_path(&self.backend, &self.hidden, workspace, parent).await? {
                return Ok(json!([]));
            }
            params.push(json!(parent));
            clauses.push(format!("parent_path = ${}", params.len()));
        }

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };
        let table = crate::sql::quote_workspace(workspace)?;
        let sql = format!("SELECT * FROM {table}{where_sql} LIMIT {limit}");

        let rows = self.backend.sql_query(&sql, params).await?;
        Ok(without_hidden(&self.hidden, rows))
    }
}

/// `create_node` — create a new node under a parent path.
pub struct CreateNodeTool {
    backend: DataBackend,
    allowed: AllowedWorkspaces,
    hidden: HiddenTypes,
}

impl CreateNodeTool {
    /// Wrap a data backend as the `create_node` tool.
    pub fn new(backend: DataBackend, allowed: AllowedWorkspaces) -> Self {
        Self {
            backend,
            allowed,
            hidden: HiddenTypes::default(),
        }
    }

    /// Node types this tool never shows or touches (the policy's `exclude_node_types`).
    pub fn with_hidden_types(mut self, hidden: HiddenTypes) -> Self {
        self.hidden = hidden;
        self
    }
}

impl Tool for CreateNodeTool {
    fn name(&self) -> &str {
        "create_node"
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor::new(
            "create_node",
            "Create a new node under a parent path in a workspace.",
            json!({
                "type": "object",
                "properties": {
                    "parent_path": { "type": "string", "description": "Path of the parent node (\"/\" for root)." },
                    "name": { "type": "string", "description": "Name of the new node." },
                    "node_type": { "type": "string", "description": "Node type, e.g. \"raisin:Page\"." },
                    "properties": { "type": "object", "description": "Initial property values." },
                    "workspace": workspace_arg_schema()
                },
                "required": ["parent_path", "name", "node_type"]
            }),
            ToolKind::Data,
        )
    }

    async fn call(&self, identity: &McpIdentity, args: Value) -> Result<Value> {
        let workspace = resolve_workspace(&args, identity, &self.allowed)?;
        let parent_path = require_str(&args, "parent_path")?;
        let name = require_str(&args, "name")?;
        let node_type = require_str(&args, "node_type")?;
        segment(name)?;
        if self.hidden.iter().any(|h| h == node_type) {
            return Err(McpError::invalid_params(format!(
                "node type `{node_type}` is not available through this MCP server's data tools"
            )));
        }
        let properties = args
            .get("properties")
            .cloned()
            .unwrap_or(Value::Object(Default::default()));

        let data = json!({
            "name": name,
            "node_type": node_type,
            "properties": properties,
        });
        // the FULL path the node would get: its parent and every ancestor (a name is one segment, checked first)
        let full = format!("{}/{name}", parent_path.trim_end_matches('/'));
        refuse_hidden(&self.backend, &self.hidden, &workspace, &full).await?;
        let created = self
            .backend
            .node_create(&workspace, parent_path, data)
            .await?;
        Ok(created)
    }
}

/// `update_node` — update properties of an existing node by path.
pub struct UpdateNodeTool {
    backend: DataBackend,
    allowed: AllowedWorkspaces,
    hidden: HiddenTypes,
}

impl UpdateNodeTool {
    /// Wrap a data backend as the `update_node` tool.
    pub fn new(backend: DataBackend, allowed: AllowedWorkspaces) -> Self {
        Self {
            backend,
            allowed,
            hidden: HiddenTypes::default(),
        }
    }

    /// Node types this tool never shows or touches (the policy's `exclude_node_types`).
    pub fn with_hidden_types(mut self, hidden: HiddenTypes) -> Self {
        self.hidden = hidden;
        self
    }
}

impl Tool for UpdateNodeTool {
    fn name(&self) -> &str {
        "update_node"
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor::new(
            "update_node",
            "Update the properties of an existing node by path in a workspace.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute path of the node to update." },
                    "properties": { "type": "object", "description": "Property values to set." },
                    "workspace": workspace_arg_schema()
                },
                "required": ["path", "properties"]
            }),
            ToolKind::Data,
        )
    }

    async fn call(&self, identity: &McpIdentity, args: Value) -> Result<Value> {
        let workspace = resolve_workspace(&args, identity, &self.allowed)?;
        let path = require_str(&args, "path")?;
        let properties = args
            .get("properties")
            .filter(|v| v.is_object())
            .cloned()
            .ok_or_else(|| {
                McpError::invalid_params("missing required object field `properties`")
            })?;

        refuse_hidden(&self.backend, &self.hidden, &workspace, path).await?;
        let data = json!({ "properties": properties });
        let updated = self.backend.node_update(&workspace, path, data).await?;
        Ok(updated)
    }
}

/// `delete_node` — delete a node by path.
pub struct DeleteNodeTool {
    backend: DataBackend,
    allowed: AllowedWorkspaces,
    hidden: HiddenTypes,
}

impl DeleteNodeTool {
    /// Wrap a data backend as the `delete_node` tool.
    pub fn new(backend: DataBackend, allowed: AllowedWorkspaces) -> Self {
        Self {
            backend,
            allowed,
            hidden: HiddenTypes::default(),
        }
    }

    /// Node types this tool never shows or touches (the policy's `exclude_node_types`).
    pub fn with_hidden_types(mut self, hidden: HiddenTypes) -> Self {
        self.hidden = hidden;
        self
    }
}

impl Tool for DeleteNodeTool {
    fn name(&self) -> &str {
        "delete_node"
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor::new(
            "delete_node",
            "Delete a node (and its descendants) by path in a workspace.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute path of the node to delete." },
                    "workspace": workspace_arg_schema()
                },
                "required": ["path"]
            }),
            ToolKind::Data,
        )
    }

    async fn call(&self, identity: &McpIdentity, args: Value) -> Result<Value> {
        let workspace = resolve_workspace(&args, identity, &self.allowed)?;
        let path = require_str(&args, "path")?;
        refuse_hidden_subtree(&self.backend, &self.hidden, &workspace, path).await?;
        self.backend.node_delete(&workspace, path).await?;
        Ok(json!({ "deleted": true, "path": path }))
    }
}

/// `move_node` — reparent (and optionally rename) a node.
///
/// RaisinDB is a hierarchical store where the path IS the address, so moving a
/// node is a first-class structural edit, not an `update` of a `path` property.
/// References to the node are rewritten by the move itself.
pub struct MoveNodeTool {
    backend: DataBackend,
    allowed: AllowedWorkspaces,
    hidden: HiddenTypes,
}

impl MoveNodeTool {
    /// Wrap a data backend as the `move_node` tool.
    pub fn new(backend: DataBackend, allowed: AllowedWorkspaces) -> Self {
        Self {
            backend,
            allowed,
            hidden: HiddenTypes::default(),
        }
    }

    /// Node types this tool never shows or touches (the policy's `exclude_node_types`).
    pub fn with_hidden_types(mut self, hidden: HiddenTypes) -> Self {
        self.hidden = hidden;
        self
    }
}

impl Tool for MoveNodeTool {
    fn name(&self) -> &str {
        "move_node"
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor::new(
            "move_node",
            "Move a node (with its whole subtree) under a new parent. The path is the node's \
             address, so this is how you re-home content — not an update of a path property. \
             Use reorder_node to change a node's position among its siblings instead.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute path of the node to move." },
                    "new_parent_path": { "type": "string", "description": "Path of the new parent (\"/\" for root)." },
                    "workspace": workspace_arg_schema()
                },
                "required": ["path", "new_parent_path"]
            }),
            ToolKind::Data,
        )
    }

    async fn call(&self, identity: &McpIdentity, args: Value) -> Result<Value> {
        let workspace = resolve_workspace(&args, identity, &self.allowed)?;
        let path = require_str(&args, "path")?;
        let new_parent_path = require_str(&args, "new_parent_path")?;
        refuse_hidden_subtree(&self.backend, &self.hidden, &workspace, path).await?;
        refuse_hidden(&self.backend, &self.hidden, &workspace, new_parent_path).await?;
        let moved = self
            .backend
            .node_move(&workspace, path, new_parent_path)
            .await?;
        Ok(moved)
    }
}

/// `reorder_node` — change a node's position among its siblings.
///
/// Sibling order is EDITORIAL order — the sequence an app renders children in
/// (pages in a site nav, blocks in a list). It is held in a separate ordering
/// index keyed by a fractional order key, so it cannot be set by writing a
/// property; this tool is the only way to change it.
pub struct ReorderNodeTool {
    backend: DataBackend,
    allowed: AllowedWorkspaces,
    hidden: HiddenTypes,
}

impl ReorderNodeTool {
    /// Wrap a data backend as the `reorder_node` tool.
    pub fn new(backend: DataBackend, allowed: AllowedWorkspaces) -> Self {
        Self {
            backend,
            allowed,
            hidden: HiddenTypes::default(),
        }
    }

    /// Node types this tool never shows or touches (the policy's `exclude_node_types`).
    pub fn with_hidden_types(mut self, hidden: HiddenTypes) -> Self {
        self.hidden = hidden;
        self
    }
}

impl Tool for ReorderNodeTool {
    fn name(&self) -> &str {
        "reorder_node"
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor::new(
            "reorder_node",
            "Reposition a node among its siblings (editorial order — the order children are \
             listed and rendered in). Name a sibling with `before` or `after`, or give a 0-based \
             `position`. Sibling order lives in an ordering index, not in properties, so this is \
             the only way to change it. Use list_children to see the current order.",
            json!({
                "type": "object",
                "properties": {
                    "parent_path": { "type": "string", "description": "Path of the parent whose children are being ordered." },
                    "name": { "type": "string", "description": "Name (last path segment) of the child to move." },
                    "before": { "type": "string", "description": "Place it immediately BEFORE this sibling name." },
                    "after": { "type": "string", "description": "Place it immediately AFTER this sibling name." },
                    "position": { "type": "integer", "description": "0-based index instead of a sibling; past the end appends.", "minimum": 0 },
                    "workspace": workspace_arg_schema()
                },
                "required": ["parent_path", "name"]
            }),
            ToolKind::Data,
        )
    }

    async fn call(&self, identity: &McpIdentity, args: Value) -> Result<Value> {
        let workspace = resolve_workspace(&args, identity, &self.allowed)?;
        let parent_path = require_str(&args, "parent_path")?;
        let name = require_str(&args, "name")?;

        let before = args.get("before").and_then(Value::as_str);
        let after = args.get("after").and_then(Value::as_str);
        let position = args.get("position").and_then(Value::as_u64);
        segment(name)?;
        for sibling in [before, after].into_iter().flatten() {
            segment(sibling)?;
        }
        let child = format!("{}/{name}", parent_path.trim_end_matches('/'));
        refuse_hidden(&self.backend, &self.hidden, &workspace, &child).await?;
        for sibling in [before, after].into_iter().flatten() {
            let sib = format!("{}/{sibling}", parent_path.trim_end_matches('/'));
            refuse_hidden(&self.backend, &self.hidden, &workspace, &sib).await?;
        }

        match (before, after, position) {
            (Some(_), Some(_), _) => Err(McpError::invalid_params(
                "pass `before` or `after`, not both",
            )),
            (Some(reference), None, _) => {
                self.backend
                    .node_move_child_relative(&workspace, parent_path, name, reference, true)
                    .await?;
                Ok(
                    json!({ "reordered": true, "parent_path": parent_path, "name": name, "before": reference }),
                )
            }
            (None, Some(reference), _) => {
                self.backend
                    .node_move_child_relative(&workspace, parent_path, name, reference, false)
                    .await?;
                Ok(
                    json!({ "reordered": true, "parent_path": parent_path, "name": name, "after": reference }),
                )
            }
            (None, None, Some(pos)) => {
                self.backend
                    .node_reorder_child(&workspace, parent_path, name, pos as u32)
                    .await?;
                Ok(
                    json!({ "reordered": true, "parent_path": parent_path, "name": name, "position": pos }),
                )
            }
            (None, None, None) => Err(McpError::invalid_params(
                "give one of `before`, `after` or `position` to say where the node should sit",
            )),
        }
    }
}

/// `list_children` — a parent's direct children IN EDITORIAL ORDER.
///
/// `query_nodes` cannot answer this: its `parent_path` filter reads a column
/// that is null in most stores, and it does not sort by the ordering index. You
/// need this to see the order before changing it with `reorder_node`.
pub struct ListChildrenTool {
    backend: DataBackend,
    allowed: AllowedWorkspaces,
    hidden: HiddenTypes,
}

impl ListChildrenTool {
    /// Wrap a data backend as the `list_children` tool.
    pub fn new(backend: DataBackend, allowed: AllowedWorkspaces) -> Self {
        Self {
            backend,
            allowed,
            hidden: HiddenTypes::default(),
        }
    }

    /// Node types this tool never shows or touches (the policy's `exclude_node_types`).
    pub fn with_hidden_types(mut self, hidden: HiddenTypes) -> Self {
        self.hidden = hidden;
        self
    }
}

impl Tool for ListChildrenTool {
    fn name(&self) -> &str {
        "list_children"
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor::new(
            "list_children",
            "List a node's direct children in EDITORIAL order (the order they are rendered in). \
             Use this before reorder_node to see the current order.",
            json!({
                "type": "object",
                "properties": {
                    "parent_path": { "type": "string", "description": "Path of the parent (\"/\" for root)." },
                    "limit": { "type": "integer", "description": "Maximum children to return.", "minimum": 1 },
                    "workspace": workspace_arg_schema()
                },
                "required": ["parent_path"]
            }),
            ToolKind::Data,
        )
    }

    async fn call(&self, identity: &McpIdentity, args: Value) -> Result<Value> {
        let workspace = resolve_workspace(&args, identity, &self.allowed)?;
        let parent_path = require_str(&args, "parent_path")?;
        let limit = args.get("limit").and_then(Value::as_u64).map(|n| n as u32);
        refuse_hidden(&self.backend, &self.hidden, &workspace, parent_path).await?;
        let children = self
            .backend
            .node_get_children(&workspace, parent_path, limit)
            .await?;
        let children: Vec<Value> = children
            .into_iter()
            .filter(|n| !is_hidden(&self.hidden, n))
            .collect();
        Ok(json!({ "parent_path": parent_path, "count": children.len(), "children": children }))
    }
}

/// `list_workspaces` — list the workspaces this server exposes.
pub struct ListWorkspacesTool {
    workspaces: Vec<String>,
}

impl ListWorkspacesTool {
    /// Build the tool over the server's policy workspaces.
    pub fn new(workspaces: Vec<String>) -> Self {
        Self { workspaces }
    }
}

impl Tool for ListWorkspacesTool {
    fn name(&self) -> &str {
        "list_workspaces"
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor::no_args(
            "list_workspaces",
            "List the workspaces exposed by this MCP server.",
            ToolKind::Data,
        )
    }

    async fn call(&self, _identity: &McpIdentity, _args: Value) -> Result<Value> {
        Ok(json!({ "workspaces": self.workspaces }))
    }
}

/// A node name (or a sibling named by name) is ONE path segment: a `/` or a `.` / `..` segment would put the node
/// somewhere else than under the parent the checks ran on.
fn segment(name: &str) -> Result<()> {
    raisin_functions::execution::callbacks::nodes::validate_node_name(name)
        .map_err(|e| McpError::invalid_params(e.to_string()))
}

/// Extract a required string field from a tool's argument object.
fn require_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| McpError::invalid_params(format!("missing required string field `{key}`")))
}

#[cfg(test)]
mod hidden_type_tests {
    use super::*;
    use raisin_functions::api::MockFunctionApi;

    // A store where /e/qa/q1 is a hidden studio:QAQuestion (with a vote below it), /e/qa its visible session, and
    // /e/other an ordinary node with nothing hidden below. The mock answers the hidden-type statements from that
    // picture; everything else is the mock's canned node (`raisin:Page`).
    const HIDDEN_PATH: &str = "/e/qa/q1";

    fn store() -> Arc<MockFunctionApi> {
        Arc::new(MockFunctionApi::new(json!({})).with_sql_responder(|sql, params| {
            let strs: Vec<&str> = params.iter().filter_map(Value::as_str).collect();
            if sql.contains("path IN (") {
                // self and ancestors: hidden when any of them is (or is under) the question
                let hit = strs.iter().any(|p| *p == HIDDEN_PATH || p.starts_with("/e/qa/q1/"));
                return Ok(if hit { json!([{ "path": HIDDEN_PATH }]) } else { json!([]) });
            }
            if sql.contains("path LIKE $1") {
                let prefix = strs[0].trim_end_matches('%');
                let hit = HIDDEN_PATH.starts_with(prefix);
                return Ok(if hit { json!([{ "path": HIDDEN_PATH }]) } else { json!([]) });
            }
            Ok(json!([{ "path": "/e/x", "node_type": "studio:Event" }, { "path": HIDDEN_PATH, "node_type": "studio:QAQuestion" }]))
        }))
    }

    fn hidden() -> HiddenTypes {
        Arc::new(vec!["studio:QAQuestion".into(), "studio:Vote".into()])
    }
    fn me() -> McpIdentity {
        McpIdentity::new("alice", "repo")
    }
    fn allowed() -> AllowedWorkspaces {
        Arc::new(vec!["events".to_string()])
    }
    fn not_found(e: McpError) -> bool {
        e.to_string().contains("not found")
    }

    #[tokio::test]
    async fn a_name_cannot_reach_below_a_hidden_node_or_anywhere_else() {
        let mock = store();
        let api: DataBackend = mock.clone();
        let create = CreateNodeTool::new(api.clone(), allowed()).with_hidden_types(hidden());
        for name in ["q1/v9", "../qa/q1/x", "..", ".", "a/b"] {
            let e = create
                .call(&me(), json!({ "parent_path": "/e/qa", "name": name, "node_type": "studio:Note", "workspace": "events" }))
                .await
                .unwrap_err();
            assert!(e.to_string().contains("one path segment"), "{name}: {e}");
        }
        let ro = ReorderNodeTool::new(api.clone(), allowed()).with_hidden_types(hidden());
        assert!(ro.call(&me(), json!({ "parent_path": "/e", "name": "qa/q1", "position": 0, "workspace": "events" })).await.is_err());
        assert!(ro.call(&me(), json!({ "parent_path": "/e/qa", "name": "q2", "after": "../qa/q1", "workspace": "events" })).await.is_err());
        // a plain name under a visible parent: checked on its full path, and created
        let before = mock.sql_queries().len();
        assert!(create.call(&me(), json!({ "parent_path": "/e/qa", "name": "q2", "node_type": "studio:Note", "workspace": "events" })).await.is_ok());
        let checked = &mock.sql_queries()[before];
        assert!(
            checked["params"]
                .as_array()
                .unwrap()
                .contains(&json!("/e/qa/q2")),
            "the full path is checked: {checked}"
        );
    }

    #[test]
    fn ancestors_are_listed_nearest_first() {
        assert_eq!(
            self_and_ancestors("/e/qa/q1/v1"),
            vec!["/e/qa/q1/v1", "/e/qa/q1", "/e/qa", "/e"]
        );
        assert!(self_and_ancestors("/").is_empty());
    }

    #[tokio::test]
    async fn reads_of_a_hidden_node_or_anything_below_it_answer_not_found() {
        let api: DataBackend = store();
        let get = GetNodeTool::new(api.clone(), allowed()).with_hidden_types(hidden());
        for p in [HIDDEN_PATH, "/e/qa/q1/v1"] {
            assert!(
                not_found(
                    get.call(&me(), json!({ "path": p, "workspace": "events" }))
                        .await
                        .unwrap_err()
                ),
                "{p}"
            );
        }
        assert!(
            get.call(&me(), json!({ "path": "/e/other", "workspace": "events" }))
                .await
                .is_ok(),
            "a shown node reads"
        );
        let kids = ListChildrenTool::new(api.clone(), allowed()).with_hidden_types(hidden());
        assert!(not_found(
            kids.call(
                &me(),
                json!({ "parent_path": HIDDEN_PATH, "workspace": "events" })
            )
            .await
            .unwrap_err()
        ));
        let q = QueryNodesTool::new(api, allowed()).with_hidden_types(hidden());
        assert_eq!(
            q.call(
                &me(),
                json!({ "parent_path": HIDDEN_PATH, "workspace": "events" })
            )
            .await
            .unwrap(),
            json!([])
        );
        let rows = q
            .call(&me(), json!({ "workspace": "events" }))
            .await
            .unwrap();
        assert_eq!(
            rows,
            json!([{ "path": "/e/x", "node_type": "studio:Event" }]),
            "a hidden row is dropped"
        );
        assert_eq!(
            q.call(
                &me(),
                json!({ "workspace": "events", "node_type": "studio:Vote" })
            )
            .await
            .unwrap(),
            json!([])
        );
    }

    #[tokio::test]
    async fn no_write_reaches_a_hidden_node_its_parent_or_its_subtree() {
        let mock = store();
        let api: DataBackend = mock.clone();
        let h = hidden();
        let ws = |v: Value| {
            let mut v = v;
            v["workspace"] = json!("events");
            v
        };
        // the node itself
        assert!(not_found(
            UpdateNodeTool::new(api.clone(), allowed())
                .with_hidden_types(h.clone())
                .call(
                    &me(),
                    ws(json!({ "path": HIDDEN_PATH, "properties": { "author_name": "x" } }))
                )
                .await
                .unwrap_err()
        ));
        // a hidden PARENT: no create under it, no move into it, no reorder among its children
        assert!(not_found(CreateNodeTool::new(api.clone(), allowed()).with_hidden_types(h.clone())
            .call(&me(), ws(json!({ "parent_path": HIDDEN_PATH, "name": "n", "node_type": "studio:Note" }))).await.unwrap_err()));
        assert!(not_found(
            MoveNodeTool::new(api.clone(), allowed())
                .with_hidden_types(h.clone())
                .call(
                    &me(),
                    ws(json!({ "path": "/e/other", "new_parent_path": HIDDEN_PATH }))
                )
                .await
                .unwrap_err()
        ));
        assert!(not_found(
            ReorderNodeTool::new(api.clone(), allowed())
                .with_hidden_types(h.clone())
                .call(
                    &me(),
                    ws(json!({ "parent_path": HIDDEN_PATH, "name": "v1", "position": 0 }))
                )
                .await
                .unwrap_err()
        ));
        // a hidden SIBLING named as the anchor
        assert!(not_found(
            ReorderNodeTool::new(api.clone(), allowed())
                .with_hidden_types(h.clone())
                .call(
                    &me(),
                    ws(json!({ "parent_path": "/e/qa", "name": "q2", "before": "q1" }))
                )
                .await
                .unwrap_err()
        ));
        // a visible parent whose SUBTREE holds a hidden node: neither deleted nor moved with it
        for tool in ["delete", "move"] {
            let e = if tool == "delete" {
                DeleteNodeTool::new(api.clone(), allowed())
                    .with_hidden_types(h.clone())
                    .call(&me(), ws(json!({ "path": "/e/qa" })))
                    .await
            } else {
                MoveNodeTool::new(api.clone(), allowed())
                    .with_hidden_types(h.clone())
                    .call(
                        &me(),
                        ws(json!({ "path": "/e/qa", "new_parent_path": "/e/other" })),
                    )
                    .await
            }
            .unwrap_err();
            assert!(
                e.to_string().contains("cannot be deleted or moved"),
                "{tool}: {e}"
            );
        }
        assert!(
            mock.sql_queries()
                .iter()
                .any(|q| q["sql"].as_str().unwrap().contains("path LIKE $1")
                    && q["params"][0] == "/e/qa/%"),
            "the subtree is checked with one statement"
        );
        // a node with nothing hidden on its path or below: delete goes through
        assert!(DeleteNodeTool::new(api.clone(), allowed())
            .with_hidden_types(h)
            .call(&me(), ws(json!({ "path": "/e/other" })))
            .await
            .is_ok());
        // and nothing hidden configured: no extra statement at all
        let before = mock.sql_queries().len();
        assert!(DeleteNodeTool::new(api, allowed())
            .call(&me(), ws(json!({ "path": "/e/qa" })))
            .await
            .is_ok());
        assert_eq!(mock.sql_queries().len(), before);
    }
}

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

//! The `search_nodes` data tool, backed by a [`SearchProvider`].
//!
//! Wires the MCP `search_nodes` tool to the full-text / vector search engines
//! the hosting transport supplies. The query resolves against the caller's
//! active workspace and branch.

use serde_json::{json, Value};

use crate::data_tools::nodes::{resolve_workspace, workspace_arg_schema, AllowedWorkspaces};
use crate::error::{McpError, Result};
use crate::identity::McpIdentity;
use crate::registry::{Tool, ToolDescriptor, ToolKind};
use crate::services::{SearchMode, SearchQuery, SharedSearchProvider};

/// Default number of hits returned when the caller does not request a limit.
const DEFAULT_LIMIT: usize = 20;

/// Largest number of hits a single `search_nodes` call returns.
const MAX_LIMIT: usize = 200;

/// `search_nodes` — full-text or vector search over a workspace.
pub struct SearchNodesTool {
    search: SharedSearchProvider,
    allowed: AllowedWorkspaces,
    hidden: super::nodes::HiddenTypes,
}

impl SearchNodesTool {
    /// Wrap a search provider as the `search_nodes` tool.
    pub fn new(search: SharedSearchProvider, allowed: AllowedWorkspaces) -> Self {
        Self {
            search,
            allowed,
            hidden: Default::default(),
        }
    }

    /// Node types this tool never shows (the policy's `exclude_node_types`).
    pub fn with_hidden_types(mut self, hidden: super::nodes::HiddenTypes) -> Self {
        self.hidden = hidden;
        self
    }
}

impl Tool for SearchNodesTool {
    fn name(&self) -> &str {
        "search_nodes"
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor::new(
            "search_nodes",
            "Search nodes in a workspace. `hybrid` fuses keyword and meaning and is \
             the best mode for answering a question; `fulltext` is the default and \
             needs no embedder configured.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query text." },
                    "mode": {
                        "type": "string",
                        "enum": ["fulltext", "vector", "hybrid"],
                        "description": "Search mode: lexical (default), semantic, or hybrid (both, fused by rank). Use hybrid when looking for an answer rather than an exact term; it requires an embedder to be configured."
                    },
                    "node_type": { "type": "string", "description": "Restrict to an exact node type." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "description": "Maximum hits to return." },
                    "workspace": workspace_arg_schema()
                },
                "required": ["query"]
            }),
            ToolKind::Data,
        )
    }

    async fn call(&self, identity: &McpIdentity, args: Value) -> Result<Value> {
        let workspace = resolve_workspace(&args, identity, &self.allowed)?;
        let query_text = args
            .get("query")
            .and_then(Value::as_str)
            .ok_or_else(|| McpError::invalid_params("missing required string field `query`"))?;

        let mode = match args.get("mode").and_then(Value::as_str) {
            None | Some("fulltext") => SearchMode::Fulltext,
            Some("vector") => SearchMode::Vector,
            Some("hybrid") => SearchMode::Hybrid,
            Some(other) => {
                return Err(McpError::invalid_params(format!(
                    "unknown search mode `{other}` (expected `fulltext`, `vector` or `hybrid`)"
                )))
            }
        };

        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).min(MAX_LIMIT))
            .unwrap_or(DEFAULT_LIMIT);

        let node_type = args
            .get("node_type")
            .and_then(Value::as_str)
            .map(str::to_string);

        // `granularity => 'chunk'` makes `limit` count PASSAGES, so an agent
        // can ask for eight passages and get several from one document — the
        // shape a RAG context window wants. Absent means documents, as before.
        let granularity = args
            .get("granularity")
            .and_then(Value::as_str)
            .map(str::to_string);

        let query = SearchQuery {
            workspace: workspace.into_owned(),
            branch: identity.branch.clone(),
            query: query_text.to_string(),
            mode,
            node_type,
            limit,
            granularity,
        };

        if let Some(t) = &query.node_type {
            if self.hidden.iter().any(|h| h == t) {
                return Ok(json!({ "hits": [] }));
            }
        }
        let mut hits = self.search.search(identity, query).await?;
        if !self.hidden.is_empty() {
            // unknown type with types hidden: left out (never shown by default)
            hits.retain(|h| {
                h.node_type
                    .as_deref()
                    .is_some_and(|t| !self.hidden.iter().any(|x| x == t))
            });
        }
        Ok(json!({ "hits": hits }))
    }
}

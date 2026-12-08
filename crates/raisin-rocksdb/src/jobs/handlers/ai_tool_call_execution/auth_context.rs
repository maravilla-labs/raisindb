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

//! Auth context resolution for AI tool call execution
//!
//! Resolves the appropriate auth context based on the agent's
//! `execution_context` setting, navigating from tool call through
//! the conversation to the referenced agent node.

use raisin_models::auth::{agent_identity, AuthContext};
use raisin_models::nodes::properties::PropertyValue;
use raisin_storage::{NodeRepository, Storage, StorageScope};

use super::types::FUNCTIONS_WORKSPACE;
use super::AIToolCallExecutionHandler;

/// A system context carrying the provenance of whatever initiated this run.
///
/// `agent` records the *initiator*, and is set independently of `user_id`: an
/// AI agent runs with no human behind it, and that absence is precisely why the
/// agent must be named — otherwise the write is attributable to nothing at all.
/// It grants nothing (see `AuthContext::agent`), so adding it cannot widen the
/// permissions of any of the branches below.
fn system_initiated_by(marker: Option<String>) -> AuthContext {
    let ctx = AuthContext::system();
    match marker {
        Some(marker) => ctx.with_agent(marker),
        None => ctx,
    }
}

/// Why a tool call is refused: it does not run at all (a function given no
/// auth context would run without row-level security).
pub(super) type Refusal = String;

impl<S: Storage + 'static> AIToolCallExecutionHandler<S> {
    /// Resolve the auth context for a tool call based on the agent's execution_context setting
    ///
    /// This method:
    /// 1. Navigates from tool call path up to the conversation
    /// 2. Loads the conversation to get the agent_ref
    /// 3. Loads the agent to get execution_context setting
    /// 4. Returns the context the tool runs under:
    ///    - "system": the system (bypasses RLS)
    ///    - "agent": the agent's own roles and groups
    ///    - "user", missing or unknown: the conversation owner's rights
    ///
    /// Anything that cannot be resolved (no conversation, no agent, a node
    /// that is not an agent, no owner) is a [`Refusal`]: the tool does not
    /// run. Never the system by default.
    ///
    /// Whatever it returns carries an `agent` marker naming the agent that is
    /// running (`agent:<agent-node-path>`), composed with `origin` when this run
    /// was caused by something else — a trigger, a flow — giving
    /// `agent:/agents/bot@trigger:/triggers/on-order-created`. See
    /// `raisin_models::auth::agent_identity` for the vocabulary.
    ///
    /// Path structure: /conversations/{chat-id}/{msg-id}/{tool-call-id}
    /// So we go up 2 levels to get the conversation path
    pub(super) async fn resolve_auth_context_for_tool_call(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch: &str,
        workspace: &str,
        tool_call_path: &str,
        origin: Option<&str>,
    ) -> Result<AuthContext, Refusal> {
        // Navigate up to conversation: tool-call -> assistant-msg -> conversation
        let path_parts: Vec<&str> = tool_call_path.split('/').collect();
        if path_parts.len() < 4 {
            tracing::warn!(
                tool_call_path = %tool_call_path,
                "Cannot resolve auth context: tool call path too short; refusing the tool call"
            );
            return Err(format!(
                "tool call path '{tool_call_path}' names no conversation"
            ));
        }

        // Go up 2 levels to get conversation path
        let conversation_path = path_parts[..path_parts.len() - 2].join("/");

        // Load conversation to get agent_ref
        let conversation = match self
            .storage
            .nodes()
            .get_by_path(
                StorageScope::new(tenant_id, repo_id, branch, workspace),
                &conversation_path,
                None,
            )
            .await
        {
            Ok(Some(c)) => c,
            Ok(None) => {
                tracing::warn!(
                    conversation_path = %conversation_path,
                    "Conversation not found; refusing the tool call"
                );
                return Err(format!("conversation '{conversation_path}' not found"));
            }
            Err(e) => {
                tracing::warn!(
                    conversation_path = %conversation_path,
                    error = %e,
                    "Failed to load conversation; refusing the tool call"
                );
                return Err(format!(
                    "conversation '{conversation_path}' could not be read"
                ));
            }
        };

        // Extract agent_ref from conversation properties
        let (agent_workspace, agent_path) =
            match self.extract_agent_ref(&conversation_path, &conversation.properties) {
                Some(result) => result,
                None => return Err(format!("conversation '{conversation_path}' names no agent")),
            };

        // The agent is identified from here on, so every remaining exit records
        // it — including the failure paths, where knowing which agent tried is
        // exactly what makes the audit trail useful.
        let agent_marker = agent_identity::with_origin(agent_identity::agent(&agent_path), origin);

        // Load agent to get execution_context setting
        let agent = match self
            .storage
            .nodes()
            .get_by_path(
                StorageScope::new(tenant_id, repo_id, branch, &agent_workspace),
                &agent_path,
                None,
            )
            .await
        {
            Ok(Some(a)) => a,
            // FAIL CLOSED: a conversation naming an agent that is not there
            // (or cannot be read) gets no tools, not the system's rights.
            Ok(None) => {
                tracing::warn!(
                    agent_path = %agent_path,
                    "Agent not found; refusing the tool call"
                );
                return Err(format!("agent '{agent_path}' not found"));
            }
            Err(e) => {
                tracing::warn!(
                    agent_path = %agent_path,
                    error = %e,
                    "Failed to load agent; refusing the tool call"
                );
                return Err(format!("agent '{agent_path}' could not be read"));
            }
        };
        // Only an agent node runs as an agent.
        if !raisin_core::services::rls_filter::is_agent(&agent) {
            tracing::warn!(
                agent_path = %agent_path,
                node_type = %agent.node_type,
                "The node at the agent path is not an agent; refusing the tool call"
            );
            return Err(format!(
                "'{agent_path}' is a {} node, not an agent",
                agent.node_type
            ));
        }

        // Get execution_context from agent properties (default: "user")
        let execution_context = agent
            .properties
            .get("execution_context")
            .and_then(|v| match v {
                PropertyValue::String(s) => Some(s.as_str()),
                _ => None,
            })
            .unwrap_or("user");

        tracing::info!(
            agent_path = %agent_path,
            execution_context = %execution_context,
            "Resolved agent execution_context"
        );

        match execution_context {
            // The agent's OWN rights, resolved by the shared helper the flow
            // path also uses — an agent must not get different permissions
            // depending on which direction it reached storage from.
            "agent" => {
                match raisin_core::services::agent_auth::resolve_agent_context(
                    &self.storage,
                    tenant_id,
                    repo_id,
                    branch,
                    &agent_workspace,
                    &agent_path,
                    &agent_marker,
                    // The conversation owner is resolved directly below, in the
                    // "user" arm of this same match — not via this shared
                    // helper's CallerRights branch.
                    None,
                )
                .await
                {
                    Ok(Some(context)) => Ok(context),
                    // Only an agent that says "system" resolves to no context
                    // of its own; this one said "agent".
                    Ok(None) => Err(format!("agent '{agent_path}' resolved to no rights")),
                    Err(error) => {
                        // FAIL CLOSED. An agent whose rights cannot be resolved
                        // must not silently inherit system privileges — that is
                        // the one outcome nobody would notice.
                        tracing::error!(
                            agent_path = %agent_path,
                            error = %error,
                            "Failed to resolve the agent's permissions; refusing the tool call"
                        );
                        Err(error)
                    }
                }
            }
            "system" => {
                // System context: return AuthContext::system() to bypass RLS
                // NodeService requires explicit AuthContext::system() for admin operations
                // (returning None causes NodeService to DENY access for security)
                tracing::info!(
                    agent_path = %agent_path,
                    "Using system context for function execution (agent configured for system)"
                );
                Ok(system_initiated_by(Some(agent_marker)))
            }
            _ => {
                // User context: resolve the conversation's owning human and run
                // as THEM, not as the agent and not as system. The agent marker
                // is provenance only — it names who is running, not whose
                // permissions apply, so it rides along on every branch below.
                let owner_id = conversation
                    .created_by
                    .clone()
                    .filter(|id| id != "anonymous" && id != "system")
                    .or_else(|| {
                        conversation
                            .owner_id
                            .clone()
                            .filter(|id| id != "anonymous" && id != "system")
                    });

                // FAIL CLOSED: "user" (also a missing or unknown
                // execution_context) is the conversation owner's rights or
                // nothing, never the system's.
                let Some(owner_id) = owner_id else {
                    tracing::warn!(
                        agent_path = %agent_path,
                        conversation_path = %conversation_path,
                        "Conversation has no resolvable owner; refusing the tool call \
                         (user context requires a real conversation owner)"
                    );
                    return Err(format!(
                        "conversation '{conversation_path}' has no owner for agent \
                         '{agent_path}' to act for"
                    ));
                };

                // `created_by`/`owner_id` are `AuthContext::actor_id()` — the
                // identity_id from the JWT `sub` claim — not a `raisin:User`
                // node's own UUID, so this resolves by identity, not by node id.
                match raisin_core::services::permission_service::PermissionService::new(
                    self.storage.clone(),
                )
                .resolve_for_identity_id(tenant_id, repo_id, branch, &owner_id)
                .await
                {
                    Ok(Some(resolved)) => {
                        tracing::info!(
                            agent_path = %agent_path,
                            user_id = %owner_id,
                            "Resolved conversation owner's permissions for user execution_context"
                        );
                        Ok(AuthContext::for_user(&owner_id)
                            .with_permissions(resolved)
                            .with_agent(agent_marker))
                    }
                    Ok(None) => {
                        tracing::warn!(
                            agent_path = %agent_path,
                            user_id = %owner_id,
                            "Conversation owner is not a resolvable raisin:User; \
                             refusing the tool call"
                        );
                        Err(format!("conversation owner '{owner_id}' is not a user"))
                    }
                    Err(error) => {
                        // FAIL CLOSED, matching the "agent" branch above: a
                        // resolution failure must not silently widen to system.
                        tracing::error!(
                            agent_path = %agent_path,
                            user_id = %owner_id,
                            error = %error,
                            "Failed to resolve the conversation owner's permissions; \
                             refusing the tool call"
                        );
                        Err(error.to_string())
                    }
                }
            }
        }
    }

    /// Extract agent_ref workspace and path from conversation properties
    fn extract_agent_ref(
        &self,
        conversation_path: &str,
        properties: &std::collections::HashMap<String, PropertyValue>,
    ) -> Option<(String, String)> {
        match properties.get("agent_ref") {
            Some(PropertyValue::Reference(r)) => {
                let ws = if r.workspace.is_empty() {
                    FUNCTIONS_WORKSPACE.to_string()
                } else {
                    r.workspace.clone()
                };
                Some((ws, r.path.clone()))
            }
            Some(PropertyValue::Object(obj)) => {
                let ws = obj
                    .get("raisin:workspace")
                    .and_then(|v| match v {
                        PropertyValue::String(s) => Some(s.clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| FUNCTIONS_WORKSPACE.to_string());
                let path = obj.get("raisin:path").and_then(|v| match v {
                    PropertyValue::String(s) => Some(s.clone()),
                    _ => None,
                });
                match path {
                    Some(p) => Some((ws, p)),
                    None => {
                        tracing::warn!(
                            conversation_path = %conversation_path,
                            "agent_ref missing raisin:path; refusing the tool call"
                        );
                        None
                    }
                }
            }
            _ => {
                tracing::warn!(
                    conversation_path = %conversation_path,
                    "No agent_ref in conversation; refusing the tool call"
                );
                None
            }
        }
    }
}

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

//! Trigger matcher callback factory
//!
//! Creates the main trigger matcher callback that queries storage for
//! both inline function triggers and standalone trigger nodes.

use raisin_error::Result;
use raisin_models::nodes::Node;
use raisin_storage::{ListOptions, NodeRepository, Storage, StorageScope};
use std::future::Future;
use std::sync::Arc;

use super::inline_triggers::{process_inline_triggers, InlineTriggerContext};
use super::standalone_triggers::process_standalone_triggers;
use crate::jobs::handlers::TriggerMatcherCallback;

/// Create a trigger matcher callback
///
/// This callback queries raisin:Function nodes and standalone raisin:Trigger nodes
/// to find triggers matching the given event. Returns both the matching triggers
/// and detailed evaluation results for debugging (showing which filters passed/failed).
///
/// # Arguments
///
/// * `storage` - Arc to the storage implementation (RocksDB or other)
///
/// # Returns
///
/// A TriggerMatcherCallback that can be used with TriggerEvaluationHandler
pub fn create_trigger_matcher<S: Storage + 'static>(storage: Arc<S>) -> TriggerMatcherCallback {
    Arc::new(
        move |event_type: String,
              node_id: String,
              node_type: String,
              node_path: String,
              tenant_id: String,
              repo_id: String,
              branch: String,
              workspace: String,
              node_properties: Option<serde_json::Value>,
              changed_properties: Option<Vec<String>>| {
            let storage = storage.clone();

            Box::pin(async move {
                // Defensive check: reject empty tenant_id or repo_id
                if tenant_id.is_empty() || repo_id.is_empty() {
                    tracing::error!(
                        tenant_id = %tenant_id,
                        repo_id = %repo_id,
                        "Trigger matcher called with empty tenant_id or repo_id"
                    );
                    return Ok((vec![], vec![]));
                }

                tracing::debug!(
                    event_type = %event_type,
                    node_type = %node_type,
                    node_path = %node_path,
                    "Looking for matching triggers (with debug)"
                );

                let mut matches = Vec::new();
                let mut all_results = Vec::new();

                let ctx = InlineTriggerContext {
                    event_type: &event_type,
                    node_id: &node_id,
                    node_type: &node_type,
                    node_path: &node_path,
                    tenant_id: &tenant_id,
                    repo_id: &repo_id,
                    branch: &branch,
                    workspace: &workspace,
                    node_properties: node_properties.as_ref(),
                    changed_properties: changed_properties.as_deref(),
                };

                // Every trigger definition: raisin:Function nodes (inline
                // triggers) and standalone raisin:Trigger nodes. A failed
                // listing fails the job so it is retried; it never reads as
                // "no triggers", which would drop the event for good.
                let (functions, standalone_triggers) = list_trigger_definitions(|node_type| {
                    let storage = storage.clone();
                    let scope = StorageScope::new(&tenant_id, &repo_id, &branch, "functions");
                    async move {
                        storage
                            .nodes()
                            .list_by_type(scope, node_type, ListOptions::default())
                            .await
                    }
                })
                .await?;

                // Process inline triggers on raisin:Function nodes
                process_inline_triggers(&storage, functions, &ctx, &mut matches, &mut all_results)
                    .await?;

                // Process standalone raisin:Trigger nodes
                process_standalone_triggers(
                    &storage,
                    standalone_triggers,
                    &ctx,
                    &mut matches,
                    &mut all_results,
                )
                .await?;

                tracing::info!(
                    event_type = %event_type,
                    node_type = %node_type,
                    match_count = matches.len(),
                    total_evaluated = all_results.len(),
                    "Trigger matching with debug complete"
                );

                Ok((matches, all_results))
            })
        },
    )
}

/// List the trigger definitions of a scope: `raisin:Function` nodes, then
/// standalone `raisin:Trigger` nodes. An error of either listing is returned,
/// so the evaluation job fails and is retried instead of matching nothing.
pub(super) async fn list_trigger_definitions<F, Fut>(mut list: F) -> Result<(Vec<Node>, Vec<Node>)>
where
    F: FnMut(&'static str) -> Fut,
    Fut: Future<Output = Result<Vec<Node>>>,
{
    let functions = list("raisin:Function").await?;
    let triggers = list("raisin:Trigger").await?;
    Ok((functions, triggers))
}

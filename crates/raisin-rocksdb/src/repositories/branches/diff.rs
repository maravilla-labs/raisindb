//! Per-node branch diff (added / modified / deleted relative to the merge-base).
//!
//! Unlike [`calculate_divergence`](super::BranchRepositoryImpl::calculate_divergence),
//! which returns only ahead/behind counts, this enumerates exactly which nodes
//! changed since two branches diverged. It walks the branch's revision DAG back
//! to the common ancestor and aggregates `RevisionMeta.changed_nodes` — cost is
//! O(commits since fork), not O(total nodes) — then resolves each node's path.

use raisin_context::{BranchDiff, NodeDiffInfo};
use raisin_error::Result;
use raisin_hlc::HLC;
use raisin_models::tree::ChangeOperation;
use raisin_storage::RevisionRepository;
use std::collections::{HashMap, HashSet, VecDeque};

use super::BranchRepositoryImpl;

impl BranchRepositoryImpl {
    /// Compute the per-node diff of `branch` relative to `base_branch`'s merge-base.
    ///
    /// Returns the nodes that changed on `branch` since it diverged from
    /// `base_branch`, classified into `added` / `modified` / `deleted`. This is
    /// the "publish status" view: e.g. `diff_branches("publish", "main")` lists
    /// the unpublished edits on `publish`.
    pub async fn diff_branches(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch: &str,
        base_branch: &str,
    ) -> Result<BranchDiff> {
        use crate::repositories::revisions::RevisionRepositoryImpl;
        use raisin_storage::BranchRepository;

        let current = self
            .get_branch(tenant_id, repo_id, branch)
            .await?
            .ok_or_else(|| {
                raisin_error::Error::NotFound(format!("Branch '{}' not found", branch))
            })?;

        // Merge-base between the two branches.
        let divergence = self
            .calculate_divergence(tenant_id, repo_id, branch, base_branch)
            .await?;

        let rev_repo = RevisionRepositoryImpl::new(
            self.db.clone(),
            format!("branch-diff-{}-{}", tenant_id, repo_id),
        );

        // BFS from the branch HEAD back to the merge-base, following both parent
        // and merge_parent. Keep the newest change per (node, locale) — BFS visits
        // HEAD first, so `or_insert` keeps the most recent operation/revision.
        let mut changes: HashMap<(String, Option<String>), (String, ChangeOperation, HLC)> =
            HashMap::new();
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(current.head);
        visited.insert(current.head);

        while let Some(revision) = queue.pop_front() {
            if revision == divergence.common_ancestor {
                continue;
            }
            let Some(meta) = rev_repo
                .get_revision_meta(tenant_id, repo_id, &revision)
                .await?
            else {
                continue;
            };

            for change in &meta.changed_nodes {
                let key = (change.node_id.clone(), change.translation_locale.clone());
                changes.entry(key).or_insert((
                    change.workspace.clone(),
                    change.operation,
                    revision,
                ));
            }

            if let Some(parent) = meta.parent {
                if visited.insert(parent) {
                    queue.push_back(parent);
                }
            }
            if let Some(merge_parent) = meta.merge_parent {
                if visited.insert(merge_parent) {
                    queue.push_back(merge_parent);
                }
            }
        }

        // Resolve paths and bucket by operation.
        let cf_nodes = crate::cf_handle(&self.db, crate::cf::NODES)?;
        let mut diff = BranchDiff {
            common_ancestor: divergence.common_ancestor,
            added: Vec::new(),
            modified: Vec::new(),
            deleted: Vec::new(),
        };

        // What a node IS at each end decides how it is classified, not the
        // operation a revision happened to record: an update written as an
        // upsert is recorded `Added` in some paths, and a delete leaves only a
        // tombstone to resolve a path from. `Some(path)` = the node exists
        // (path `None` only when it could not be decoded).
        let state_at = |branch_name: &str,
                        workspace: &str,
                        node_id: &str,
                        revision: &HLC|
         -> Result<Option<Option<String>>> {
            let prefix =
                crate::keys::node_key_prefix(tenant_id, repo_id, branch_name, workspace, node_id);
            let Some((blob_revision, bytes)) =
                crate::mvcc_read::newest_at_or_before(&self.db, cf_nodes, &prefix, Some(revision))?
            else {
                return Ok(None);
            };
            if crate::keys::is_tombstone_value(&bytes) {
                return Ok(None);
            }
            // Through the one decoder: a StorageNode blob embeds no path (it
            // lives in NODE_PATH), and a legacy full blob's embedded path
            // answers to the Phase 10 read rule.
            Ok(Some(
                crate::mvcc_read::deserialize_node_with_path(
                    &self.db,
                    &bytes,
                    tenant_id,
                    repo_id,
                    branch_name,
                    workspace,
                    node_id,
                    revision,
                    &blob_revision,
                )
                .ok()
                .map(|n| n.path),
            ))
        };

        // The revision the base state is read at. The walk finds the merge base
        // through revision records; a fork whose fork revision left none (a head
        // written without a commit) has no common ancestor there, and reading
        // the base at the empty revision would call every edit an addition. The
        // branch remembers the revision it was forked at.
        let base_revision = if divergence.common_ancestor == HLC::new(0, 0) {
            current.created_from.unwrap_or(divergence.common_ancestor)
        } else {
            divergence.common_ancestor
        };

        for ((node_id, locale), (workspace, operation, _revision)) in changes {
            let head_state = state_at(branch, &workspace, &node_id, &current.head)?;
            let base_state = state_at(base_branch, &workspace, &node_id, &base_revision)?;

            let (bucket, operation_str, path) = if locale.is_some() {
                // A translation overlay: the node's own existence is not what
                // changed, keep what the revision recorded.
                let path = head_state.clone().flatten();
                match operation {
                    ChangeOperation::Added => ("added", "added", path),
                    ChangeOperation::Deleted => ("deleted", "deleted", path),
                    ChangeOperation::Modified => ("modified", "modified", path),
                    ChangeOperation::Reordered => ("modified", "reordered", path),
                }
            } else {
                match (base_state, head_state) {
                    // Added on the branch (and not removed again).
                    (None, Some(path)) => ("added", "added", path),
                    // Existed at the merge base, gone at the head: the path is
                    // the one it had at the base.
                    (Some(path), None) => ("deleted", "deleted", path),
                    // Present at both ends: an edit, or a reorder.
                    (Some(_), Some(path)) => {
                        if operation == ChangeOperation::Reordered {
                            ("modified", "reordered", path)
                        } else {
                            ("modified", "modified", path)
                        }
                    }
                    // Added and deleted again on the branch: nothing to show.
                    (None, None) => continue,
                }
            };

            let info = NodeDiffInfo {
                node_id,
                workspace,
                path,
                operation: operation_str.to_string(),
                translation_locale: locale,
            };
            match bucket {
                "added" => diff.added.push(info),
                "deleted" => diff.deleted.push(info),
                _ => diff.modified.push(info),
            }
        }

        Ok(diff)
    }
}

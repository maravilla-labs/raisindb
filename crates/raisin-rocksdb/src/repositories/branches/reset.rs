//! Resetting a branch to another branch's state.
//!
//! `set_head` moves the head POINTER only. A branch's data is its own copy of
//! the keys (see `copy.rs`), so pointing a branch at a newer revision of
//! another branch leaves it reading its old data while `compare` reports no
//! difference. A reset replaces the data and the pointer as one operation: the
//! branch's keys are purged (`purge.rs`), the source's keys up to its head are
//! copied in exactly as a fork does, and the record gets the source's head.
//!
//! The record (name, protection, description, creator) is kept. While the copy
//! runs the head is parked at the empty revision, so a failure part-way leaves
//! a branch that reads as empty and can be reset again, never one that claims
//! a head its data does not have. Writers to the branch must be quiet during
//! the reset: the caller (an agent sandbox between runs) owns that.

use raisin_context::Branch;
use raisin_error::Result;
use raisin_hlc::HLC;
use raisin_storage::BranchRepository;
use std::collections::HashMap;

use super::{lock_branch_record, BranchRepositoryImpl};
use crate::{cf, cf_handle, keys};

impl BranchRepositoryImpl {
    pub(crate) async fn reset_branch_impl(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch_name: &str,
        from_branch: &str,
    ) -> Result<Branch> {
        raisin_storage::agent_sandbox::validate_key_name("tenant", tenant_id)?;
        raisin_storage::agent_sandbox::validate_key_name("repository", repo_id)?;
        raisin_storage::agent_sandbox::validate_key_name("branch", branch_name)?;
        raisin_storage::agent_sandbox::validate_key_name("source branch", from_branch)?;
        if branch_name == from_branch {
            return Err(raisin_error::Error::Validation(
                "a branch cannot be reset to itself".to_string(),
            ));
        }

        let _branch_lock = lock_branch_record(tenant_id, repo_id, branch_name).await;

        let mut branch = self
            .get_branch(tenant_id, repo_id, branch_name)
            .await?
            .ok_or_else(|| {
                raisin_error::Error::NotFound(format!("Branch '{branch_name}' not found"))
            })?;
        if branch.protected {
            return Err(raisin_error::Error::Forbidden(format!(
                "Cannot reset protected branch '{branch_name}'"
            )));
        }
        let source = self
            .get_branch(tenant_id, repo_id, from_branch)
            .await?
            .ok_or_else(|| {
                raisin_error::Error::NotFound(format!("Branch '{from_branch}' not found"))
            })?;

        let record_key = keys::branch_key(tenant_id, repo_id, branch_name);
        let record_cf = cf_handle(&self.db, cf::BRANCHES)?;
        let write_record = |b: &Branch| -> Result<()> {
            let value = rmp_serde::to_vec(b)
                .map_err(|e| raisin_error::Error::storage(format!("Serialization error: {e}")))?;
            self.db
                .put_cf(record_cf, &record_key, value)
                .map_err(|e| raisin_error::Error::storage(e.to_string()))
        };

        // Park the head at the empty revision, drop the data and the derived
        // repair state, then bring the source's state in.
        let original_head = branch.head;
        branch.head = HLC::new(0, 0);
        let mut batch = rocksdb::WriteBatch::default();
        crate::management::async_indexing::repair::forget_branch_rebuild_state(
            &self.db,
            &mut batch,
            tenant_id,
            repo_id,
            branch_name,
        )?;
        batch.put_cf(
            record_cf,
            &record_key,
            rmp_serde::to_vec(&branch)
                .map_err(|e| raisin_error::Error::storage(format!("Serialization error: {e}")))?,
        );
        self.db
            .write(batch)
            .map_err(|e| raisin_error::Error::storage(e.to_string()))?;
        super::purge::purge_branch_keys(&self.db, tenant_id, repo_id, branch_name)?;

        self.copy_branch_indexes(tenant_id, repo_id, from_branch, branch_name, &source.head)
            .await?;
        let inherited = crate::compound_state::CompoundStateStore::new(self.db.clone())
            .inherit_on_fork(tenant_id, repo_id, from_branch, branch_name, &source.head)?;
        if inherited.withheld > 0 {
            crate::management::async_indexing::repair::request_compound_builds(
                &self.db,
                tenant_id,
                repo_id,
                branch_name,
            );
        }

        branch.head = source.head;
        branch.created_from = Some(source.head);
        write_record(&branch)?;
        tracing::info!(
            tenant_id,
            repo_id,
            branch = branch_name,
            from = from_branch,
            from_head = %source.head,
            previous_head = %original_head,
            "branch reset"
        );

        if let Some(ref capture) = self.operation_capture {
            if capture.is_enabled() {
                let _op = capture
                    .capture_operation_with_revision(
                        tenant_id.to_string(),
                        repo_id.to_string(),
                        branch_name.to_string(),
                        raisin_replication::OpType::UpdateBranch {
                            branch: branch.clone(),
                        },
                        "system".to_string(),
                        Some(format!("Branch '{branch_name}' reset to '{from_branch}'")),
                        true,
                        Some(source.head),
                    )
                    .await;
            }
        }

        // The derived indexes (fulltext, embeddings) follow the same event a
        // fork announces.
        if let Some(ref event_bus) = self.event_bus {
            let mut metadata = HashMap::new();
            metadata.insert(
                "source_branch".to_string(),
                serde_json::Value::String(from_branch.to_string()),
            );
            event_bus.publish(raisin_events::Event::Repository(
                raisin_events::RepositoryEvent {
                    tenant_id: tenant_id.to_string(),
                    repository_id: repo_id.to_string(),
                    kind: raisin_events::RepositoryEventKind::BranchCreated,
                    workspace: None,
                    revision_id: Some(source.head.to_string()),
                    branch_name: Some(branch_name.to_string()),
                    tag_name: None,
                    message: None,
                    actor: Some("system".to_string()),
                    metadata: Some(metadata),
                },
            ));
        }
        Ok(branch)
    }
}

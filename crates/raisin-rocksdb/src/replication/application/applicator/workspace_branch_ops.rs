//! Branch, revision metadata, and tag operations
//!
//! Workspace record application lives in the sibling `workspace_ops` module,
//! because it carries its own last-write-wins guard.

use crate::{cf, cf_handle, keys};
use raisin_error::Result;
use raisin_replication::Operation;

use super::super::db_helpers::serialize_and_write_compact;
use super::OperationApplicator;

impl OperationApplicator {
    /// Apply a branch update operation
    ///
    /// UpdateBranch operations can arrive out of order (network delays, retries),
    /// so this is last-write-wins BY REVISION, not by arrival order: an incoming
    /// head is only applied if it is not older than what's already stored,
    /// otherwise a delayed/duplicate peer message would silently regress head and
    /// hide already-visible local writes (the same class of bug fixed in
    /// `RocksDBTransaction::update_branch_head` for the local commit path).
    pub(in crate::replication::application) async fn apply_update_branch(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch: &raisin_context::Branch,
        op: &Operation,
    ) -> Result<()> {
        let revision = Self::op_revision(op)?;

        tracing::info!(
            "📥 Applying branch update: {}/{}/{} from node {} with revision {}",
            tenant_id,
            repo_id,
            branch.name,
            op.cluster_node_id,
            revision
        );

        use raisin_storage::BranchRepository;
        let current_head = self
            .branch_repo
            .get_branch(tenant_id, repo_id, &branch.name)
            .await
            .ok()
            .flatten()
            .map(|b| b.head);

        if let Some(current_head) = current_head {
            if branch.head < current_head {
                tracing::warn!(
                    "⏪ Ignoring older UpdateBranch: incoming {} < current {} ({}/{}/{})",
                    branch.head,
                    current_head,
                    tenant_id,
                    repo_id,
                    branch.name
                );
                return Ok(());
            }
        }

        if current_head.is_none() {
            // A branch new to this node (possibly re-created under a deleted
            // one's name) inherits no repair state: see `create_branch`.
            let mut batch = rocksdb::WriteBatch::default();
            crate::management::async_indexing::repair::forget_branch_rebuild_state(
                &self.db,
                &mut batch,
                tenant_id,
                repo_id,
                &branch.name,
            )?;
            self.db
                .write(batch)
                .map_err(|e| raisin_error::Error::storage(e.to_string()))?;
        }

        let key = keys::branch_key(tenant_id, repo_id, &branch.name);
        let cf = cf_handle(&self.db, cf::BRANCHES)?;

        serialize_and_write_compact(
            &self.db,
            cf,
            key,
            branch,
            &format!(
                "apply_update_branch_{}/{}/{}",
                tenant_id, repo_id, branch.name
            ),
        )?;
        if current_head.is_none() {
            // A branch new here has no `NODE_DELETES` readiness (its record
            // was forgotten above): ask for its backfill now that it exists.
            crate::node_delete_index::auto::request_backfill(
                &self.db,
                tenant_id,
                repo_id,
                &branch.name,
            );
        }

        tracing::info!(
            "✅ Branch applied successfully: {}/{}/{}",
            tenant_id,
            repo_id,
            branch.name
        );
        Ok(())
    }

    /// Apply a branch reset: the same purge and copy the origin ran, taken from
    /// THIS node's copy of the source branch. Unlike `UpdateBranch` this may
    /// move the head backwards, so it has no last-write-wins guard; the replay
    /// engine applies it individually, never folded into a newer update.
    ///
    /// The source must already be at the revision the origin copied from. If
    /// this node is behind, the apply fails (and is retried) rather than copy a
    /// source that is missing entries, which would leave the branch different
    /// from the origin's.
    pub(in crate::replication::application) async fn apply_reset_branch(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch: &raisin_context::Branch,
        from_branch: &str,
        op: &Operation,
    ) -> Result<()> {
        use raisin_storage::BranchRepository;
        tracing::info!(
            "Applying branch reset: {}/{}/{} from '{}' (origin node {}, head {})",
            tenant_id,
            repo_id,
            branch.name,
            from_branch,
            op.cluster_node_id,
            branch.head
        );
        let source = self
            .branch_repo
            .get_branch(tenant_id, repo_id, from_branch)
            .await?
            .ok_or_else(|| {
                raisin_error::Error::NotFound(format!(
                    "reset of '{}' needs branch '{from_branch}', which this node does not have yet",
                    branch.name
                ))
            })?;
        if source.head < branch.head {
            return Err(raisin_error::Error::storage(format!(
                "reset of '{}' needs '{from_branch}' at {}, this node is at {}",
                branch.name, branch.head, source.head
            )));
        }
        self.branch_repo
            .reset_local(
                tenant_id,
                repo_id,
                &branch.name,
                from_branch,
                branch.head,
                Some(branch),
            )
            .await?;
        Ok(())
    }

    /// Apply a revision metadata creation operation
    pub(in crate::replication::application) async fn apply_create_revision_meta(
        &self,
        tenant_id: &str,
        repo_id: &str,
        revision_meta: &raisin_storage::RevisionMeta,
        op: &Operation,
    ) -> Result<()> {
        let _revision = Self::op_revision(op)?;

        tracing::info!(
            "📥 Applying revision metadata: {}/{} revision={} branch={} from node {}",
            tenant_id,
            repo_id,
            revision_meta.revision,
            revision_meta.branch,
            op.cluster_node_id
        );

        let key = keys::revision_meta_key(tenant_id, repo_id, &revision_meta.revision);
        let cf = cf_handle(&self.db, cf::REVISIONS)?;

        let value = rmp_serde::to_vec(&revision_meta).map_err(|e| {
            raisin_error::Error::storage(format!("RevisionMeta serialization error: {}", e))
        })?;

        self.db
            .put_cf(cf, key, value)
            .map_err(|e| raisin_error::Error::storage(e.to_string()))?;

        tracing::info!(
            "✅ Revision metadata applied: {}/{} revision={}",
            tenant_id,
            repo_id,
            revision_meta.revision
        );
        Ok(())
    }

    /// Apply a branch delete operation
    pub(in crate::replication::application) async fn apply_delete_branch(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch_id: &str,
        op: &Operation,
    ) -> Result<()> {
        let revision = Self::op_revision(op)?;

        tracing::info!(
            "📥 Applying branch delete: {}/{}/{} from node {} with revision {}",
            tenant_id,
            repo_id,
            branch_id,
            op.cluster_node_id,
            revision
        );

        let key = keys::branch_key(tenant_id, repo_id, branch_id);
        let cf = cf_handle(&self.db, cf::BRANCHES)?;

        // The branch's repair state records go with it (see `delete_branch`).
        let mut batch = rocksdb::WriteBatch::default();
        crate::management::async_indexing::repair::forget_branch_rebuild_state(
            &self.db, &mut batch, tenant_id, repo_id, branch_id,
        )?;
        batch.delete_cf(cf, key);
        self.db
            .write(batch)
            .map_err(|e| raisin_error::Error::storage(e.to_string()))?;

        // The origin purged the branch's data; so does every replica.
        crate::repositories::purge_branch_in_background(&self.db, tenant_id, repo_id, branch_id);

        tracing::info!(
            "✅ Branch deleted successfully: {}/{}/{}",
            tenant_id,
            repo_id,
            branch_id
        );
        Ok(())
    }

    /// Apply a tag creation operation
    pub(in crate::replication::application) async fn apply_create_tag(
        &self,
        tenant_id: &str,
        repo_id: &str,
        tag_name: &str,
        revision: &str,
        op: &Operation,
    ) -> Result<()> {
        tracing::info!(
            "📥 Applying tag creation: {}/{}/{} -> {} from node {}",
            tenant_id,
            repo_id,
            tag_name,
            revision,
            op.cluster_node_id
        );

        let key = keys::tag_key(tenant_id, repo_id, tag_name);
        let cf = cf_handle(&self.db, cf::TAGS)?;

        self.db
            .put_cf(cf, key, revision.as_bytes())
            .map_err(|e| raisin_error::Error::storage(e.to_string()))?;

        tracing::info!(
            "✅ Tag created successfully: {}/{}/{}",
            tenant_id,
            repo_id,
            tag_name
        );
        Ok(())
    }

    /// Apply a tag deletion operation
    pub(in crate::replication::application) async fn apply_delete_tag(
        &self,
        tenant_id: &str,
        repo_id: &str,
        tag_name: &str,
        op: &Operation,
    ) -> Result<()> {
        tracing::info!(
            "📥 Applying tag delete: {}/{}/{} from node {}",
            tenant_id,
            repo_id,
            tag_name,
            op.cluster_node_id
        );

        let key = keys::tag_key(tenant_id, repo_id, tag_name);
        let cf = cf_handle(&self.db, cf::TAGS)?;

        self.db
            .delete_cf(cf, key)
            .map_err(|e| raisin_error::Error::storage(e.to_string()))?;

        tracing::info!(
            "✅ Tag deleted successfully: {}/{}/{}",
            tenant_id,
            repo_id,
            tag_name
        );
        Ok(())
    }
}

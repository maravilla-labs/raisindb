//! Branch CRUD operations
//!
//! Provides basic create, read, update, delete operations for branches,
//! implementing the BranchRepository trait.

mod batch_ops;
mod management;

pub(crate) use batch_ops::HeadWrite;

use crate::{cf, cf_handle, keys};
use raisin_context::{
    Branch, BranchDiff, BranchDivergence, ConflictResolution, MergeConflict, MergeResult,
    MergeStrategy,
};
use raisin_error::Result;
use raisin_hlc::HLC;
use raisin_storage::jobs::{JobContext, JobType};
use raisin_storage::BranchRepository;
use std::collections::HashMap;

use super::{lock_branch_record, BranchRepositoryImpl};

impl BranchRepository for BranchRepositoryImpl {
    async fn create_branch(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch_name: &str,
        created_by: &str,
        from_revision: Option<HLC>,
        upstream_branch: Option<String>,
        protected: bool,
        include_revision_history: bool,
    ) -> Result<Branch> {
        // The historical signature, expressed in terms of the options one: the
        // upstream doubles as the fork source, which is what every caller of
        // this form means by it.
        self.create_branch_with_options(
            tenant_id,
            repo_id,
            branch_name,
            created_by,
            raisin_storage::CreateBranchOptions {
                source_branch: upstream_branch.clone(),
                from_revision,
                upstream_branch,
                protected,
                include_revision_history,
                description: None,
            },
        )
        .await
    }

    async fn create_branch_with_options(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch_name: &str,
        created_by: &str,
        options: raisin_storage::CreateBranchOptions,
    ) -> Result<Branch> {
        let raisin_storage::CreateBranchOptions {
            source_branch,
            from_revision,
            upstream_branch,
            protected,
            include_revision_history,
            description,
        } = options;

        // Names become key bytes; see `validate_key_name`.
        raisin_storage::agent_sandbox::validate_key_name("tenant", tenant_id)?;
        raisin_storage::agent_sandbox::validate_key_name("repository", repo_id)?;
        raisin_storage::agent_sandbox::validate_key_name("branch", branch_name)?;

        // The branch to COPY FROM. Falls back to the upstream when no source was
        // named — that is what the positional `create_branch` means — and to
        // `main` only when neither was given.
        let explicit_source = source_branch.clone().or_else(|| upstream_branch.clone());
        let source_branch_for_indexes = explicit_source.as_deref().unwrap_or("main").to_string();

        // When no explicit revision is given but a source branch was explicitly
        // requested (e.g. `fromBranch: "main"`), fork from that branch's current
        // HEAD so the new branch is a real copy (nodes, indexes, archetypes, ...)
        // rather than an empty branch. Without this, `fromBranch`-only creates
        // produced an empty branch and archetype lookups failed on it.
        let effective_revision = match from_revision {
            Some(rev) => Some(rev),
            None if explicit_source.is_some() => self
                .get_branch(tenant_id, repo_id, &source_branch_for_indexes)
                .await?
                .map(|b| b.head),
            None => None,
        };

        let branch = Branch {
            name: branch_name.to_string(),
            head: effective_revision.unwrap_or_else(|| HLC::new(0, 0)),
            created_at: chrono::Utc::now(),
            created_by: created_by.to_string(),
            created_from: effective_revision,
            upstream_branch,
            protected,
            description,
        };

        let key = keys::branch_key(tenant_id, repo_id, branch_name);
        let value = rmp_serde::to_vec(&branch)
            .map_err(|e| raisin_error::Error::storage(format!("Serialization error: {}", e)))?;

        // A branch created under the name of a deleted one starts with no
        // repair state: an inherited `property_index` `done` would turn on
        // skip-unchanged over an index this node never rebuilt.
        // (Only when no record exists: re-putting a live branch keeps it.)
        let cf = cf_handle(&self.db, cf::BRANCHES)?;
        let mut batch = rocksdb::WriteBatch::default();
        let exists = self
            .db
            .get_cf(cf, &key)
            .map_err(|e| raisin_error::Error::storage(e.to_string()))?
            .is_some();
        if !exists {
            crate::management::async_indexing::repair::forget_branch_rebuild_state(
                &self.db,
                &mut batch,
                tenant_id,
                repo_id,
                branch_name,
            )?;
        }
        batch.put_cf(cf, key, value);
        self.db
            .write(batch)
            .map_err(|e| raisin_error::Error::storage(e.to_string()))?;
        // A new branch has no `property_index` rebuild here: queue it in the
        // background (plan Phase 7b). A fork asks once its index copy is done
        // (`copy_branch_indexes`), never before.
        if !exists && effective_revision.is_none() {
            crate::management::async_indexing::repair::request_property_index_rebuild(
                &self.db,
                tenant_id,
                repo_id,
                Some(branch_name),
            );
            // Nor a `NODE_DELETES` readiness (a fork asks after its copy).
            crate::node_delete_index::auto::request_backfill(
                &self.db,
                tenant_id,
                repo_id,
                branch_name,
            );
        }

        // Capture operation for replication WITH the initial branch head as the revision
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
                        created_by.to_string(),
                        Some(format!("Branch '{}' created", branch_name)),
                        true,
                        Some(branch.head),
                    )
                    .await;
            }
        }

        // Copy revision-aware indexes from source branch up to the effective revision
        if let Some(ref max_revision) = effective_revision {
            tracing::info!(
                "Copying indexes from branch '{}' at revision {:?} to new branch '{}'",
                source_branch_for_indexes,
                max_revision,
                branch_name
            );

            self.copy_branch_indexes(
                tenant_id,
                repo_id,
                &source_branch_for_indexes,
                branch_name,
                max_revision,
            )
            .await?;
            // The copied compound keyspace is as complete as the source's
            // when the fork is at or above each index's build floor: so is
            // its build state then. Below a floor the copy has holes; that
            // index is `NotBuilt` on the fork and built there in the
            // background (see `compound_state::fork`).
            let inherited = crate::compound_state::CompoundStateStore::new(self.db.clone())
                .inherit_on_fork(
                    tenant_id,
                    repo_id,
                    &source_branch_for_indexes,
                    branch_name,
                    max_revision,
                )?;
            if inherited.withheld > 0 {
                crate::management::async_indexing::repair::request_compound_builds(
                    &self.db,
                    tenant_id,
                    repo_id,
                    branch_name,
                );
            }

            // Queue background job to copy revision history if requested
            if include_revision_history {
                if let (Some(job_registry), Some(job_data_store)) =
                    (&self.job_registry, &self.job_data_store)
                {
                    let job_type = JobType::RevisionHistoryCopy {
                        source_branch: source_branch_for_indexes.clone(),
                        target_branch: branch_name.to_string(),
                        up_to_revision: *max_revision,
                    };

                    let context = JobContext {
                        tenant_id: tenant_id.to_string(),
                        repo_id: repo_id.to_string(),
                        branch: branch_name.to_string(),
                        workspace_id: String::new(),
                        revision: *max_revision,
                        metadata: HashMap::new(),
                    };

                    // Store job context BEFORE registering so dispatch can
                    // never observe the job without its context.
                    let job_id = raisin_storage::jobs::JobId::new();
                    if let Err(e) = job_data_store.put(&job_id, &context) {
                        tracing::error!(
                            job_id = %job_id,
                            error = %e,
                            "Failed to store job context for revision history copy"
                        );
                    } else {
                        match job_registry
                            .register_job_with_id(
                                job_id.clone(),
                                job_type.clone(),
                                tenant_id.to_string(),
                                None,
                                None,
                                None,
                            )
                            .await
                        {
                            Ok(_) => {
                                tracing::info!(
                                    job_id = %job_id,
                                    source_branch = %source_branch_for_indexes,
                                    target_branch = %branch_name,
                                    up_to_revision = %max_revision,
                                    "Enqueued revision history copy job"
                                );
                            }
                            Err(e) => {
                                tracing::error!(
                                    error = %e,
                                    source_branch = %source_branch_for_indexes,
                                    target_branch = %branch_name,
                                    "Failed to enqueue revision history copy job"
                                );
                            }
                        }
                    }
                } else {
                    tracing::debug!(
                        "Job system not configured, skipping revision history copy job"
                    );
                }
            }
        }

        // Announce the branch. The job event handler turns this into the
        // fulltext and embedding branch-copy jobs; nothing else copies the
        // derived indexes, so a branch created without this event searched
        // an empty vector index until someone ran REBUILD VECTOR INDEX.
        if let Some(ref event_bus) = self.event_bus {
            let mut metadata = HashMap::new();
            metadata.insert(
                "source_branch".to_string(),
                serde_json::Value::String(source_branch_for_indexes.clone()),
            );
            event_bus.publish(raisin_events::Event::Repository(
                raisin_events::RepositoryEvent {
                    tenant_id: tenant_id.to_string(),
                    repository_id: repo_id.to_string(),
                    kind: raisin_events::RepositoryEventKind::BranchCreated,
                    workspace: None,
                    revision_id: effective_revision.map(|r| r.to_string()),
                    branch_name: Some(branch_name.to_string()),
                    tag_name: None,
                    message: None,
                    actor: Some(created_by.to_string()),
                    metadata: Some(metadata),
                },
            ));
        }

        Ok(branch)
    }

    async fn get_branch(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch_name: &str,
    ) -> Result<Option<Branch>> {
        let key = keys::branch_key(tenant_id, repo_id, branch_name);
        let cf = cf_handle(&self.db, cf::BRANCHES)?;

        match self.db.get_cf(cf, &key) {
            Ok(Some(bytes)) => {
                let branch: Branch = rmp_serde::from_slice(&bytes).map_err(|e| {
                    raisin_error::Error::storage(format!("Deserialization error: {}", e))
                })?;
                Ok(Some(branch))
            }
            Ok(None) => Ok(None),
            Err(e) => Err(raisin_error::Error::storage(e.to_string())),
        }
    }

    async fn list_branches(&self, tenant_id: &str, repo_id: &str) -> Result<Vec<Branch>> {
        let prefix = keys::KeyBuilder::new()
            .push(tenant_id)
            .push(repo_id)
            .push("branches")
            .build_prefix();

        let cf = cf_handle(&self.db, cf::BRANCHES)?;
        let prefix_clone = prefix.clone();
        let iter = crate::prefix_scan(&self.db, cf, prefix);

        let mut branches = Vec::new();

        for item in iter {
            let (key, value) = item.map_err(|e| raisin_error::Error::storage(e.to_string()))?;

            if !key.starts_with(&prefix_clone) {
                break;
            }

            let branch: Branch = rmp_serde::from_slice(&value).map_err(|e| {
                raisin_error::Error::storage(format!("Deserialization error: {}", e))
            })?;
            branches.push(branch);
        }

        Ok(branches)
    }

    async fn delete_branch(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch_name: &str,
    ) -> Result<bool> {
        let key = keys::branch_key(tenant_id, repo_id, branch_name);
        let cf = cf_handle(&self.db, cf::BRANCHES)?;

        let branch_opt = self
            .db
            .get_cf(cf, &key)
            .map_err(|e| raisin_error::Error::storage(e.to_string()))?
            .map(|bytes| {
                rmp_serde::from_slice::<Branch>(&bytes).map_err(|e| {
                    raisin_error::Error::storage(format!("Deserialization error: {}", e))
                })
            })
            .transpose()?;

        if let Some(branch) = branch_opt {
            if branch.protected {
                return Err(raisin_error::Error::Forbidden(format!(
                    "Cannot delete protected branch '{}'",
                    branch_name
                )));
            }

            // The branch's repair state records go with it (see create).
            let mut batch = rocksdb::WriteBatch::default();
            crate::management::async_indexing::repair::forget_branch_rebuild_state(
                &self.db,
                &mut batch,
                tenant_id,
                repo_id,
                branch_name,
            )?;
            batch.delete_cf(cf, key);
            self.db
                .write(batch)
                .map_err(|e| raisin_error::Error::storage(e.to_string()))?;

            // The record is gone; give its data back too (a replica does the
            // same when it applies the delete).
            super::purge::purge_branch_in_background(&self.db, tenant_id, repo_id, branch_name);

            if let Some(ref capture) = self.operation_capture {
                if capture.is_enabled() {
                    let _op = capture
                        .capture_operation_with_revision(
                            tenant_id.to_string(),
                            repo_id.to_string(),
                            branch_name.to_string(),
                            raisin_replication::OpType::DeleteBranch {
                                branch_id: branch_name.to_string(),
                            },
                            "system".to_string(),
                            Some(format!("Branch '{}' deleted", branch_name)),
                            true,
                            Some(branch.head),
                        )
                        .await;
                }
            }

            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn get_head(&self, tenant_id: &str, repo_id: &str, branch_name: &str) -> Result<HLC> {
        let branch = self
            .get_branch(tenant_id, repo_id, branch_name)
            .await?
            .ok_or_else(|| {
                raisin_error::Error::NotFound(format!("Branch '{}' not found", branch_name))
            })?;

        Ok(branch.head)
    }

    async fn update_head(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch_name: &str,
        new_head: HLC,
    ) -> Result<()> {
        // Held until the record is written: see `branches/head.rs`.
        let _branch_lock = lock_branch_record(tenant_id, repo_id, branch_name).await;

        let mut branch = self
            .get_branch(tenant_id, repo_id, branch_name)
            .await?
            .ok_or_else(|| {
                raisin_error::Error::NotFound(format!("Branch '{}' not found", branch_name))
            })?;

        if branch.protected {
            return Err(raisin_error::Error::Forbidden(format!(
                "Cannot modify protected branch '{}': branch is protected from commits",
                branch_name
            )));
        }

        // Monotonic advance: concurrent commits read-modify-write this record,
        // and an unconditional assignment lets an earlier revision overwrite a
        // later one (lost update) - committed nodes then sit ABOVE the head and
        // are invisible to reads/trigger matching until the next write. Commits
        // may only move the head forward; deliberate rollbacks use set_head().
        if new_head <= branch.head {
            tracing::debug!(
                "update_head: skipping non-advancing head update branch={} current={:?} candidate={:?}",
                branch_name,
                branch.head,
                new_head
            );
            return Ok(());
        }
        branch.head = new_head;

        let key = keys::branch_key(tenant_id, repo_id, branch_name);
        let value = rmp_serde::to_vec(&branch)
            .map_err(|e| raisin_error::Error::storage(format!("Serialization error: {}", e)))?;

        let cf = cf_handle(&self.db, cf::BRANCHES)?;
        self.db
            .put_cf(cf, key, value)
            .map_err(|e| raisin_error::Error::storage(e.to_string()))?;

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
                        Some(format!("Branch '{}' head updated", branch_name)),
                        true,
                        Some(new_head),
                    )
                    .await;
            }
        }

        Ok(())
    }

    async fn set_head(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch_name: &str,
        new_head: HLC,
    ) -> Result<()> {
        // Held until the record is written: see `branches/head.rs`.
        let _branch_lock = lock_branch_record(tenant_id, repo_id, branch_name).await;

        let mut branch = self
            .get_branch(tenant_id, repo_id, branch_name)
            .await?
            .ok_or_else(|| {
                raisin_error::Error::NotFound(format!("Branch '{}' not found", branch_name))
            })?;

        if branch.protected {
            return Err(raisin_error::Error::Forbidden(format!(
                "Cannot modify protected branch '{}': branch is protected from commits",
                branch_name
            )));
        }

        // An agent sandbox is only ever replaced as a whole (`reset_branch`):
        // a pointer move leaves its merge base and its data out of step.
        if raisin_storage::agent_sandbox::is_agent_sandbox(branch_name) {
            return Err(raisin_error::Error::Validation(format!(
                "Cannot move the head of agent sandbox branch '{branch_name}': use reset_branch"
            )));
        }

        // The head is a pointer into the branch's OWN keys. Moving it backwards
        // is consistent (entries above it are simply not visible) and is the
        // deliberate rollback this call is for. Moving it FORWARD to a revision
        // the branch holds no data for makes the pointer and the data disagree:
        // reads still return the old data while `compare` reports no
        // difference. That is what `reset_branch` (data and pointer together)
        // is for.
        if new_head > branch.head && branch.head != HLC::new(0, 0) {
            return Err(raisin_error::Error::Validation(format!(
                "Cannot move the head of branch '{branch_name}' forward: the branch holds no data \
                 for that revision. Use reset_branch to take another branch's state."
            )));
        }
        branch.head = new_head;

        let key = keys::branch_key(tenant_id, repo_id, branch_name);
        let value = rmp_serde::to_vec(&branch)
            .map_err(|e| raisin_error::Error::storage(format!("Serialization error: {}", e)))?;

        let cf = cf_handle(&self.db, cf::BRANCHES)?;
        self.db
            .put_cf(cf, key, value)
            .map_err(|e| raisin_error::Error::storage(e.to_string()))?;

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
                        Some(format!("Branch '{}' head set (reset)", branch_name)),
                        true,
                        Some(new_head),
                    )
                    .await;
            }
        }

        Ok(())
    }

    async fn reset_branch(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch_name: &str,
        from_branch: &str,
    ) -> Result<Branch> {
        self.reset_branch_impl(tenant_id, repo_id, branch_name, from_branch)
            .await
    }

    async fn set_upstream_branch(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch_name: &str,
        upstream: Option<String>,
    ) -> Result<()> {
        BranchRepositoryImpl::set_upstream_branch(
            self,
            tenant_id,
            repo_id,
            branch_name,
            upstream.as_deref(),
        )
        .await?;
        Ok(())
    }

    async fn set_protected(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch_name: &str,
        protected: bool,
    ) -> Result<()> {
        BranchRepositoryImpl::set_protected(self, tenant_id, repo_id, branch_name, protected)
            .await?;
        Ok(())
    }

    async fn set_description(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch_name: &str,
        description: Option<String>,
    ) -> Result<()> {
        BranchRepositoryImpl::set_description(
            self,
            tenant_id,
            repo_id,
            branch_name,
            description.as_deref(),
        )
        .await?;
        Ok(())
    }

    async fn calculate_divergence(
        &self,
        tenant_id: &str,
        repo_id: &str,
        current_branch: &str,
        base_branch: &str,
    ) -> Result<BranchDivergence> {
        BranchRepositoryImpl::calculate_divergence(
            self,
            tenant_id,
            repo_id,
            current_branch,
            base_branch,
        )
        .await
    }

    async fn diff_branches(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch: &str,
        base_branch: &str,
    ) -> Result<BranchDiff> {
        BranchRepositoryImpl::diff_branches(self, tenant_id, repo_id, branch, base_branch).await
    }

    async fn merge_branches(
        &self,
        tenant_id: &str,
        repo_id: &str,
        target_branch: &str,
        source_branch: &str,
        strategy: MergeStrategy,
        message: &str,
        actor: &str,
    ) -> Result<MergeResult> {
        BranchRepositoryImpl::merge_branches(
            self,
            tenant_id,
            repo_id,
            target_branch,
            source_branch,
            strategy,
            message,
            actor,
        )
        .await
    }

    async fn find_merge_conflicts(
        &self,
        tenant_id: &str,
        repo_id: &str,
        target_branch: &str,
        source_branch: &str,
    ) -> Result<Vec<MergeConflict>> {
        BranchRepositoryImpl::find_merge_conflicts(
            self,
            tenant_id,
            repo_id,
            target_branch,
            source_branch,
        )
        .await
    }

    async fn resolve_merge_with_resolutions(
        &self,
        tenant_id: &str,
        repo_id: &str,
        target_branch: &str,
        source_branch: &str,
        resolutions: Vec<ConflictResolution>,
        message: &str,
        actor: &str,
    ) -> Result<MergeResult> {
        BranchRepositoryImpl::resolve_merge_with_resolutions(
            self,
            tenant_id,
            repo_id,
            target_branch,
            source_branch,
            resolutions,
            message,
            actor,
        )
        .await
    }
}

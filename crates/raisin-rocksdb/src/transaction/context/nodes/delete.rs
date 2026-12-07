//! Node deletion operations
//!
//! This module contains the implementation of node deletion operations for transactions:
//! - `delete_node`: Delete a node with tombstone marker
//! - `delete_path_index`: Delete a path index entry with tombstone marker
//!
//! # Key Features
//!
//! ## Tombstoning
//!
//! Uses MVCC tombstone marker (b"T") instead of deleting keys.
//! This preserves time-travel semantics for historical queries.
//!
//! ## Single Source of Truth
//!
//! This module delegates to `crate::tombstones::add_node_tombstones()` for all
//! tombstone writing. This ensures that both transaction and repository delete
//! paths write identical tombstones to all column families.
//!
//! ## WARNING
//!
//! `delete_node` does NOT check for children or cascade delete.
//! Caller is responsible for ensuring node has no children, or for calling
//! delete_descendants() first. This is intentional for transactions because:
//! 1. Bulk operations (imports, migrations) need fine control over deletion order
//! 2. Tree deletions should delete children explicitly (makes operation visible in logs)
//! 3. Transactions can't easily cascade across multiple nodes atomically
//!
//! For safe single-node deletes with cascade, use NodeRepository::delete() instead.

use raisin_error::Result;

use crate::tombstones::{
    add_node_tombstones, TombstoneColumnFamilies, TombstoneContext, TOMBSTONE,
};
use crate::transaction::change_types::NodeChange;
use crate::transaction::RocksDBTransaction;
use crate::{cf, cf_handle, keys};

/// Delete a node from the transaction
///
/// # WARNING
///
/// This method does NOT check for children or cascade delete.
/// Caller is responsible for ensuring node has no children, or for calling
/// delete_descendants() first. This is intentional for transactions because:
/// 1. Bulk operations (imports, migrations) need fine control over deletion order
/// 2. Tree deletions should delete children explicitly (makes operation visible in logs)
/// 3. Transactions can't easily cascade across multiple nodes atomically
///
/// For safe single-node deletes with cascade, use NodeRepository::delete() instead.
///
/// # Tombstoning
///
/// Uses MVCC tombstone marker (b"T") instead of deleting keys.
/// This preserves time-travel semantics for historical queries.
///
/// # Arguments
///
/// * `tx` - The transaction instance
/// * `workspace` - The workspace containing the node
/// * `node_id` - The ID of the node to delete
///
/// # Returns
///
/// Ok(()) on success, Error if node not found or storage failure
pub async fn delete_node(tx: &RocksDBTransaction, workspace: &str, node_id: &str) -> Result<()> {
    // WARNING: This method does NOT check for children or cascade delete.
    // Caller is responsible for ensuring node has no children, or for calling
    // delete_descendants() first. This is intentional for transactions because:
    // 1. Bulk operations (imports, migrations) need fine control over deletion order
    // 2. Tree deletions should delete children explicitly (makes operation visible in logs)
    // 3. Transactions can't easily cascade across multiple nodes atomically
    //
    // For safe single-node deletes with cascade, use NodeRepository::delete() instead.

    // 1. Get metadata
    let (tenant_id, repo_id, branch) = {
        let meta = tx
            .metadata
            .lock()
            .map_err(|e| raisin_error::Error::storage(format!("Lock error: {}", e)))?;
        (
            meta.tenant_id.clone(),
            meta.repo_id.clone(),
            meta.branch.clone().ok_or_else(|| {
                raisin_error::Error::Validation("Branch not set in transaction".into())
            })?,
        )
    };

    // 2. Get current node to know what indexes to clean up — after recording
    // the node's stored versions (plan Phase 7b): the commit re-checks them
    // under the node's commit lock and re-derives the delete's property and
    // compound tombstones when they changed. Only for the node's first write
    // in this transaction (an earlier write's check already covers it).
    let pending_check = tx.pending_delta_check(
        &crate::indexing::IndexCtx::new(&tenant_id, &repo_id, &branch, workspace),
        node_id,
    )?;
    let node = super::read::get_node(tx, workspace, node_id)
        .await?
        .ok_or_else(|| raisin_error::Error::NotFound(format!("Node {} not found", node_id)))?;

    // 2a. Check DELETE permission - SECURITY: deny-by-default if no auth context.
    // Clone the auth context out of the guard so it is released before the async
    // graph-resolver evaluation.
    let auth_opt = {
        let meta = tx
            .metadata
            .lock()
            .map_err(|e| raisin_error::Error::storage(format!("Lock error: {}", e)))?;
        meta.auth_context.clone()
    };
    {
        match auth_opt {
            Some(auth) => {
                super::create::guard_trusted_issuers(
                    &auth,
                    &node.node_type,
                    &node.path,
                    Some(&node),
                    None,
                )?;
                use raisin_core::services::rls_filter;
                use raisin_models::permissions::{Operation, PermissionScope};
                use raisin_storage::{scope::BranchScope, Storage};

                // Create permission scope from transaction context
                let (tid, rid, br): (&str, &str, &str) = (&tenant_id, &repo_id, &branch);
                let scope = PermissionScope::new(workspace, br);
                // Fast path: build the resolver only when a `RELATES` condition
                // is present; otherwise evaluate synchronously.
                let allowed = if auth.uses_graph_rls() {
                    // Write-time RLS evaluates relations at latest committed state.
                    let revision = raisin_hlc::HLC::now();
                    let resolver = tx
                        .storage
                        .graph_resolver(BranchScope::new(tid, rid, br), &revision);
                    rls_filter::can_perform_async(
                        &node,
                        Operation::Delete,
                        &auth,
                        &scope,
                        resolver.as_deref(),
                    )
                    .await
                } else {
                    rls_filter::can_perform(&node, Operation::Delete, &auth, &scope)
                };

                if !allowed {
                    return Err(raisin_error::Error::PermissionDenied(format!(
                        "Cannot delete node at path '{}'",
                        node.path
                    )));
                }
            }
            None => {
                // SECURITY: Deny operation if no auth context set on transaction
                tracing::warn!(
                    node_id = %node_id,
                    workspace = %workspace,
                    path = %node.path,
                    "Transaction has no auth context - denying delete_node operation"
                );
                return Err(raisin_error::Error::PermissionDenied(
                    "Transaction requires auth context for node operations".to_string(),
                ));
            }
        }
    }

    // 3. Get or allocate the single transaction HLC (all nodes in tx share same revision)
    let revision = tx.get_or_allocate_transaction_revision()?;

    // Update read cache to mark deletion for read-your-writes
    {
        let mut cache = tx
            .read_cache
            .lock()
            .map_err(|e| raisin_error::Error::storage(format!("Lock error: {}", e)))?;
        cache
            .nodes
            .insert((workspace.to_string(), node_id.to_string()), None);
        cache
            .paths
            .insert((workspace.to_string(), node.path.clone()), None);
        if let Some(pending) = pending_check {
            cache
                .delta_checks
                .entry((workspace.to_string(), node_id.to_string()))
                .or_insert_with(|| pending.at(&revision));
        }
    }

    // 4. Get unique property info BEFORE locking batch (async operation)
    // This avoids holding MutexGuard across await points. One walk of the
    // NodeType (`extract_unique_property_names`), shared with every writer.
    use raisin_storage::NodeTypeRepository;

    let unique_properties = tx
        .node_repo
        .node_type_repo
        .get(
            raisin_storage::BranchScope::new(&tenant_id, &repo_id, &branch),
            &node.node_type,
            None,
        )
        .await?
        .map(|nt| crate::repositories::nodes::extract_unique_property_names(&nt))
        .unwrap_or_default();

    // 5. Lock batch and write all tombstones (synchronous operations only)
    let mut batch = tx
        .batch
        .lock()
        .map_err(|e| raisin_error::Error::storage(format!("Lock error: {}", e)))?;

    // 5a. Tombstone unique index entries (release unique values for reuse)
    // through the one delete tombstoner, so this path ends a claim exactly
    // when the repository and the replicated delete do (plan Phase 13a).
    if !unique_properties.is_empty() {
        crate::repositories::nodes::tombstone_unique_entries(
            &mut batch,
            &tx.db,
            &tenant_id,
            &repo_id,
            &branch,
            workspace,
            &node,
            &unique_properties,
            &revision,
            None,
        )?;
    }

    // Use shared tombstone function - SINGLE SOURCE OF TRUTH for all deletion tombstones
    let ctx = TombstoneContext::new(&tenant_id, &repo_id, &branch, workspace);
    let cfs = TombstoneColumnFamilies::from_arc_db(&tx.db)?;

    add_node_tombstones(&mut batch, &tx.db, &ctx, &cfs, &node, &revision)?;
    // A deleted person never comes back (`crate::retired_keys`): only this
    // real delete path retires a key, in the same batch.
    crate::retired_keys::stage_retire_on_person_delete(
        &mut batch, &tx.db, &tenant_id, &repo_id, &branch, workspace, &node,
    )?;
    crate::transaction::context::translations::write::tombstone_own_writes(
        tx,
        &mut batch,
        (&tenant_id, &repo_id, &branch, workspace),
        node_id,
        &revision,
    )?;

    // Track changed node for revision snapshot creation during commit (always Deleted for delete_impl)
    // IMPORTANT: Store path and node_type BEFORE deletion so WebSocket subscriptions can match
    {
        let mut changed = tx
            .changed_nodes
            .lock()
            .map_err(|e| raisin_error::Error::storage(format!("Lock error: {}", e)))?;
        changed.insert(
            node_id.to_string(),
            NodeChange {
                workspace: workspace.to_string(),
                revision,
                operation: raisin_models::tree::ChangeOperation::Deleted,
                path: Some(node.path.clone()), // Store path before deletion for event matching
                node_type: Some(node.node_type.clone()), // Store node_type for subscription filtering
                changed_properties: None,
            },
        );

        // Track detailed deletion for replication
        let mut tracker = tx
            .change_tracker
            .lock()
            .map_err(|e| raisin_error::Error::storage(format!("Lock error: {}", e)))?;
        tracker.track_delete(
            node_id.to_string(),
            workspace.to_string(),
            revision,
            Some(node.path.clone()),
            Some(node.node_type.clone()),
            Some(node.clone()),
        );
    }

    Ok(())
}

/// Delete a path index entry with tombstone marker
///
/// # MVCC Semantics
///
/// Writes a tombstone marker (b"T") instead of deleting the key.
/// This preserves time-travel semantics for historical queries.
///
/// # Arguments
///
/// * `tx` - The transaction instance
/// * `workspace` - The workspace containing the path
/// * `path` - The path to delete
///
/// # Returns
///
/// Ok(()) on success
pub async fn delete_path_index(tx: &RocksDBTransaction, workspace: &str, path: &str) -> Result<()> {
    // 1. Get metadata
    let (tenant_id, repo_id, branch) = {
        let meta = tx
            .metadata
            .lock()
            .map_err(|e| raisin_error::Error::storage(format!("Lock error: {}", e)))?;
        (
            meta.tenant_id.clone(),
            meta.repo_id.clone(),
            meta.branch.clone().ok_or_else(|| {
                raisin_error::Error::Validation("Branch not set in transaction".into())
            })?,
        )
    };

    // 2. Get or allocate the single transaction HLC (all operations in tx share same revision)
    let revision = tx.get_or_allocate_transaction_revision()?;

    tracing::debug!(
        "TXN delete_path_index: workspace={}, path={}, revision={}",
        workspace,
        path,
        revision
    );

    // Update read cache to mark path as deleted
    {
        let mut cache = tx
            .read_cache
            .lock()
            .map_err(|e| raisin_error::Error::storage(format!("Lock error: {}", e)))?;
        cache
            .paths
            .insert((workspace.to_string(), path.to_string()), None);
    }

    // 3. CRITICAL FIX: Write TOMBSTONE marker instead of deleting
    // This preserves MVCC time-travel semantics
    let mut batch = tx
        .batch
        .lock()
        .map_err(|e| raisin_error::Error::storage(format!("Lock error: {}", e)))?;

    let cf_path = cf_handle(&tx.db, cf::PATH_INDEX)?;
    let path_key =
        keys::path_index_key_versioned(&tenant_id, &repo_id, &branch, workspace, path, &revision);
    // Write tombstone marker instead of deleting the key
    batch.put_cf(cf_path, path_key, TOMBSTONE);

    Ok(())
}

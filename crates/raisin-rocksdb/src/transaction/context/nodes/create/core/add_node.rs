//! `add_node` - Optimized path for creating new nodes in a transaction
//!
//! Unlike `put_node`, this only handles CREATE (no update path).

use raisin_error::Result;
use raisin_models::nodes::Node;
use raisin_storage::transactional::TransactionalContext;

use crate::transaction::RocksDBTransaction;

use super::super::{
    cache, coercion, indexing, metadata, ordering, references, storage, tracking, validation,
};
use super::rls;

/// Create a new node in the transaction (optimized for new nodes)
///
/// This is an optimized version of `put_node` for new nodes only.
/// It validates as CREATE and skips existence checks.
///
/// # Fast Path
///
/// Unlike `put_node`, this method:
/// - Only validates as CREATE (no existence check)
/// - Appends to end of ordered children (no existence check)
/// - Always tracks as Added operation
///
/// # Read-Your-Writes
///
/// When creating initial_structure children, the parent node may have been
/// created earlier in this same transaction and only exists in the write batch.
/// We check the transaction's read cache first for read-your-writes semantics.
pub async fn add_node(tx: &RocksDBTransaction, workspace: &str, node: &Node) -> Result<()> {
    // 1. Normalize parent field from path before saving
    let mut normalized_node = metadata::normalize_parent(node);

    // 1a. A user home is named by a freshly minted key; only a content import
    // by a system principal keeps the key it carries (see `crate::user_homes`).
    {
        let (tenant_for_keys, repo_for_keys, _) = metadata::extract_metadata(tx)?;
        let system_import = tx.is_system_content_import()?;
        crate::user_homes::name_new_user_home(
            &tx.db,
            &tenant_for_keys,
            &repo_for_keys,
            workspace,
            &mut normalized_node,
            system_import,
            system_import && tx.is_retired_keys_override(),
        )?;
    }

    // 2. Resolve path-based references
    references::resolve_references(tx, &mut normalized_node.properties, workspace).await?;

    // 2a. Coerce LocationField properties ({lat, lng} -> GeoJSON Point)
    coercion::coerce_location_fields(tx, &mut normalized_node).await?;

    // 3. Extract metadata (tenant, repo, branch)
    let (tenant_id, repo_id, branch) = metadata::extract_metadata(tx)?;

    // 3b. Stamp authorship for this CREATE. Mirrors put_node so every create
    // path records who made the node. Actor: auth context → raw actor →
    // "anonymous". Don't overwrite an explicitly-supplied created_by.
    //
    // `principal_id`, like put_node: a flow, agent or trigger runs under
    // `AuthContext::system()`, and taking `actor_id()` here would record the
    // word "system" for every one of them.
    let actor = tx
        .get_auth_context()?
        .and_then(|a| a.principal_id())
        .or(tx.get_actor()?)
        .unwrap_or_else(|| "anonymous".to_string());
    // Authorship is a SERVER stamp: a client-supplied created_by is never
    // kept (it would let anyone claim a node was written by someone else),
    // except under an explicit trusted import.
    let trusted = tx.is_trusted_import();
    if !trusted || normalized_node.updated_by.is_none() {
        normalized_node.updated_by = Some(actor.clone());
    }
    if !trusted || normalized_node.created_by.is_none() {
        normalized_node.created_by = Some(actor);
    }

    // Stamp timestamps for this CREATE at the same layer as authorship (see
    // Node::ensure_write_timestamps for why every write path must do this).
    normalized_node.ensure_write_timestamps();

    // Client-supplied reserved (`$`) properties never reach storage: step 5a
    // strips them and stamps the membership sets. Strip them HERE, before the
    // RLS field check, so that check judges exactly what will be stored.
    normalized_node.strip_reserved_properties();

    // 3a. Check CREATE permission
    rls::check_create_permission(tx, &normalized_node, workspace).await?;

    // 3b'. The id's stored versions, recorded before anything is read: the
    // commit re-checks them under the node's lock (`StagedDeltaCheck`), so a
    // version of this id committed in between is ended, not left live.
    let pending_check = tx.pending_delta_check(
        &crate::indexing::IndexCtx::new(&tenant_id, &repo_id, &branch, workspace),
        &normalized_node.id,
    )?;

    // 3c. Reserve the path against concurrent creators BEFORE the existence
    // check below. The existence check alone is a TOCTOU race: two concurrent
    // transactions can both see "no node at path" and both commit, yielding two
    // physical rows at one path. The reservation is held until this
    // transaction's batch is durably written (or it rolls back / is dropped),
    // and reserve-then-check ordering guarantees the loser either conflicts
    // here or sees the winner's committed row in the check below.
    tx.reserve_create_path(
        &tenant_id,
        &repo_id,
        &branch,
        workspace,
        &normalized_node.path,
    )?;

    // 4. Check for path conflict in transaction cache (read-your-writes)
    let cached_existing =
        super::super::super::read::get_node_by_path(tx, workspace, &normalized_node.path).await?;
    if let Some(existing_node) = cached_existing {
        tracing::warn!(
            "ADD_NODE: Path conflict detected! Path '{}' already exists with id='{}', refusing to create duplicate with id='{}'",
            normalized_node.path,
            existing_node.id,
            normalized_node.id
        );
        return Err(raisin_error::Error::Conflict(format!(
            "Node with path '{}' already exists (id={})",
            normalized_node.path, existing_node.id
        )));
    }

    // 5. Validate as new node
    validation::validate_create(
        tx,
        &tenant_id,
        &repo_id,
        &branch,
        workspace,
        &normalized_node,
        false, // skip parent validation
    )
    .await?;

    // 5a. Schema validation AND membership stamping.
    //
    // Same call as `NodeService::validate_and_stamp` — deliberately, because
    // this is the layer SQL DML and the WebSocket create handler reach without
    // ever passing through NodeService. Validating here but stamping only up
    // there is what left `has_mixin()` / `is_a()` answering false for every
    // node written from `psql` or a child POST.
    //
    // Membership is stamped EITHER WAY. Schema-shape validation is a toggle;
    // type membership is not, because `is_a()` / `has_mixin()`, the
    // `allowed_children` family match below and the type-membership index all
    // read it, and an unstamped node answers `false` about itself rather than
    // erroring. `stamp_effective_types` fails open if the type cannot resolve.
    {
        let validator = tx.create_validator();
        if tx.is_validate_schema_enabled() {
            validator
                .validate_and_stamp(workspace, &mut normalized_node)
                .await?;
        } else {
            validator
                .stamp_effective_types(workspace, &mut normalized_node)
                .await?;
        }
    }

    // 5a-bis. The parent's `allowed_children` constraint.
    //
    // `validate_create` above is called with parent validation OFF and must
    // stay that way: its parent lookup goes to the repository, which cannot see
    // a parent created earlier in THIS transaction, so an `initial_structure`
    // child would fail with "parent not found". This check reads through the
    // transaction's own cache instead, and treats a parent it cannot resolve as
    // no constraint rather than an error — the constraint is a schema rule, not
    // a referential one.
    //
    // It runs AFTER stamping on purpose: `allows_child` matches the whole
    // family through `$supertypes`, which step 5a just materialized.
    if let Some(parent_path) = normalized_node.parent_path() {
        if parent_path != "/" {
            if let Some(parent) =
                super::super::super::read::get_node_by_path(tx, workspace, &parent_path).await?
            {
                use raisin_storage::NodeTypeRepository as _;
                if let Some(parent_type) = tx
                    .node_repo
                    .node_type_repo
                    .get(
                        raisin_storage::BranchScope::new(&tenant_id, &repo_id, &branch),
                        &parent.node_type,
                        None,
                    )
                    .await?
                {
                    if !parent_type.allows_child(&normalized_node) {
                        return Err(raisin_error::Error::Validation(format!(
                            "Node type '{}' not allowed as child of '{}'. Allowed types: {:?}",
                            normalized_node.node_type,
                            parent.node_type,
                            parent_type.allowed_children
                        )));
                    }
                }
            }
        }
    }

    // 5b. Check unique property constraints
    validation::check_unique_constraints(
        tx,
        &tenant_id,
        &repo_id,
        &branch,
        workspace,
        &normalized_node,
    )
    .await?;

    // 6. Get or allocate the single transaction HLC
    let revision = tx.get_or_allocate_transaction_revision()?;
    if let Some(pending) = pending_check {
        tx.record_delta_check(workspace, pending.at(&revision))?;
    }

    tracing::debug!(
        "TXN add_node: node_id={}, path={}, revision={}",
        normalized_node.id,
        normalized_node.path,
        revision
    );

    // 6a. Seal any plaintext sitting in a field declared `encrypted: true`,
    // replacing it with a `secret://` reference.
    //
    // This slot is load-bearing on both sides: the validator above still saw
    // PLAINTEXT (so its constraints mean something), and everything below —
    // the read cache, the node blob, and above all the property / unique /
    // compound index writers — must only ever see the reference. An index
    // entry keyed on a plaintext password turns `properties->>'password'` into
    // an oracle, permanently.
    //
    // The vaulter is the node repository's, shared with the repository write
    // path so the two cannot drift; the memo is the transaction's, so two
    // writes of one node under one HLC mint one secret version. See
    // `crate::vaulting`.
    // `updated_by` was stamped from the same actor a few steps above; reading
    // it back avoids cloning the actor string on every write.
    let vault_actor = normalized_node
        .updated_by
        .clone()
        .unwrap_or_else(|| "anonymous".to_string());
    let minted_secrets = tx
        .node_repo
        .vault_encrypted_fields(
            crate::vaulting::VaultScope {
                tenant_id: &tenant_id,
                repo_id: &repo_id,
                branch: &branch,
                actor: &vault_actor,
            },
            &mut normalized_node,
            Some(&tx.vaulted_secrets),
        )
        .await?;

    // 6b. Replicate the sealed bytes BEFORE the node that references them.
    // Same `(tenant, repo)` lane as the node operation this transaction will
    // capture at commit, and earlier in it — which is what makes a peer's causal
    // buffer hold the node snapshot until the secret has landed. See
    // `replication/operation_capture/secret_ops.rs`.
    tx.node_repo
        .capture_secret_versions(&tenant_id, &repo_id, &branch, &vault_actor, &minted_secrets)
        .await;

    // 11 (runs first). The ORDERED_CHILDREN label IS the node's `order_key`,
    // so it is minted before the record is cached or written — stamping it
    // afterwards stored every transaction-created node with an empty
    // order_key (`Node.order_key == ORDERED_CHILDREN label` invariant).
    // Add ORDERED_CHILDREN index entry (FAST PATH)
    let parent_id = ordering::lookup_parent_id(
        tx,
        &tenant_id,
        &repo_id,
        &branch,
        workspace,
        &normalized_node,
    )
    .await?;

    if let Some(parent_id_val) = parent_id.as_ref() {
        let order_label = ordering::add_ordered_child_fast(
            tx,
            &tenant_id,
            &repo_id,
            &branch,
            workspace,
            &parent_id_val,
            &normalized_node,
            &revision,
        )?;

        normalized_node.order_key = order_label;
    }

    // 6. Update read cache for read-your-writes semantics
    cache::update_read_cache(tx, workspace, &normalized_node, None)?;

    // 7. Write node to batch
    let node_key = storage::write_node_to_batch(
        tx,
        &tenant_id,
        &repo_id,
        &branch,
        workspace,
        &normalized_node,
        parent_id.as_deref(),
        &revision,
    )?;
    tx.record_write(node_key)?;

    // 8. Write path index (no tombstone for add_node)
    storage::write_path_index(
        tx,
        &tenant_id,
        &repo_id,
        &branch,
        workspace,
        &normalized_node.path,
        &normalized_node.id,
        &revision,
        None,
    )?;

    // 9. Index all properties
    indexing::index_node_properties(
        tx,
        &tenant_id,
        &repo_id,
        &branch,
        workspace,
        &normalized_node,
        &revision,
        crate::repositories::nodes::PropertyWrite::CREATE,
    )?;

    // 10. Index references
    indexing::index_node_references(
        tx,
        &tenant_id,
        &repo_id,
        &branch,
        workspace,
        &normalized_node,
        &revision,
    )?;

    // 10a. Index unique properties
    indexing::write_unique_properties(
        tx,
        &tenant_id,
        &repo_id,
        &branch,
        workspace,
        None,
        &normalized_node,
        &revision,
        false,
    )
    .await?;

    // 10b. Index compound indexes (multi-column). Mirrors the repository path so
    // SQL-created nodes are visible to compound-index scans.
    indexing::write_compound_indexes(
        tx,
        &tenant_id,
        &repo_id,
        &branch,
        workspace,
        crate::indexing::Baseline::NoPrior,
        &normalized_node,
        &revision,
    )
    .await?;

    // 12. Track creation
    tracking::track_create(tx, workspace, &normalized_node, revision)?;

    Ok(())
}

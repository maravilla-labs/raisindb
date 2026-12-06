//! `put_node` - Create or update a node in the transaction
//!
//! Handles both creates and updates by checking for existing nodes.

use raisin_error::Result;
use raisin_models::nodes::Node;
use raisin_storage::transactional::TransactionalContext;

use crate::transaction::RocksDBTransaction;

use super::super::{
    cache, coercion, indexing, metadata, ordering, references, storage, tracking, validation,
};
use super::rls;

/// Create or update a node in the transaction
///
/// This method handles both creates and updates:
/// - If the node doesn't exist, validates as CREATE
/// - If the node exists, validates as UPDATE
pub async fn put_node(tx: &RocksDBTransaction, workspace: &str, node: &Node) -> Result<()> {
    // 1. Normalize parent field from path before saving
    let mut normalized_node = metadata::normalize_parent(node);

    // 2. Resolve path-based references (converts paths to UUIDs, populates raisin:path)
    references::resolve_references(tx, &mut normalized_node.properties, workspace).await?;

    // 2a. Coerce LocationField properties ({lat, lng} -> GeoJSON Point)
    coercion::coerce_location_fields(tx, &mut normalized_node).await?;

    // 3. Extract metadata (tenant, repo, branch)
    let (tenant_id, repo_id, branch) = metadata::extract_metadata(tx)?;

    // 4. Check if this is a create or update operation.
    //
    // IMPORTANT: the create-vs-update decision must resolve identity over the
    // branch's WHOLE revision history, not just its HEAD-visible prefix. The
    // uniqueness check this routes into (`validate_for_create` ->
    // `get_impl`) resolves the latest revision UNBOUNDED, so a node whose
    // latest revision sits ABOVE the branch HEAD ("stranded", the residue of
    // the pre-v0.1.60 branch-HEAD regression) is invisible to the bounded
    // probe yet still rejects the CREATE it routes to. That node would be
    // PERMANENTLY unwritable: the only write that would advance HEAD past it
    // is the write that keeps failing.
    //
    // A node above HEAD is the SAME node, so the correct answer is UPDATE.
    // Falling through to update supersedes it with a fresh revision, and the
    // commit advances HEAD past it — that is the self-heal.
    //
    // The node's stored versions are recorded BEFORE `existing_node` (this
    // write's index baseline unless a proven predecessor replaces it) is
    // read: the commit re-checks them under the node's commit lock
    // (`indexing::StagedDeltaCheck`, plan Phase 7b). Only for the node's
    // first write in this transaction.
    let index_ctx = crate::indexing::IndexCtx::new(&tenant_id, &repo_id, &branch, workspace);
    let pending_check = tx.pending_delta_check(&index_ctx, &normalized_node.id)?;
    let existing_node = match super::super::super::read::get_node(tx, workspace, &node.id).await? {
        Some(found) => Some(found),
        None => super::super::super::read::get_node_ignoring_head(tx, workspace, &node.id).await?,
    };

    // 4a. User homes: a create is named by its minted key, an update may not
    // move one (see `crate::user_homes`).
    let system_import = tx.is_system_content_import()?;
    match &existing_node {
        None => crate::user_homes::name_new_user_home(
            &tx.db,
            &tenant_id,
            &repo_id,
            workspace,
            &mut normalized_node,
            system_import,
            system_import && tx.is_retired_keys_override(),
        )?,
        Some(prior) => {
            crate::user_homes::reject_user_home_move(
                workspace,
                prior,
                &normalized_node.path,
                tx.is_content_import(),
            )?;
            crate::user_homes::reject_user_home_takeover(
                workspace,
                prior,
                &normalized_node,
                tx.is_content_import(),
            )?;
        }
    }

    tracing::debug!(
        node_id = %normalized_node.id,
        path = %normalized_node.path,
        workspace = workspace,
        is_new = existing_node.is_none(),
        "TRANSACTION: put_node called"
    );

    // Stamp authorship + modification timestamp at the lowest write level so
    // EVERY write path (NodeService, UpdateBuilder, SQL DML, functions) records
    // them uniformly — previously most paths left created_by/updated_by as None.
    //
    // Resolve the acting identity: prefer the full auth context (which yields
    // impersonation/ward-aware actor ids, and the AGENT MARKER for a write with
    // no human behind it), fall back to the raw actor string, and finally to
    // "anonymous" for embedded/unauthenticated writes so the field is never
    // silently empty.
    //
    // `principal_id` rather than `actor_id` is the whole difference between
    // "an automation touched this" and "system touched this": every flow,
    // agent and trigger runs under `AuthContext::system()`, whose `actor_id()`
    // is the word "system" — so ALL of them collapsed into one anonymous
    // writer on the one field every UI reads, while the audit log beside it
    // recorded exactly which one.
    let actor = tx
        .get_auth_context()?
        .and_then(|a| a.principal_id())
        .or(tx.get_actor()?)
        .unwrap_or_else(|| "anonymous".to_string());

    if let Some(existing) = existing_node.as_ref() {
        // UPDATE: bump updated_at/updated_by, but never let an incoming None wipe
        // the original creation metadata (SQL UPDATE rebuilds the node without
        // these fields, and most callers don't carry them through).
        normalized_node.updated_at = Some(chrono::Utc::now());
        normalized_node.updated_by = Some(actor);
        // The node's own edit counter, derived from the stored value rather
        // than trusted from input — a client that echoes back the node it read
        // must not be able to pin or rewind it. It is NOT the MVCC revision:
        // that lives in the storage key and is what time-travel reads and
        // history take. `version` counts writes to THIS node, which is the
        // number an optimistic-concurrency check wants.
        normalized_node.version = existing.version.saturating_add(1);
        // Authorship is a server stamp: an update never rewrites who
        // created the node (unless this is a trusted import).
        if !tx.is_trusted_import() || normalized_node.created_by.is_none() {
            normalized_node.created_by = existing.created_by.clone();
        }
        if normalized_node.created_at.is_none() {
            normalized_node.created_at = existing.created_at;
        }
    } else {
        // CREATE: stamp both authorship fields, and backstop the timestamps —
        // not every create path carries them from build time (see
        // Node::ensure_write_timestamps).
        normalized_node.updated_by = Some(actor.clone());
        if !tx.is_trusted_import() || normalized_node.created_by.is_none() {
            normalized_node.created_by = Some(actor);
        }
        normalized_node.ensure_write_timestamps();
    }

    // Client-supplied reserved (`$`) properties never reach storage: step 5a
    // strips them and stamps the membership sets. Strip them HERE, before the
    // RLS field check, so that check judges exactly what will be stored.
    normalized_node.strip_reserved_properties();

    // 4a. Check RLS permission
    rls::check_put_permission(tx, &mut normalized_node, existing_node.as_ref(), workspace).await?;

    // The existing node's resolved NodeType, looked up once and reused by
    // both the immutable check (5-immutable, below) and the versionable
    // revision-reuse decision (step 7) — see `crate::immutability` and the
    // `versionable` note at step 7.
    let mut existing_node_type: Option<raisin_models::nodes::types::NodeType> = None;

    // 5. Validate based on operation type
    if existing_node.is_none() {
        tracing::debug!(
            node_id = %normalized_node.id,
            node_type = %normalized_node.node_type,
            "TRANSACTION: Detected NEW NODE - will track create operation"
        );

        // 5-pre. This put creates a NEW id at a path, so it is a CREATE for
        // path-uniqueness purposes. Reserve the path against concurrent
        // creators BEFORE the existence checks below (the committed-storage
        // path check inside validate_create is a TOCTOU race on its own).
        // A put that updates an EXISTING id (same path, or a path move) takes
        // the `else` branch and is deliberately NOT blocked by reservations.
        // The reservation is held until this transaction commits durably (or
        // rolls back / is dropped).
        tx.reserve_create_path(
            &tenant_id,
            &repo_id,
            &branch,
            workspace,
            &normalized_node.path,
        )?;

        // 5-pre-b. Path-conflict check (read-your-writes + committed storage,
        // mirrors add_node): a DIFFERENT id already occupying this path is a
        // hard Conflict, never a duplicate row. Same-id occupancy is
        // impossible here (the by-id lookup above returned None).
        if let Some(occupant) =
            super::super::super::read::get_node_by_path(tx, workspace, &normalized_node.path)
                .await?
        {
            return Err(raisin_error::Error::Conflict(format!(
                "Node with path '{}' already exists (id={})",
                normalized_node.path, occupant.id
            )));
        }

        validation::validate_create(
            tx,
            &tenant_id,
            &repo_id,
            &branch,
            workspace,
            &normalized_node,
            true, // validate parent
        )
        .await?;
    } else {
        let existing = existing_node.as_ref().unwrap();
        validation::validate_update_with_existing(existing, &normalized_node)?;

        // 5-immutable. Reject a `properties` change to a node whose NodeType
        // is `immutable: true`. Checked against the type the node was
        // CREATED as (not any incoming `node_type` change on the same
        // write), and only for `properties` — path/parent/node_type moves
        // are allowed. Fails OPEN if the type can't be resolved, matching
        // the `allowed_children` posture in `add_node.rs`. Not gated on
        // `is_validate_schema_enabled()` — immutability is not schema
        // shape validation.
        use raisin_storage::NodeTypeRepository as _;
        existing_node_type = tx
            .node_repo
            .node_type_repo
            .get(
                raisin_storage::BranchScope::new(&tenant_id, &repo_id, &branch),
                &existing.node_type,
                None,
            )
            .await?;
        if let Some(existing_type) = existing_node_type.as_ref() {
            crate::immutability::reject_if_immutable(
                existing_type,
                &existing.id,
                &existing.properties,
                &normalized_node.properties,
            )?;
        }
    }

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

    // 6. Detect changes
    let (parent_changed, path_changed, old_parent, old_path) =
        validation::detect_changes(existing_node.as_ref(), &normalized_node);

    // 7. Get or allocate the single transaction HLC — unless this is an
    // update to a `versionable: Some(false)` node, in which case it reuses
    // the node's CURRENT revision instead of minting a fresh one: the write
    // lands at the same `{node_id}\0{~revision}` storage key, so RocksDB
    // overwrites in place and `get_history` sees no new entry. See
    // `nodetype_init.rs`'s "Discovery rewrites ... mints a revision per
    // refresh, forever" for why this exists.
    //
    // Branch HEAD is safe either way: the commit path's HEAD advance
    // (transaction/commit/revision.rs) already has a monotonic guard
    // (`new_head <= branch.head` => skip), so committing at a reused,
    // already-visible revision is naturally a no-op there.
    //
    // NOTE: this reuses `existing_node_type`'s lookup, but does NOT share
    // the transaction-wide `get_or_allocate_transaction_revision` memo — a
    // multi-node write inside one logical transaction that mixes a
    // versionable=false node with other nodes will NOT have all writes land
    // at one shared revision the way the rest of this codebase assumes.
    // This is a known, unresolved edge case for transactions spanning
    // multiple nodes; single-node writes (the common case for this flag,
    // e.g. a connection-health refresh) are unaffected.
    let reused_revision = if let (Some(existing), Some(existing_type)) =
        (existing_node.as_ref(), existing_node_type.as_ref())
    {
        if existing_type.versionable == Some(false) {
            tx.node_repo
                .get_history(
                    &tenant_id,
                    &repo_id,
                    &branch,
                    workspace,
                    &existing.id,
                    Some(1),
                )
                .await?
                .into_iter()
                .next()
                .map(|(hlc, _)| hlc)
        } else {
            None
        }
    } else {
        None
    };
    let revision = match reused_revision {
        Some(hlc) => {
            // An in-place write: the commit takes the in-place guard
            // (`in_place_guard.rs`) so the `node_path` backfill cannot land a
            // stale NODE_PATH entry on this revision under it.
            tx.metadata
                .lock()
                .map_err(|e| raisin_error::Error::storage(format!("Lock error: {}", e)))?
                .in_place_record_write = true;
            hlc
        }
        None => tx.get_or_allocate_transaction_revision()?,
    };

    tracing::debug!(
        "TXN put_node: node_id={}, old_path={:?}, new_path={}, path_changed={}, revision={}",
        normalized_node.id,
        old_path,
        normalized_node.path,
        path_changed,
        revision
    );

    // 7a. Seal any plaintext sitting in a field declared `encrypted: true`,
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
    let mut secret_ops = tx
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

    // 7b. The other half of the same diff: an `encrypted` property REMOVED (or
    // set null) must retire its secret, or the old value stays readable through
    // `secret://node/{id}/{field}` forever with nothing on the node to show it
    // exists. This sits with the property / reference / spatial / compound
    // old-vs-new tombstone steps below because it is the same diff over the same
    // two nodes — and it must run AFTER vaulting, so the new node already holds
    // its references and a rewritten field is not mistaken for a cleared one.
    if let Some(ref old_node) = existing_node {
        let mut batch = tx
            .batch
            .lock()
            .map_err(|e| raisin_error::Error::storage(format!("Lock error: {}", e)))?;
        secret_ops.extend(crate::vaulting::tombstone_cleared_secrets(
            &tx.db,
            &mut batch,
            &crate::secret_store::SecretScope::new(
                tenant_id.as_str(),
                repo_id.as_str(),
                branch.as_str(),
            ),
            old_node,
            &normalized_node,
            &revision,
            &vault_actor,
        )?);
    }

    // 7c. Replicate the sealed bytes (and any tombstone) BEFORE the node that
    // references them. Same `(tenant, repo)` lane as the node operation this
    // transaction captures at commit, and earlier in it — which is what makes a
    // peer's causal buffer hold the node snapshot until the secret has landed.
    // See `replication/operation_capture/secret_ops.rs`.
    tx.node_repo
        .capture_secret_versions(&tenant_id, &repo_id, &branch, &vault_actor, &secret_ops)
        .await;

    // 11-pre. The index baseline (plan Phase 7). Unchanged entries may be
    // skipped only against a proven predecessor: never for an in-place write
    // (full put against the version it overwrites, at max(R, newest group
    // entry)), and never when this transaction already wrote or moved the node
    // — its entries at R are then staged in this very batch, and a diff
    // against the committed predecessor would leave them live.
    let in_place = reused_revision.is_some();
    let touched_in_tx = {
        let cache = tx
            .read_cache
            .lock()
            .map_err(|e| raisin_error::Error::storage(format!("Lock error: {}", e)))?;
        let key = (workspace.to_string(), normalized_node.id.clone());
        cache.nodes.contains_key(&key) || cache.moved_nodes.contains_key(&key)
    };
    // The baseline is proven now, at staging; the commit re-checks it under
    // the node's commit lock against the versions recorded before
    // `existing_node` was read (above) — whatever `index.skip_unchanged`
    // says: a full write also derives the entries it ENDS from the version it
    // read. An in-place write is re-checked too (a racing in-place rewrite at
    // the same revision changes the marker's hash), and so is a create (a
    // version of the id committed in between must be ended).
    let resolve_in_place_targets = in_place && tx.node_repo.index_skip_unchanged();
    if let Some(pending) = pending_check {
        let check = if in_place {
            pending.in_place_at(&revision, resolve_in_place_targets)
        } else {
            pending.at(&revision)
        };
        tx.record_delta_check(workspace, check)?;
    }
    let baseline = match existing_node.as_ref() {
        None => crate::indexing::OwnedBaseline::NoPrior,
        Some(existing) if in_place || touched_in_tx => {
            crate::indexing::OwnedBaseline::Full(Some(existing.clone()))
        }
        Some(existing) => tx.node_repo.delta_baseline(
            &index_ctx,
            &normalized_node.id,
            &revision,
            Some(existing),
        )?,
    };

    // 12. ORDERED_CHILDREN, BEFORE the node record is cached or written: the
    // label it mints is the node's `order_key`, and the blob must carry the
    // label the index holds (`Node.order_key == ORDERED_CHILDREN label`).
    // Stamping it after the blob was written left every stored record with
    // the client's (usually empty) order_key.
    let parent_id = ordering::lookup_parent_id(
        tx,
        &tenant_id,
        &repo_id,
        &branch,
        workspace,
        &normalized_node,
    )
    .await?;

    // 12a. If parent changed, tombstone old ordering entry
    if parent_changed {
        if let Some(_old_p) = old_parent.as_ref() {
            let existing = existing_node.as_ref().ok_or_else(|| {
                raisin_error::Error::storage(
                    "Internal error: parent_changed is true but existing_node is None",
                )
            })?;

            if let Some(old_parent_id) = ordering::lookup_old_parent_id(
                tx, &tenant_id, &repo_id, &branch, workspace, existing,
            )
            .await?
            {
                ordering::tombstone_old_ordering(
                    tx,
                    &tenant_id,
                    &repo_id,
                    &branch,
                    workspace,
                    &old_parent_id,
                    &normalized_node.id,
                    &revision,
                )?;
            }
        }
    }

    // 12b. Add or update ordering entry
    let ordering_entry = match parent_id.as_ref() {
        Some(parent_id_val) => Some(ordering::add_ordered_child(
            tx,
            &tenant_id,
            &repo_id,
            &branch,
            workspace,
            &parent_id_val,
            &normalized_node,
            &revision,
            existing_node.as_ref(),
        )?),
        None => None,
    };
    if let Some((order_label, _)) = &ordering_entry {
        normalized_node.order_key = order_label.clone();
    }

    // 7. Update read cache for read-your-writes semantics
    cache::update_read_cache(
        tx,
        workspace,
        &normalized_node,
        old_path.as_deref().filter(|_| path_changed),
    )?;

    // 8. Write node to batch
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

    // 9. Write path index
    storage::write_path_index(
        tx,
        &tenant_id,
        &repo_id,
        &branch,
        workspace,
        &normalized_node.path,
        &normalized_node.id,
        &revision,
        old_path.as_deref().filter(|_| path_changed),
    )?;

    // 9a. Tombstone old spatial indexes on update (before re-indexing)
    if let Some(ref old_node) = existing_node {
        indexing::tombstone_spatial_properties(
            tx,
            &tenant_id,
            &repo_id,
            &branch,
            workspace,
            old_node,
            Some(&normalized_node),
            &revision,
        )?;
    }

    // 10. Index all properties through the one delta writer: stale values of
    // the replaced version tombstoned (value changed / property removed /
    // published tag flipped), new entries put — only the changed ones under a
    // proven predecessor.
    // An in-place write's above-R group lookup (opt-in with the flag, see
    // `property_delta::in_place`), read BEFORE the batch mutex is taken.
    let in_place_targets = if resolve_in_place_targets {
        Some(crate::indexing::InPlaceTargets::resolve(
            &tx.db,
            &index_ctx,
            existing_node.as_ref(),
            &normalized_node,
            &revision,
        )?)
    } else {
        None
    };
    indexing::index_node_properties(
        tx,
        &tenant_id,
        &repo_id,
        &branch,
        workspace,
        &normalized_node,
        &revision,
        crate::repositories::nodes::PropertyWrite {
            baseline: baseline.as_ref(),
            in_place: if in_place {
                crate::indexing::InPlace::Reused(in_place_targets.as_ref())
            } else {
                crate::indexing::InPlace::No
            },
        },
    )?;

    // 10b. Tombstone stale reference-index entries on update (reference
    // removed / retargeted) — otherwise REFERENCES()/backlinks keep matching
    // this node against the OLD target forever.
    if let Some(ref old_node) = existing_node {
        indexing::tombstone_stale_reference_indexes(
            tx,
            &tenant_id,
            &repo_id,
            &branch,
            workspace,
            old_node,
            &normalized_node,
            &revision,
        )?;
    }

    // 11. Index references (every reference: only PROPERTY_INDEX skips)
    indexing::index_node_references(
        tx,
        &tenant_id,
        &repo_id,
        &branch,
        workspace,
        &normalized_node,
        &revision,
    )?;

    // 11a. Handle unique index updates (every claim re-put; changed ones
    // tombstoned).
    indexing::write_unique_properties(
        tx,
        &tenant_id,
        &repo_id,
        &branch,
        workspace,
        existing_node.as_ref(),
        &normalized_node,
        &revision,
        in_place,
    )
    .await?;

    // 11b. Compound index: the old tuple tombstoned (a status held ->
    // confirmed flip must not leave `held` matching), the new one written, both
    // derived against the property index's baseline.
    indexing::write_compound_indexes(
        tx,
        &tenant_id,
        &repo_id,
        &branch,
        workspace,
        baseline.as_ref(),
        &normalized_node,
        &revision,
    )
    .await?;

    // 13. Track changes
    if let Some((order_label, is_new_node)) = ordering_entry {
        if is_new_node {
            tracking::track_create(tx, workspace, &normalized_node, revision)?;
        } else if let Some(ref old_node) = existing_node {
            tracking::track_update(tx, workspace, old_node, &normalized_node, revision)?;

            if parent_changed {
                tracking::track_move(
                    tx,
                    workspace,
                    &normalized_node.id,
                    old_parent,
                    normalized_node.parent.clone(),
                    Some(order_label),
                    revision,
                )?;
            }
        }
    } else {
        tracking::track_orphaned(
            tx,
            workspace,
            existing_node.as_ref(),
            &normalized_node,
            revision,
        )?;
    }

    Ok(())
}

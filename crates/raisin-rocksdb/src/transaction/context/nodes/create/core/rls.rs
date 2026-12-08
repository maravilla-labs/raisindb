//! Row-Level Security (RLS) permission checks for node operations
//!
//! Shared RLS validation logic used by both `put_node` and `add_node`.

use raisin_error::Result;
use raisin_models::nodes::Node;

use crate::transaction::RocksDBTransaction;

/// Refuse a write by anyone but the operator that adds, changes or
/// removes `trusted_token_issuers` of a `raisin:RepoAuthConfig`.
///
/// The issuer list decides whose signed tokens sign people in, so it is the
/// operator's: [`AuthContext::operator`], which only the superadmin bearer and
/// an admin login hold. Engine internals and functions with
/// `execution_context: system` are `is_system` but not the operator. Every other field of the config keeps its ordinary permissions:
/// a write that leaves the list as stored passes. `old` is the stored node (if
/// any), `new` the node as written (`None` for a delete).
pub(crate) fn guard_trusted_issuers(
    auth: &raisin_models::auth::AuthContext,
    node_type: &str,
    path: &str,
    old: Option<&Node>,
    new: Option<&Node>,
) -> Result<()> {
    if auth.operator || node_type != raisin_models::auth::REPO_AUTH_CONFIG_NODE_TYPE {
        return Ok(());
    }
    if raisin_models::auth::trusted_issuers_changed(
        old.map(|n| &n.properties),
        new.map(|n| &n.properties),
    ) {
        return Err(raisin_error::Error::PermissionDenied(format!(
            "trusted_token_issuers of '{path}' can only be changed by the operator"
        )));
    }
    Ok(())
}

/// Check CREATE permission via RLS
///
/// Returns Ok(()) if the operation is allowed, or an error if denied.
/// Uses deny-by-default when no auth context is set.
pub async fn check_create_permission(
    tx: &RocksDBTransaction,
    node: &Node,
    workspace: &str,
) -> Result<()> {
    // Clone auth + scope out of the metadata guard so it is released before the
    // async graph-resolver evaluation.
    let (auth_opt, tenant_id, repo_id, branch) = {
        let meta = tx
            .metadata
            .lock()
            .map_err(|e| raisin_error::Error::storage(format!("Lock error: {}", e)))?;
        (
            meta.auth_context.clone(),
            meta.tenant_id.clone(),
            meta.repo_id.clone(),
            meta.branch.clone(),
        )
    };

    match auth_opt {
        Some(auth) => {
            guard_trusted_issuers(&auth, &node.node_type, &node.path, None, Some(node))?;
            use raisin_core::services::rls_filter;
            use raisin_models::permissions::PermissionScope;
            use raisin_storage::{scope::BranchScope, Storage};

            let (tid, rid): (&str, &str) = (&tenant_id, &repo_id);
            let br = branch.as_ref().map(|s| s.as_str()).unwrap_or("main");
            let scope = PermissionScope::new(workspace, br);
            // Fast path: build the graph resolver only when a `RELATES`
            // condition is present; otherwise evaluate synchronously.
            let allowed = if auth.uses_graph_rls() {
                // Write-time RLS evaluates relations at latest committed state.
                let revision = raisin_hlc::HLC::now();
                let resolver = tx
                    .storage
                    .graph_resolver(BranchScope::new(tid, rid, br), &revision);
                rls_filter::can_create_at_path_async(
                    &node.path,
                    &node.node_type,
                    &auth,
                    &scope,
                    resolver.as_deref(),
                )
                .await
            } else {
                rls_filter::can_create_at_path(&node.path, &node.node_type, &auth, &scope)
            };

            if !allowed {
                return Err(raisin_error::Error::PermissionDenied(format!(
                    "Cannot create {} at path '{}'",
                    node.node_type, node.path
                )));
            }
            let supertypes = membership(tx, workspace, &node.node_type, &auth).await;
            let keys = rls_filter::set_property_keys(&node.properties);
            let refused = if auth.uses_graph_rls() {
                let revision = raisin_hlc::HLC::now();
                let resolver = tx
                    .storage
                    .graph_resolver(BranchScope::new(tid, rid, br), &revision);
                rls_filter::forbidden_create_fields_for_async(
                    &node.path,
                    &node.node_type,
                    &supertypes,
                    &keys,
                    &auth,
                    &scope,
                    resolver.as_deref(),
                )
                .await
            } else {
                rls_filter::forbidden_create_fields_for(
                    &node.path,
                    &node.node_type,
                    &supertypes,
                    &keys,
                    &auth,
                    &scope,
                )
            };
            refuse_fields("create", &node.path, &refused)?;
            refuse_code_write(
                tx,
                (tid, rid, br),
                workspace,
                &scope,
                node,
                None,
                &keys,
                &auth,
            )
            .await?;
            Ok(())
        }
        None => {
            tracing::warn!(
                path = %node.path,
                "Transaction has no auth context - denying node create operation"
            );
            Err(raisin_error::Error::PermissionDenied(
                "Transaction requires auth context for node operations".to_string(),
            ))
        }
    }
}

/// Check CREATE or UPDATE permission via RLS
///
/// For new nodes: checks create permission at the path.
/// For existing nodes: checks update permission on the existing node, and puts
/// the stored value back for every key the write holds in another
/// representation of the same value that the caller may not change.
/// Returns Ok(()) if the operation is allowed, or an error if denied.
pub async fn check_put_permission(
    tx: &RocksDBTransaction,
    node: &mut Node,
    existing_node: Option<&Node>,
    workspace: &str,
) -> Result<()> {
    // Clone auth + scope out of the metadata guard so it is released before the
    // async graph-resolver evaluation.
    let (auth_opt, tenant_id, repo_id, branch) = {
        let meta = tx
            .metadata
            .lock()
            .map_err(|e| raisin_error::Error::storage(format!("Lock error: {}", e)))?;
        (
            meta.auth_context.clone(),
            meta.tenant_id.clone(),
            meta.repo_id.clone(),
            meta.branch.clone(),
        )
    };

    match auth_opt {
        Some(auth) => {
            // A caller who does not name the list leaves it as stored (a
            // write replaces the properties it is given, and the console, the
            // CLI and setup hooks know nothing of issuers); naming it with
            // another value is refused.
            if !auth.operator && node.node_type == raisin_models::auth::REPO_AUTH_CONFIG_NODE_TYPE {
                if let Some(stored) =
                    existing_node.and_then(|e| e.properties.get("trusted_token_issuers"))
                {
                    node.properties
                        .entry("trusted_token_issuers".to_string())
                        .or_insert_with(|| stored.clone());
                }
            }
            guard_trusted_issuers(
                &auth,
                &node.node_type,
                &node.path,
                existing_node,
                Some(node),
            )?;
            use raisin_core::services::rls_filter;
            use raisin_models::permissions::{Operation, PermissionScope};
            use raisin_storage::{scope::BranchScope, Storage};

            let (tid, rid): (&str, &str) = (&tenant_id, &repo_id);
            let br = branch.as_ref().map(|s| s.as_str()).unwrap_or("main");
            let scope = PermissionScope::new(workspace, br);
            // Fast path: build the graph resolver only when a `RELATES`
            // condition is present; otherwise evaluate synchronously.
            let use_graph = auth.uses_graph_rls();
            // Write-time RLS evaluates relations at latest committed state.
            let revision = raisin_hlc::HLC::now();
            let resolver = if use_graph {
                tx.storage
                    .graph_resolver(BranchScope::new(tid, rid, br), &revision)
            } else {
                None
            };

            if existing_node.is_none() {
                // CREATE operation
                let allowed = if use_graph {
                    rls_filter::can_create_at_path_async(
                        &node.path,
                        &node.node_type,
                        &auth,
                        &scope,
                        resolver.as_deref(),
                    )
                    .await
                } else {
                    rls_filter::can_create_at_path(&node.path, &node.node_type, &auth, &scope)
                };
                if !allowed {
                    return Err(raisin_error::Error::PermissionDenied(format!(
                        "Cannot create {} at path '{}'",
                        node.node_type, node.path
                    )));
                }
                let supertypes = membership(tx, workspace, &node.node_type, &auth).await;
                let keys = rls_filter::set_property_keys(&node.properties);
                let refused = if use_graph {
                    rls_filter::forbidden_create_fields_for_async(
                        &node.path,
                        &node.node_type,
                        &supertypes,
                        &keys,
                        &auth,
                        &scope,
                        resolver.as_deref(),
                    )
                    .await
                } else {
                    rls_filter::forbidden_create_fields_for(
                        &node.path,
                        &node.node_type,
                        &supertypes,
                        &keys,
                        &auth,
                        &scope,
                    )
                };
                refuse_fields("create", &node.path, &refused)?;
                refuse_code_write(
                    tx,
                    (tid, rid, br),
                    workspace,
                    &scope,
                    node,
                    None,
                    &keys,
                    &auth,
                )
                .await?;
            } else if let Some(existing) = existing_node {
                // UPDATE operation
                let allowed = if use_graph {
                    rls_filter::can_perform_async(
                        existing,
                        Operation::Update,
                        &auth,
                        &scope,
                        resolver.as_deref(),
                    )
                    .await
                } else {
                    rls_filter::can_perform(existing, Operation::Update, &auth, &scope)
                };
                if !allowed {
                    return Err(raisin_error::Error::PermissionDenied(format!(
                        "Cannot update node at path '{}'",
                        existing.path
                    )));
                }
                // A node may not be turned into a user, group or role (or back)
                // by anyone but the system or a system administrator: the type
                // change sets or drops every principal key at once.
                // Judged as what the node IS NOW: its stored membership set and
                // the one its type resolves to today (a type redefined to extend a
                // principal type, or a node stored before membership was stamped).
                let judged = with_current_membership(tx, workspace, existing, &auth).await;
                let new_supertypes = membership(tx, workspace, &node.node_type, &auth).await;
                if rls_filter::principal_type_change_refused(
                    &auth,
                    &scope,
                    &existing.path,
                    (&existing.node_type, &judged.effective_supertypes()),
                    (&node.node_type, &new_supertypes),
                ) {
                    return Err(raisin_error::Error::PermissionDenied(format!(
                        "Cannot change the type of '{}' from {} to {}",
                        existing.path, existing.node_type, node.node_type
                    )));
                }
                // Nor may a user, group or role be moved or renamed (a put with
                // another path is how a transaction moves a node).
                if existing.path != node.path {
                    // Nor moved into or out of the code of a function that runs
                    // as the system.
                    use crate::transaction::context::nodes::function_code as fc;
                    for p in [&existing.path, &node.path] {
                        let f = fc::privileged_function_above(
                            tx,
                            (tid, rid, br),
                            workspace,
                            p,
                            Some(&auth),
                        )
                        .await?;
                        fc::refuse_code_move(
                            Some(&auth),
                            workspace,
                            br,
                            f,
                            &format!("move '{}'", existing.path),
                        )?;
                    }
                    if let Some(p) =
                        rls_filter::principal_move_refused(&auth, &scope, std::iter::once(&judged))
                    {
                        return Err(raisin_error::Error::PermissionDenied(format!(
                            "Cannot move or rename '{p}': a user, group or role moves only for an administrator"
                        )));
                    }
                }
                // The grants' `fields` / `except_fields` govern what an update may CHANGE,
                // not only what a read shows (rls_filter::fields).
                let keys =
                    rls_filter::changed_property_keys(&existing.properties, &node.properties);
                let refused = if use_graph {
                    rls_filter::forbidden_update_fields_async(
                        &judged,
                        &keys,
                        &auth,
                        &scope,
                        resolver.as_deref(),
                    )
                    .await
                } else {
                    rls_filter::forbidden_update_fields(&judged, &keys, &auth, &scope)
                };
                refuse_fields("update", &existing.path, &refused)?;
                refuse_code_write(
                    tx,
                    (tid, rid, br),
                    workspace,
                    &scope,
                    node,
                    Some(&judged),
                    &keys,
                    &auth,
                )
                .await?;
                // A key judged unchanged only because it is the stored value in another
                // representation (rls_filter::same_value) keeps the STORED value when the
                // caller may not change it: equivalence never persists a new representation
                // through a field no grant covers.
                let echoed =
                    rls_filter::representation_only_keys(&existing.properties, &node.properties);
                if !echoed.is_empty() {
                    let locked = if use_graph {
                        rls_filter::forbidden_update_fields_async(
                            &judged,
                            &echoed,
                            &auth,
                            &scope,
                            resolver.as_deref(),
                        )
                        .await
                    } else {
                        rls_filter::forbidden_update_fields(&judged, &echoed, &auth, &scope)
                    };
                    rls_filter::keep_stored_values(
                        &existing.properties,
                        &mut node.properties,
                        &locked,
                    );
                }
            }
            Ok(())
        }
        None => {
            tracing::warn!(
                path = %node.path,
                "Transaction has no auth context - denying put_node operation"
            );
            Err(raisin_error::Error::PermissionDenied(
                "Transaction requires auth context for node operations".to_string(),
            ))
        }
    }
}

/// A write that changes properties no grant covers is refused as a whole, naming them.
fn refuse_fields(op: &str, path: &str, refused: &[String]) -> Result<()> {
    if refused.is_empty() {
        return Ok(());
    }
    Err(raisin_error::Error::PermissionDenied(format!(
        "Cannot {} field(s) {} of node at path '{}': no grant covers them",
        op,
        refused.join(", "),
        path
    )))
}

/// The membership set (`extends` ancestors and mixins) of `node_type`, the
/// way the write will stamp it: a subtype of a principal type is guarded like
/// one. Empty for the system (nothing is guarded for it) and for a type that
/// does not resolve.
async fn membership(
    tx: &RocksDBTransaction,
    workspace: &str,
    node_type: &str,
    auth: &raisin_models::auth::AuthContext,
) -> Vec<String> {
    if auth.is_system {
        return Vec::new();
    }
    let mut probe = Node {
        node_type: node_type.to_string(),
        ..Default::default()
    };
    match tx
        .create_validator()
        .stamp_effective_types(workspace, &mut probe)
        .await
    {
        Ok(()) => probe.effective_supertypes(),
        Err(_) => Vec::new(),
    }
}

/// `existing` with the union of its stored membership set and the one its
/// type resolves to now, for judging a write (never stored). The system is
/// judged by nothing, so it gets the node as stored.
async fn with_current_membership(
    tx: &RocksDBTransaction,
    workspace: &str,
    existing: &Node,
    auth: &raisin_models::auth::AuthContext,
) -> Node {
    let mut judged = existing.clone();
    if auth.is_system {
        return judged;
    }
    let mut all = existing.effective_supertypes();
    for t in membership(tx, workspace, &existing.node_type, auth).await {
        if !all.contains(&t) {
            all.push(t);
        }
    }
    judged.properties.insert(
        raisin_models::nodes::RESERVED_SUPERTYPES_KEY.to_string(),
        raisin_models::nodes::properties::PropertyValue::Array(
            all.into_iter()
                .map(raisin_models::nodes::properties::PropertyValue::String)
                .collect(),
        ),
    );
    judged
}

/// A write under a function that runs as the system is a write of its code:
/// every key needs a grant naming it (`rls_filter::forbidden_privileged_code_fields`).
#[allow(clippy::too_many_arguments)]
async fn refuse_code_write(
    tx: &RocksDBTransaction,
    ids: (&str, &str, &str),
    workspace: &str,
    scope: &raisin_models::permissions::PermissionScope,
    node: &Node,
    existing: Option<&Node>,
    keys: &[String],
    auth: &raisin_models::auth::AuthContext,
) -> Result<()> {
    use crate::transaction::context::nodes::function_code as fc;
    let path = existing.map(|e| e.path.as_str()).unwrap_or(&node.path);
    let Some(function) =
        fc::privileged_function_above(tx, ids, workspace, path, Some(auth)).await?
    else {
        return Ok(());
    };
    let refused = raisin_core::services::rls_filter::forbidden_privileged_code_fields(
        path,
        &node.node_type,
        existing,
        keys,
        auth,
        scope,
    );
    if refused.is_empty() {
        return Ok(());
    }
    Err(raisin_error::Error::PermissionDenied(format!(
        "Cannot write {} of '{}': it is code of '{}', which runs as the system",
        refused.join(", "),
        path,
        function
    )))
}

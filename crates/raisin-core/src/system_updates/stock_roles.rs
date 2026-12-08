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

//! Resync of the built-in ("stock") role NODES of `raisin:access_control`.
//!
//! The workspace's `initial_structure` creates the stock roles
//! (`authenticated_user`, `anonymous`, …) once, when the workspace is created,
//! and skips any node that already exists; the definition resync updates the
//! stored workspace definition, not those nodes. This pass reconciles each
//! stock role node with the engine's definition WITHOUT undoing an
//! administrator's (or a package's) decision. Per role, keyed on its path, the
//! record ([`ResourceType::StockRole`]) holds the definition the role was last
//! reconciled with and whether an administrator still has to decide:
//!
//! * **No record yet** (first run on an existing repository): a role equal to
//!   the current definition, or to a definition the engine SHIPPED before
//!   ([`SHIPPED`]), is the engine's own and is replaced. Any other role was
//!   changed by someone: nothing is written, the definition is recorded as
//!   the base, and the role is a PENDING system update (with the diff) that
//!   an administrator applies or leaves.
//! * **Recorded, definition unchanged**: nothing to do.
//! * **Recorded, definition changed, role exactly as last written** (and not
//!   pending): replaced, so a grant the definition drops is dropped too.
//! * **Recorded, definition changed, role edited**: a three-way merge against
//!   the recorded definition. Only what the definition ADDED since then is
//!   added; what it REMOVED is removed only where the role still has it as
//!   shipped; a grant the role lacks although the old definition had it was
//!   removed on purpose and stays removed; whatever the role added stays.
//!   `permissions` and `inherits` are compared item by item, other properties
//!   as values.
//!
//! A stock role that was deleted is not recreated.

use raisin_error::Result;
use raisin_models::auth::AuthContext;
use raisin_models::nodes::properties::PropertyValue;
use raisin_models::nodes::types::initial_structure::InitialChild;
use raisin_models::workspace::Workspace;
use raisin_storage::system_updates::{
    AppliedDefinition, BreakingChange, BreakingChangeType, ResourceType, SystemUpdateRepository,
};
use raisin_storage::transactional::TransactionalStorage;
use raisin_storage::{
    scope::RepoScope, NodeRepository, Storage, StorageScope, WorkspaceRepository,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

pub(crate) const ACL_WORKSPACE: &str = "raisin:access_control";
const ROLE_TYPE: &str = "raisin:Role";

pub(crate) type Props = HashMap<String, PropertyValue>;

/// Content hashes ([`hash_props`]) of every stock role definition the engine
/// has shipped, as `(role path, hash)`, from the history of
/// `global_workspaces/access_control.yaml`. A stored role matching one of
/// them is the engine's own, not someone's edit. When the YAML changes, add
/// the new hashes here (`every_current_definition_is_listed_as_shipped`
/// fails until you do).
pub(crate) const SHIPPED: &[(&str, &str)] = &[
    (
        "/roles/anonymous",
        "9c0f18b3191924690514043dfa1f25156798f23d213697d06080a416eb852597",
    ),
    (
        "/roles/authenticated_user",
        "0a24d33c911ba46797354f1aa336f990da24e382256b7b4bf0d64e891685a7ac",
    ),
    (
        "/roles/authenticated_user",
        "56e5cb9ccadd36959ed095a43d94227a02eb3f156c1ed5f4767f586a61d73026",
    ),
    (
        "/roles/authenticated_user",
        "7e1404234988ca639e02a8520536df5b2ef4893fbc5f3de6bacde6ba022231f2",
    ),
    (
        "/roles/authenticated_user",
        "3169469f716f20fa98557f19da8f21759204e345e88cd82265017bc04e1cab76",
    ),
    (
        "/roles/system_admin",
        "90f4580fbd4f1ef73abe13513785208749ae42fe3295a7658298dad32ece8153",
    ),
    (
        "/roles/system_admin",
        "a73478077f0f4c6e84e53ef719aaaf331c19d93769cea82d5da59b984bc1c35f",
    ),
];

/// Every `raisin:Role` in an initial structure, with the path it is created at.
pub(crate) fn stock_roles(children: &[InitialChild]) -> Vec<(String, Props)> {
    let mut out = Vec::new();
    let mut stack: Vec<(String, &InitialChild)> =
        children.iter().rev().map(|c| (String::new(), c)).collect();
    while let Some((parent, child)) = stack.pop() {
        let Ok(name) = crate::sanitize_name(&child.name) else {
            continue;
        };
        let path = format!("{parent}/{name}");
        if child.node_type == ROLE_TYPE {
            out.push((
                path.clone(),
                crate::workspace_structure_init::convert_properties(child.properties.as_ref()),
            ));
        }
        if let Some(nested) = &child.children {
            for c in nested.iter().rev() {
                stack.push((path.clone(), c));
            }
        }
    }
    out
}

/// The stock roles of the definition stack's `raisin:access_control`.
pub(crate) fn defined_roles(workspaces: &[(Workspace, String)]) -> Vec<(String, Props)> {
    workspaces
        .iter()
        .find(|(w, _)| w.name == ACL_WORKSPACE)
        .and_then(|(w, _)| w.initial_structure.as_ref())
        .and_then(|s| s.children.as_deref())
        .map(stock_roles)
        .unwrap_or_default()
}

fn canonical(v: serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Object(m) => {
            let sorted: std::collections::BTreeMap<String, serde_json::Value> =
                m.into_iter().map(|(k, v)| (k, canonical(v))).collect();
            serde_json::Value::Object(sorted.into_iter().collect())
        }
        serde_json::Value::Array(a) => {
            serde_json::Value::Array(a.into_iter().map(canonical).collect())
        }
        other => other,
    }
}

/// Keys the engine derives itself (`$supertypes`, `$mixins`, …) are not part
/// of a role's content.
fn is_content_key(key: &str) -> bool {
    !key.starts_with('$')
}

fn to_json(props: &Props) -> serde_json::Value {
    let sorted: std::collections::BTreeMap<&String, serde_json::Value> = props
        .iter()
        .filter(|(k, _)| is_content_key(k))
        .map(|(k, v)| (k, canonical(serde_json::to_value(v).unwrap_or_default())))
        .collect();
    serde_json::to_value(sorted).unwrap_or_default()
}

fn from_json(v: &serde_json::Value) -> Option<Props> {
    serde_json::from_value(v.clone()).ok()
}

/// Content hash of a property map, independent of map order.
pub(crate) fn hash_props(props: &Props) -> String {
    let text = serde_json::to_string(&to_json(props)).unwrap_or_default();
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn is_shipped(path: &str, hash: &str) -> bool {
    SHIPPED.iter().any(|(p, h)| *p == path && *h == hash)
}

/// The two recorded facts about a stock role.
#[derive(Debug, Clone, Default)]
pub(crate) struct Recorded {
    pub definition: Option<Props>,
    pub pending: bool,
}

pub(crate) fn recorded(entry: &AppliedDefinition) -> Recorded {
    let detail = entry.detail.as_ref();
    Recorded {
        definition: detail.and_then(|d| d.get("definition")).and_then(from_json),
        pending: detail
            .and_then(|d| d.get("pending"))
            .and_then(|p| p.as_bool())
            .unwrap_or(false),
    }
}

fn record(definition: &Props, pending: bool) -> AppliedDefinition {
    AppliedDefinition {
        content_hash: hash_props(definition),
        applied_version: None,
        applied_at: chrono::Utc::now(),
        applied_by: "system".to_string(),
        detail: Some(serde_json::json!({
            "definition": to_json(definition),
            "pending": pending,
        })),
    }
}

fn items(v: Option<&PropertyValue>) -> Vec<PropertyValue> {
    match v {
        Some(PropertyValue::Array(a)) => a.clone(),
        _ => vec![],
    }
}

const LIST_KEYS: [&str; 2] = ["permissions", "inherits"];

/// Three-way merge of a stored role with a changed definition: see the
/// module docs.
pub(crate) fn merge_role(base: &Props, next: &Props, stored: &Props) -> Props {
    let mut out = stored.clone();
    let keys: BTreeSet<&String> = base
        .keys()
        .chain(next.keys())
        .filter(|k| is_content_key(k))
        .collect();
    for key in keys {
        if LIST_KEYS.contains(&key.as_str()) {
            let (b, n, s) = (
                items(base.get(key)),
                items(next.get(key)),
                items(stored.get(key)),
            );
            let mut merged: Vec<PropertyValue> = s
                .iter()
                .filter(|x| !(b.contains(x) && !n.contains(x)))
                .cloned()
                .collect();
            for x in &n {
                if !b.contains(x) && !merged.contains(x) {
                    merged.push(x.clone());
                }
            }
            if merged.is_empty() && !stored.contains_key(key) && !next.contains_key(key) {
                out.remove(key);
            } else {
                out.insert(key.clone(), PropertyValue::Array(merged));
            }
            continue;
        }
        // A scalar the role still has as shipped follows the definition;
        // one somebody set is theirs.
        if stored.get(key) == base.get(key) {
            match next.get(key) {
                Some(v) => {
                    out.insert(key.clone(), v.clone());
                }
                None => {
                    out.remove(key);
                }
            }
        }
    }
    out
}

/// What applying `definition` over `stored` would change, for the
/// system-updates view.
pub(crate) fn role_diff(stored: &Props, definition: &Props) -> Vec<BreakingChange> {
    let mut changes = Vec::new();
    let keys: BTreeSet<&String> = stored
        .keys()
        .chain(definition.keys())
        .filter(|k| is_content_key(k))
        .collect();
    for key in keys {
        if LIST_KEYS.contains(&key.as_str()) {
            let (s, d) = (items(stored.get(key)), items(definition.get(key)));
            for x in d.iter().filter(|x| !s.contains(x)) {
                changes.push(BreakingChange {
                    change_type: BreakingChangeType::PermissionAdded,
                    description: format!(
                        "adds to {key}: {}",
                        serde_json::to_string(&canonical(
                            serde_json::to_value(x).unwrap_or_default()
                        ))
                        .unwrap_or_default()
                    ),
                    path: key.clone(),
                });
            }
            for x in s.iter().filter(|x| !d.contains(x)) {
                changes.push(BreakingChange {
                    change_type: BreakingChangeType::PermissionRemoved,
                    description: format!(
                        "removes from {key}: {}",
                        serde_json::to_string(&canonical(
                            serde_json::to_value(x).unwrap_or_default()
                        ))
                        .unwrap_or_default()
                    ),
                    path: key.clone(),
                });
            }
        } else if stored.get(key) != definition.get(key) {
            changes.push(BreakingChange {
                change_type: BreakingChangeType::RolePropertyChanged,
                description: format!("changes {key}"),
                path: key.clone(),
            });
        }
    }
    changes
}

/// Where a stock role stands, decided from its stored properties, its record
/// and the current definition. Pure; the resync and the pending check share it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Decision {
    /// Nothing to write; record `pending` with the definition when `record`.
    Keep { record: Option<bool> },
    /// Write these properties and record the definition (not pending).
    Write { props: Props, pending: bool },
}

pub(crate) fn decide(
    path: &str,
    stored: &Props,
    entry: Option<&AppliedDefinition>,
    definition: &Props,
) -> Decision {
    let def_hash = hash_props(definition);
    let stored_hash = hash_props(stored);
    let rec = entry.map(recorded);
    match (entry, rec.as_ref().and_then(|r| r.definition.clone())) {
        (Some(e), Some(_)) if e.content_hash == def_hash => Decision::Keep { record: None },
        (Some(e), Some(base)) => {
            let pending = rec.as_ref().is_some_and(|r| r.pending);
            if !pending && stored_hash == e.content_hash {
                return Decision::Write {
                    props: definition.clone(),
                    pending: false,
                };
            }
            let merged = merge_role(&base, definition, stored);
            if hash_props(&merged) == stored_hash {
                Decision::Keep {
                    record: Some(pending),
                }
            } else {
                Decision::Write {
                    props: merged,
                    pending,
                }
            }
        }
        // No usable record: the engine's own role, or somebody's.
        _ => {
            if stored_hash == def_hash {
                Decision::Keep {
                    record: Some(false),
                }
            } else if is_shipped(path, &stored_hash) {
                Decision::Write {
                    props: definition.clone(),
                    pending: false,
                }
            } else {
                Decision::Keep { record: Some(true) }
            }
        }
    }
}

/// The branch the stock roles live on: the stored workspace's own.
async fn acl_branch<S: Storage>(
    storage: &Arc<S>,
    tenant_id: &str,
    repo_id: &str,
) -> Result<Option<String>> {
    Ok(storage
        .workspaces()
        .get(RepoScope::new(tenant_id, repo_id), ACL_WORKSPACE)
        .await?
        .map(|w| w.config.default_branch))
}

/// The stored properties of the stock role at `path`, if it exists as a role.
pub(crate) async fn stored_role<S: Storage>(
    storage: &Arc<S>,
    tenant_id: &str,
    repo_id: &str,
    path: &str,
) -> Result<Option<Props>> {
    let Some(branch) = acl_branch(storage, tenant_id, repo_id).await? else {
        return Ok(None);
    };
    Ok(storage
        .nodes()
        .get_by_path(
            StorageScope::new(tenant_id, repo_id, &branch, ACL_WORKSPACE),
            path,
            None,
        )
        .await?
        .filter(|n| n.node_type == ROLE_TYPE)
        .map(|n| n.properties))
}

async fn write_roles<S: TransactionalStorage>(
    storage: &Arc<S>,
    tenant_id: &str,
    repo_id: &str,
    writes: &[(String, Props)],
) -> Result<()> {
    if writes.is_empty() {
        return Ok(());
    }
    let Some(branch) = acl_branch(storage, tenant_id, repo_id).await? else {
        return Ok(());
    };
    let ctx = storage.begin_context().await?;
    ctx.set_tenant_repo(tenant_id, repo_id)?;
    ctx.set_branch(&branch)?;
    ctx.set_actor("system")?;
    ctx.set_auth_context(AuthContext::system())?;
    ctx.set_message("Reconcile built-in roles with the engine's definition")?;
    for (path, props) in writes {
        if let Some(mut node) = ctx.get_node_by_path(ACL_WORKSPACE, path).await? {
            node.properties = props.clone();
            ctx.put_node(ACL_WORKSPACE, &node).await?;
        }
    }
    ctx.commit().await
}

/// Reconcile the stock role nodes of one repository with `workspaces`'
/// definition of `raisin:access_control`. Returns how many were written.
pub async fn resync_stock_roles<S: TransactionalStorage, R: SystemUpdateRepository>(
    storage: Arc<S>,
    system_update_repo: &R,
    tenant_id: &str,
    repo_id: &str,
    workspaces: &[(Workspace, String)],
) -> Result<usize> {
    let mut writes = Vec::new();
    let mut records = Vec::new();
    for (path, definition) in defined_roles(workspaces) {
        let Some(stored) = stored_role(&storage, tenant_id, repo_id, &path).await? else {
            continue;
        };
        let entry = system_update_repo
            .get_applied(tenant_id, repo_id, ResourceType::StockRole, &path)
            .await?;
        match decide(&path, &stored, entry.as_ref(), &definition) {
            Decision::Keep { record: None } => {}
            Decision::Keep {
                record: Some(pending),
            } => {
                if pending && !entry.as_ref().is_some_and(|e| recorded(e).pending) {
                    tracing::warn!(
                        tenant_id = %tenant_id,
                        repo_id = %repo_id,
                        role = %path,
                        "A built-in role differs from every definition the engine shipped; \
                         left as it is and listed as a pending system update"
                    );
                }
                records.push((path, record(&definition, pending)));
            }
            Decision::Write { props, pending } => {
                tracing::info!(
                    tenant_id = %tenant_id,
                    repo_id = %repo_id,
                    role = %path,
                    "Reconciling a built-in role with the engine's definition"
                );
                writes.push((path.clone(), props));
                records.push((path, record(&definition, pending)));
            }
        }
    }
    write_roles(&storage, tenant_id, repo_id, &writes).await?;
    for (path, entry) in records {
        system_update_repo
            .set_applied(tenant_id, repo_id, ResourceType::StockRole, &path, entry)
            .await?;
    }
    Ok(writes.len())
}

/// Stock roles an administrator has to decide about, with what applying the
/// definition would change. Pending = recorded as pending, or (before the
/// first resync) unknown to the engine, and still different from the
/// definition.
pub(crate) async fn pending_stock_roles<S: Storage, R: SystemUpdateRepository>(
    storage: &Arc<S>,
    system_update_repo: &R,
    tenant_id: &str,
    repo_id: &str,
    workspaces: &[(Workspace, String)],
) -> Result<Vec<(String, String, String, Vec<BreakingChange>)>> {
    let mut out = Vec::new();
    for (path, definition) in defined_roles(workspaces) {
        let Some(stored) = stored_role(storage, tenant_id, repo_id, &path).await? else {
            continue;
        };
        let def_hash = hash_props(&definition);
        let stored_hash = hash_props(&stored);
        if stored_hash == def_hash {
            continue;
        }
        let entry = system_update_repo
            .get_applied(tenant_id, repo_id, ResourceType::StockRole, &path)
            .await?;
        let pending = match entry.as_ref().map(recorded) {
            Some(r) if r.definition.is_some() => r.pending,
            _ => !is_shipped(&path, &stored_hash),
        };
        if pending {
            out.push((path, def_hash, stored_hash, role_diff(&stored, &definition)));
        }
    }
    Ok(out)
}

/// The administrator's decision: replace the stock role at `path` with the
/// definition and record it (no longer pending).
pub async fn apply_stock_role<S: TransactionalStorage, R: SystemUpdateRepository>(
    storage: Arc<S>,
    system_update_repo: &R,
    tenant_id: &str,
    repo_id: &str,
    workspaces: &[(Workspace, String)],
    path: &str,
) -> Result<bool> {
    let Some((_, definition)) = defined_roles(workspaces)
        .into_iter()
        .find(|(p, _)| p == path)
    else {
        return Ok(false);
    };
    if stored_role(&storage, tenant_id, repo_id, path)
        .await?
        .is_none()
    {
        return Ok(false);
    }
    write_roles(
        &storage,
        tenant_id,
        repo_id,
        &[(path.to_string(), definition.clone())],
    )
    .await?;
    system_update_repo
        .set_applied(
            tenant_id,
            repo_id,
            ResourceType::StockRole,
            path,
            record(&definition, false),
        )
        .await?;
    Ok(true)
}

#[cfg(test)]
mod tests;

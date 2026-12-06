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
//! and skips any node that already exists. The definition resync updates the
//! stored WORKSPACE definition but not those nodes, so a repository created
//! before a role gained a grant kept the old role for good: an upgraded engine
//! enforced its old permissions while a new repository got the new ones.
//!
//! This pass brings each stock role node up to the definition, gated on the
//! definition's content hash (recorded as [`ResourceType::StockRole`]):
//!
//! * hash recorded and unchanged: nothing to do;
//! * the node is exactly the last definition written (its content hash is the
//!   recorded one): it is replaced by the new definition, so a removed grant is
//!   removed too;
//! * otherwise (no record yet, or an administrator edited the role): MERGED.
//!   Every permission of the definition is there afterwards, every permission
//!   the stored node had that the definition lacks is kept, `inherits` is the
//!   union, and other properties of the definition win. Nothing an
//!   administrator added is lost; the definition's grants always arrive.
//!
//! A stock role an administrator deleted is not recreated.

use raisin_error::Result;
use raisin_models::auth::AuthContext;
use raisin_models::nodes::properties::PropertyValue;
use raisin_models::nodes::types::initial_structure::InitialChild;
use raisin_models::workspace::Workspace;
use raisin_storage::system_updates::{ResourceType, SystemUpdateRepository};
use raisin_storage::transactional::TransactionalStorage;
use raisin_storage::{scope::RepoScope, WorkspaceRepository};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;

const ACL_WORKSPACE: &str = "raisin:access_control";
const ROLE_TYPE: &str = "raisin:Role";

type Props = HashMap<String, PropertyValue>;

/// Every `raisin:Role` in an initial structure, with the path it is created at.
fn stock_roles(children: &[InitialChild]) -> Vec<(String, Props)> {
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

/// Content hash of a property map, independent of map order.
fn hash_props(props: &Props) -> String {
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
    let sorted: std::collections::BTreeMap<&String, serde_json::Value> = props
        .iter()
        .map(|(k, v)| (k, canonical(serde_json::to_value(v).unwrap_or_default())))
        .collect();
    let text = serde_json::to_string(&sorted).unwrap_or_default();
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn array_union(first: &PropertyValue, then: Option<&PropertyValue>) -> PropertyValue {
    let mut items = match first {
        PropertyValue::Array(a) => a.clone(),
        other => return other.clone(),
    };
    if let Some(PropertyValue::Array(extra)) = then {
        for item in extra {
            if !items.contains(item) {
                items.push(item.clone());
            }
        }
    }
    PropertyValue::Array(items)
}

/// The definition merged into a stored role: see the module docs.
pub(crate) fn merge_role(definition: &Props, stored: &Props) -> Props {
    let mut merged = stored.clone();
    for (key, value) in definition {
        let value = if key == "permissions" || key == "inherits" {
            array_union(value, stored.get(key))
        } else {
            value.clone()
        };
        merged.insert(key.clone(), value);
    }
    merged
}

/// Bring the stock role nodes of one repository up to `workspaces`' definition
/// of `raisin:access_control`. Returns how many role nodes were written.
pub async fn resync_stock_roles<S: TransactionalStorage, R: SystemUpdateRepository>(
    storage: Arc<S>,
    system_update_repo: &R,
    tenant_id: &str,
    repo_id: &str,
    workspaces: &[(Workspace, String)],
) -> Result<usize> {
    let Some((definition, _)) = workspaces.iter().find(|(w, _)| w.name == ACL_WORKSPACE) else {
        return Ok(0);
    };
    let roles = definition
        .initial_structure
        .as_ref()
        .and_then(|s| s.children.as_deref())
        .map(stock_roles)
        .unwrap_or_default();
    if roles.is_empty() {
        return Ok(0);
    }
    // The workspace pins its own branch; a repository without the workspace
    // has no roles to bring up to date.
    let Some(stored_ws) = storage
        .workspaces()
        .get(RepoScope::new(tenant_id, repo_id), ACL_WORKSPACE)
        .await?
    else {
        return Ok(0);
    };
    let branch = stored_ws.config.default_branch.clone();

    let ctx = storage.begin_context().await?;
    ctx.set_tenant_repo(tenant_id, repo_id)?;
    ctx.set_branch(&branch)?;
    ctx.set_actor("system")?;
    ctx.set_auth_context(AuthContext::system())?;
    ctx.set_message("Update built-in roles to the engine's definition")?;

    let mut written = 0usize;
    let mut record = Vec::new();
    for (path, props) in roles {
        let def_hash = hash_props(&props);
        let applied = system_update_repo
            .get_applied(tenant_id, repo_id, ResourceType::StockRole, &path)
            .await?;
        if applied.as_ref().map(|a| a.content_hash.as_str()) == Some(def_hash.as_str()) {
            continue;
        }
        let Some(mut node) = ctx.get_node_by_path(ACL_WORKSPACE, &path).await? else {
            continue;
        };
        if node.node_type != ROLE_TYPE {
            continue;
        }
        let pristine = applied
            .as_ref()
            .is_some_and(|a| a.content_hash == hash_props(&node.properties));
        let next = if pristine {
            props.clone()
        } else {
            merge_role(&props, &node.properties)
        };
        if next != node.properties {
            tracing::info!(
                tenant_id = %tenant_id,
                repo_id = %repo_id,
                role = %path,
                replaced = pristine,
                "Updating a built-in role to the engine's definition"
            );
            node.properties = next;
            ctx.put_node(ACL_WORKSPACE, &node).await?;
            written += 1;
        }
        record.push((path, def_hash));
    }

    if written > 0 {
        ctx.commit().await?;
    }
    for (path, hash) in record {
        system_update_repo
            .set_applied(
                tenant_id,
                repo_id,
                ResourceType::StockRole,
                &path,
                raisin_storage::system_updates::AppliedDefinition {
                    content_hash: hash,
                    applied_version: None,
                    applied_at: chrono::Utc::now(),
                    applied_by: "system".to_string(),
                },
            )
            .await?;
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dashmap::DashMap;
    use raisin_storage::system_updates::AppliedDefinition;
    use raisin_storage::transactional::TransactionalContext;
    use raisin_storage::Storage;
    use raisin_storage_memory::InMemoryStorage;

    const TENANT: &str = "t";
    const REPO: &str = "r";
    const ROLE: &str = "/roles/authenticated_user";

    #[derive(Default)]
    struct MemoryUpdateRepo {
        applied: DashMap<String, AppliedDefinition>,
    }

    fn key(rt: ResourceType, name: &str) -> String {
        format!("{rt}\0{name}")
    }

    #[async_trait::async_trait]
    impl SystemUpdateRepository for MemoryUpdateRepo {
        async fn get_applied(
            &self,
            _t: &str,
            _r: &str,
            rt: ResourceType,
            name: &str,
        ) -> Result<Option<AppliedDefinition>> {
            Ok(self.applied.get(&key(rt, name)).map(|e| e.clone()))
        }
        async fn set_applied(
            &self,
            _t: &str,
            _r: &str,
            rt: ResourceType,
            name: &str,
            entry: AppliedDefinition,
        ) -> Result<()> {
            self.applied.insert(key(rt, name), entry);
            Ok(())
        }
        async fn list_applied(
            &self,
            _t: &str,
            _r: &str,
        ) -> Result<Vec<(ResourceType, String, AppliedDefinition)>> {
            Ok(vec![])
        }
        async fn delete_applied(
            &self,
            _t: &str,
            _r: &str,
            rt: ResourceType,
            name: &str,
        ) -> Result<()> {
            self.applied.remove(&key(rt, name));
            Ok(())
        }
    }

    fn definitions() -> Vec<(Workspace, String)> {
        crate::definitions::DefinitionResolver::embedded_only().workspaces()
    }

    fn acl(defs: &[(Workspace, String)]) -> Workspace {
        defs.iter()
            .find(|(w, _)| w.name == ACL_WORKSPACE)
            .expect("raisin:access_control is built in")
            .0
            .clone()
    }

    fn permissions(props: &Props) -> Vec<PropertyValue> {
        match props.get("permissions") {
            Some(PropertyValue::Array(a)) => a.clone(),
            _ => vec![],
        }
    }

    fn path_of(p: &PropertyValue) -> String {
        match p {
            PropertyValue::Object(o) => match o.get("path") {
                Some(PropertyValue::String(s)) => s.clone(),
                _ => String::new(),
            },
            _ => String::new(),
        }
    }

    async fn role(storage: &Arc<InMemoryStorage>) -> Props {
        let ctx = storage.begin_context().await.unwrap();
        ctx.set_tenant_repo(TENANT, REPO).unwrap();
        ctx.set_branch("main").unwrap();
        ctx.get_node_by_path(ACL_WORKSPACE, ROLE)
            .await
            .unwrap()
            .expect("stock role exists")
            .properties
    }

    async fn set_role(storage: &Arc<InMemoryStorage>, props: Props) {
        let ctx = storage.begin_context().await.unwrap();
        ctx.set_tenant_repo(TENANT, REPO).unwrap();
        ctx.set_branch("main").unwrap();
        ctx.set_actor("test").unwrap();
        ctx.set_auth_context(AuthContext::system()).unwrap();
        ctx.set_message("test").unwrap();
        let mut node = ctx
            .get_node_by_path(ACL_WORKSPACE, ROLE)
            .await
            .unwrap()
            .unwrap();
        node.properties = props;
        ctx.put_node(ACL_WORKSPACE, &node).await.unwrap();
        ctx.commit().await.unwrap();
    }

    /// A repository created by an older engine: its `authenticated_user` has
    /// no grant on the whole inbox (so notifications cannot be updated) and an
    /// administrator added a grant of their own.
    async fn upgraded_repo() -> (Arc<InMemoryStorage>, Props, PropertyValue) {
        let storage = Arc::new(InMemoryStorage::default());
        let defs = definitions();
        storage
            .workspaces()
            .put(RepoScope::new(TENANT, REPO), acl(&defs))
            .await
            .unwrap();
        crate::workspace_structure_init::create_workspace_initial_structure(
            storage.clone(),
            TENANT,
            REPO,
            ACL_WORKSPACE,
        )
        .await
        .unwrap();
        let current = role(&storage).await;
        let inbox = permissions(&current)
            .into_iter()
            .find(|p| path_of(p) == "users/**/inbox/**")
            .expect("the definition grants the inbox");
        let admin_grant = PropertyValue::Object(HashMap::from([
            (
                "path".to_string(),
                PropertyValue::String("custom/**".to_string()),
            ),
            (
                "operations".to_string(),
                PropertyValue::Array(vec![PropertyValue::String("read".to_string())]),
            ),
        ]));
        let mut old = current.clone();
        let mut perms: Vec<PropertyValue> = permissions(&current)
            .into_iter()
            .filter(|p| p != &inbox)
            .collect();
        perms.push(admin_grant.clone());
        old.insert("permissions".to_string(), PropertyValue::Array(perms));
        set_role(&storage, old).await;
        (storage, current, admin_grant)
    }

    #[tokio::test]
    async fn an_upgraded_repository_gets_the_definitions_grants_and_keeps_its_own() {
        let (storage, definition, admin_grant) = upgraded_repo().await;
        let repo = MemoryUpdateRepo::default();
        let defs = definitions();

        let written = resync_stock_roles(storage.clone(), &repo, TENANT, REPO, &defs)
            .await
            .unwrap();
        assert!(written >= 1, "the old role is rewritten");
        let now = permissions(&role(&storage).await);
        for grant in permissions(&definition) {
            assert!(now.contains(&grant), "missing {grant:?}");
        }
        assert!(
            now.contains(&admin_grant),
            "an administrator's grant is kept"
        );

        // Recorded: the next boot writes nothing.
        let again = resync_stock_roles(storage.clone(), &repo, TENANT, REPO, &defs)
            .await
            .unwrap();
        assert_eq!(again, 0);
    }

    #[tokio::test]
    async fn an_untouched_role_follows_the_definition_exactly() {
        let (storage, definition, _) = upgraded_repo().await;
        let repo = MemoryUpdateRepo::default();
        let defs = definitions();
        // The role as the definition wrote it, and recorded so.
        set_role(&storage, definition.clone()).await;
        resync_stock_roles(storage.clone(), &repo, TENANT, REPO, &defs)
            .await
            .unwrap();
        assert_eq!(role(&storage).await, definition);

        // A later definition drops a grant: an untouched role loses it too.
        let mut next = defs.clone();
        let ws = next
            .iter_mut()
            .find(|(w, _)| w.name == ACL_WORKSPACE)
            .unwrap();
        let mut narrower = definition.clone();
        let mut perms = permissions(&definition);
        let dropped = perms.pop().unwrap();
        narrower.insert("permissions".to_string(), PropertyValue::Array(perms));
        fn set(children: &mut [InitialChild], path: &str, at: &str, props: &Props) {
            for c in children {
                let here = format!("{at}/{}", crate::sanitize_name(&c.name).unwrap());
                if here == path {
                    c.properties = Some(
                        props
                            .iter()
                            .map(|(k, v)| (k.clone(), serde_json::to_value(v).unwrap()))
                            .collect(),
                    );
                }
                if let Some(n) = c.children.as_mut() {
                    set(n, path, &here, props);
                }
            }
        }
        set(
            ws.0.initial_structure
                .as_mut()
                .unwrap()
                .children
                .as_mut()
                .unwrap(),
            ROLE,
            "",
            &narrower,
        );
        let written = resync_stock_roles(storage.clone(), &repo, TENANT, REPO, &next)
            .await
            .unwrap();
        assert_eq!(written, 1);
        assert!(!permissions(&role(&storage).await).contains(&dropped));
    }

    #[test]
    fn merge_keeps_both_sides_and_the_definition_wins_scalars() {
        let def: Props = HashMap::from([
            ("name".to_string(), PropertyValue::String("New".into())),
            (
                "inherits".to_string(),
                PropertyValue::Array(vec![PropertyValue::String("a".into())]),
            ),
        ]);
        let stored: Props = HashMap::from([
            ("name".to_string(), PropertyValue::String("Old".into())),
            (
                "inherits".to_string(),
                PropertyValue::Array(vec![PropertyValue::String("b".into())]),
            ),
            ("note".to_string(), PropertyValue::String("mine".into())),
        ]);
        let m = merge_role(&def, &stored);
        assert_eq!(m.get("name"), Some(&PropertyValue::String("New".into())));
        assert_eq!(
            m.get("inherits"),
            Some(&PropertyValue::Array(vec![
                PropertyValue::String("a".into()),
                PropertyValue::String("b".into())
            ]))
        );
        assert_eq!(m.get("note"), Some(&PropertyValue::String("mine".into())));
    }
}

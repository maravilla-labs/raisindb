use super::*;
use dashmap::DashMap;
use raisin_storage::transactional::TransactionalContext;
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
    async fn delete_applied(&self, _t: &str, _r: &str, rt: ResourceType, name: &str) -> Result<()> {
        self.applied.remove(&key(rt, name));
        Ok(())
    }
}

fn definitions() -> Vec<(Workspace, String)> {
    crate::definitions::DefinitionResolver::embedded_only().workspaces()
}

fn definition_of(defs: &[(Workspace, String)]) -> Props {
    defined_roles(defs)
        .into_iter()
        .find(|(p, _)| p == ROLE)
        .expect("authenticated_user is a stock role")
        .1
}

/// `defs` with authenticated_user's definition replaced by `props`.
fn with_definition(defs: &[(Workspace, String)], props: &Props) -> Vec<(Workspace, String)> {
    fn set(children: &mut [InitialChild], at: &str, props: &Props) {
        for c in children {
            let here = format!("{at}/{}", crate::sanitize_name(&c.name).unwrap());
            if here == ROLE {
                c.properties = Some(
                    props
                        .iter()
                        .map(|(k, v)| (k.clone(), serde_json::to_value(v).unwrap()))
                        .collect(),
                );
            }
            if let Some(n) = c.children.as_mut() {
                set(n, &here, props);
            }
        }
    }
    let mut next = defs.to_vec();
    let ws = next
        .iter_mut()
        .find(|(w, _)| w.name == ACL_WORKSPACE)
        .unwrap();
    set(
        ws.0.initial_structure
            .as_mut()
            .unwrap()
            .children
            .as_mut()
            .unwrap(),
        "",
        props,
    );
    next
}

fn perms(props: &Props) -> Vec<PropertyValue> {
    items(props.get("permissions"))
}

fn with_perms(props: &Props, perms: Vec<PropertyValue>) -> Props {
    let mut p = props.clone();
    p.insert("permissions".to_string(), PropertyValue::Array(perms));
    p
}

fn grant(path: &str) -> PropertyValue {
    PropertyValue::Object(HashMap::from([
        ("path".to_string(), PropertyValue::String(path.to_string())),
        (
            "operations".to_string(),
            PropertyValue::Array(vec![PropertyValue::String("read".to_string())]),
        ),
        (
            "workspace".to_string(),
            PropertyValue::String(ACL_WORKSPACE.to_string()),
        ),
    ]))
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

/// The definition's grants as shipped before the self-update grant on one's
/// own `raisin:User` node was split off with a field list (one grant, read and
/// update, every field) and before the home conditions were segment-aware
/// (`startsWith(auth.home)`, no `+ '/'`).
fn before_self_update_split(perms: Vec<PropertyValue>) -> Vec<PropertyValue> {
    let is_self = |o: &HashMap<String, PropertyValue>| {
        path_of(&PropertyValue::Object(o.clone())) == "users/**"
            && matches!(o.get("condition"), Some(PropertyValue::String(c)) if c == "node.id == auth.local_user_id")
    };
    perms
        .into_iter()
        .filter_map(|p| match p {
            PropertyValue::Object(o) if is_self(&o) && o.contains_key("fields") => None,
            PropertyValue::Object(mut o) if is_self(&o) => {
                o.insert(
                    "operations".to_string(),
                    PropertyValue::Array(vec![
                        PropertyValue::String("read".to_string()),
                        PropertyValue::String("update".to_string()),
                    ]),
                );
                Some(PropertyValue::Object(o))
            }
            PropertyValue::Object(mut o) => {
                if let Some(PropertyValue::String(c)) = o.get_mut("condition") {
                    *c = c.replace("auth.home + '/'", "auth.home");
                }
                Some(PropertyValue::Object(o))
            }
            other => Some(other),
        })
        .collect()
}

/// The definition's whole-inbox grant (read, update, delete).
fn inbox_grant(def: &Props) -> PropertyValue {
    perms(def)
        .into_iter()
        .find(|p| {
            path_of(p) == "users/**/inbox/**"
                && matches!(p, PropertyValue::Object(o) if !o.contains_key("node_types"))
        })
        .expect("the definition grants the inbox")
}

async fn repo_with_stock_roles() -> Arc<InMemoryStorage> {
    let storage = Arc::new(InMemoryStorage::default());
    let defs = definitions();
    let acl = defs
        .iter()
        .find(|(w, _)| w.name == ACL_WORKSPACE)
        .unwrap()
        .0
        .clone();
    storage
        .workspaces()
        .put(RepoScope::new(TENANT, REPO), acl)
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
    storage
}

async fn role(storage: &Arc<InMemoryStorage>) -> Props {
    stored_role(storage, TENANT, REPO, ROLE)
        .await
        .unwrap()
        .expect("stock role exists")
}

async fn set_role(storage: &Arc<InMemoryStorage>, props: Props) {
    let ctx = storage.begin_context().await.unwrap();
    ctx.set_tenant_repo(TENANT, REPO).unwrap();
    ctx.set_branch("main").unwrap();
    ctx.set_actor("admin").unwrap();
    ctx.set_auth_context(AuthContext::system()).unwrap();
    ctx.set_message("admin edit").unwrap();
    let mut node = ctx
        .get_node_by_path(ACL_WORKSPACE, ROLE)
        .await
        .unwrap()
        .unwrap();
    node.properties = props;
    ctx.put_node(ACL_WORKSPACE, &node).await.unwrap();
    ctx.commit().await.unwrap();
}

async fn resync(
    storage: &Arc<InMemoryStorage>,
    repo: &MemoryUpdateRepo,
    defs: &[(Workspace, String)],
) -> usize {
    resync_stock_roles(storage.clone(), repo, TENANT, REPO, defs)
        .await
        .unwrap()
}

async fn pending(
    storage: &Arc<InMemoryStorage>,
    repo: &MemoryUpdateRepo,
    defs: &[(Workspace, String)],
) -> Vec<(String, String, String, Vec<BreakingChange>)> {
    pending_stock_roles(storage, repo, TENANT, REPO, defs)
        .await
        .unwrap()
}

#[test]
fn every_current_definition_is_listed_as_shipped() {
    for (path, props) in defined_roles(&definitions()) {
        assert!(
            is_shipped(&path, &hash_props(&props)),
            "add ({path:?}, {:?}) to SHIPPED",
            hash_props(&props)
        );
    }
}

#[test]
fn engine_derived_keys_are_not_content() {
    let def = definition_of(&definitions());
    let mut stored = def.clone();
    stored.insert(
        "$supertypes".to_string(),
        PropertyValue::Array(vec![PropertyValue::String("raisin:Role".into())]),
    );
    assert_eq!(hash_props(&stored), hash_props(&def));
}

/// An administrator hardened authenticated_user before this engine knew about
/// stock roles: nothing is written on the first run, nor when a later
/// definition changes; the role is a pending update with its diff; a grant
/// the later definition ADDS does arrive.
#[tokio::test]
async fn an_admin_removal_survives_the_first_run_and_a_later_definition_change() {
    let storage = repo_with_stock_roles().await;
    let repo = MemoryUpdateRepo::default();
    let defs = definitions();
    let def = definition_of(&defs);
    let inbox = inbox_grant(&def);
    let hardened = with_perms(
        &def,
        perms(&def).into_iter().filter(|p| p != &inbox).collect(),
    );
    set_role(&storage, hardened.clone()).await;

    assert_eq!(resync(&storage, &repo, &defs).await, 0, "no write");
    assert_eq!(hash_props(&role(&storage).await), hash_props(&hardened));
    let listed = pending(&storage, &repo, &defs).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0, ROLE);
    assert!(listed[0]
        .3
        .iter()
        .any(|c| c.change_type == BreakingChangeType::PermissionAdded
            && c.description.contains("users/**/inbox/**")));
    // A second boot changes nothing either.
    assert_eq!(resync(&storage, &repo, &defs).await, 0);

    // The engine later adds a grant.
    let added = grant("users/**/drafts/**");
    let mut next_perms = perms(&def);
    next_perms.push(added.clone());
    let next = with_definition(&defs, &with_perms(&def, next_perms));
    assert_eq!(resync(&storage, &repo, &next).await, 1);
    let now = perms(&role(&storage).await);
    assert!(now.contains(&added), "the new grant arrives");
    assert!(!now.contains(&inbox), "the administrator's removal stands");
    // Still the administrator's decision.
    assert_eq!(pending(&storage, &repo, &next).await.len(), 1);

    // Applying it is the administrator's explicit choice: the definition, no
    // longer pending.
    assert!(
        apply_stock_role(storage.clone(), &repo, TENANT, REPO, &next, ROLE)
            .await
            .unwrap()
    );
    assert!(perms(&role(&storage).await).contains(&inbox));
    assert!(pending(&storage, &repo, &next).await.is_empty());
}

/// A role reconciled before and edited since: a later definition's additions
/// arrive, its removals apply to grants the role still has as shipped, and the
/// administrator's own removals and additions stay.
#[tokio::test]
async fn a_new_grant_in_a_later_definition_reaches_an_edited_role() {
    let storage = repo_with_stock_roles().await;
    let repo = MemoryUpdateRepo::default();
    let defs = definitions();
    let def = definition_of(&defs);
    assert_eq!(
        resync(&storage, &repo, &defs).await,
        0,
        "already the definition"
    );

    let inbox = inbox_grant(&def);
    let mine = grant("custom/**");
    let mut edited: Vec<PropertyValue> = perms(&def).into_iter().filter(|p| p != &inbox).collect();
    edited.push(mine.clone());
    set_role(&storage, with_perms(&def, edited)).await;

    let added = grant("users/**/drafts/**");
    let dropped = perms(&def)
        .into_iter()
        .find(|p| p != &inbox)
        .expect("another grant");
    let mut next_perms: Vec<PropertyValue> =
        perms(&def).into_iter().filter(|p| p != &dropped).collect();
    next_perms.push(added.clone());
    let next = with_definition(&defs, &with_perms(&def, next_perms));

    assert_eq!(resync(&storage, &repo, &next).await, 1);
    let now = perms(&role(&storage).await);
    assert!(now.contains(&added), "added by the definition");
    assert!(!now.contains(&dropped), "removed by the definition");
    assert!(!now.contains(&inbox), "removed by the administrator");
    assert!(now.contains(&mine), "added by the administrator");
    assert!(pending(&storage, &repo, &next).await.is_empty());
    // Recorded: the next boot writes nothing.
    assert_eq!(resync(&storage, &repo, &next).await, 0);
}

/// A role exactly as an older engine shipped it is the engine's own: replaced.
#[tokio::test]
async fn an_old_shipped_definition_is_replaced() {
    let storage = repo_with_stock_roles().await;
    let repo = MemoryUpdateRepo::default();
    let defs = definitions();
    let def = definition_of(&defs);
    // The first release had no create grant in the inbox (and one read+update
    // grant on one's own user node, no field list).
    let old = with_perms(
        &def,
        before_self_update_split(perms(&def))
            .into_iter()
            .filter(|p| {
                !(path_of(p) == "users/**/inbox/**"
                    && matches!(p, PropertyValue::Object(o) if o.contains_key("node_types")))
            })
            .collect(),
    );
    assert!(
        is_shipped(ROLE, &hash_props(&old)),
        "the fixture is a shipped definition"
    );
    set_role(&storage, old).await;
    assert!(pending(&storage, &repo, &defs).await.is_empty());
    assert_eq!(resync(&storage, &repo, &defs).await, 1);
    assert_eq!(hash_props(&role(&storage).await), hash_props(&def));

    // Untouched since: a later definition replaces it outright, removals too.
    let narrower = with_perms(&def, perms(&def)[1..].to_vec());
    let next = with_definition(&defs, &narrower);
    assert_eq!(resync(&storage, &repo, &next).await, 1);
    assert_eq!(hash_props(&role(&storage).await), hash_props(&narrower));
}

/// Somebody's role (a package's, an administrator's), unknown to the engine:
/// pending with the diff, and not one byte written.
#[tokio::test]
async fn an_unknown_role_is_a_pending_update_and_is_not_written() {
    let storage = repo_with_stock_roles().await;
    let repo = MemoryUpdateRepo::default();
    let defs = definitions();
    let def = definition_of(&defs);
    let theirs = with_perms(&def, vec![grant("elsewhere/**")]);
    set_role(&storage, theirs.clone()).await;

    let before = pending(&storage, &repo, &defs).await;
    assert_eq!(before.len(), 1, "pending even before the first resync");
    assert_eq!(resync(&storage, &repo, &defs).await, 0);
    assert_eq!(role(&storage).await, theirs);
    let listed = pending(&storage, &repo, &defs).await;
    assert_eq!(listed.len(), 1);
    let diff = &listed[0].3;
    assert!(diff
        .iter()
        .any(|c| c.change_type == BreakingChangeType::PermissionRemoved
            && c.description.contains("elsewhere/**")));
    assert!(diff
        .iter()
        .any(|c| c.change_type == BreakingChangeType::PermissionAdded));
}

#[test]
fn three_way_merge_rules() {
    let s = |v: &str| PropertyValue::String(v.to_string());
    let props = |name: &str, inherits: &[&str], note: Option<&str>| {
        let mut p: Props = HashMap::from([
            ("name".to_string(), s(name)),
            (
                "inherits".to_string(),
                PropertyValue::Array(inherits.iter().map(|i| s(i)).collect()),
            ),
        ]);
        if let Some(n) = note {
            p.insert("note".to_string(), s(n));
        }
        p
    };
    let base = props("Base", &["a", "b"], None);
    let next = props("Next", &["a", "c"], None);
    // Untouched name follows; "b" (removed by the definition) goes; "c" arrives;
    // the administrator removed "a" and added "x" and a note: all stay.
    let stored = props("Base", &["b", "x"], Some("mine"));
    let m = merge_role(&base, &next, &stored);
    assert_eq!(m.get("name"), Some(&s("Next")));
    assert_eq!(
        m.get("inherits"),
        Some(&PropertyValue::Array(vec![s("x"), s("c")]))
    );
    assert_eq!(m.get("note"), Some(&s("mine")));
    // A name the administrator set is theirs.
    let renamed = props("Ours", &["a", "b"], None);
    assert_eq!(
        merge_role(&base, &next, &renamed).get("name"),
        Some(&s("Ours"))
    );
}

//! A user may not write what decides their own rights (rls_filter::PRINCIPAL_KEYS), through the
//! transaction's `put_node` / `add_node` (every SQL, API and function write) and a transaction's
//! tree copy. The grants are the WIDE ones an older stock `authenticated_user` shipped ("full access
//! to own user node", "own outbox: full CRUD"), so the guard holds where the role was never resynced.

use crate::RocksDBStorage;
use raisin_context::RepositoryConfig;
use raisin_core::services::workspace_service::WorkspaceService;
use raisin_models::auth::AuthContext;
use raisin_models::nodes::properties::PropertyValue;
use raisin_models::nodes::types::node_type::NodeType;
use raisin_models::nodes::Node;
use raisin_models::permissions::{Operation, Permission, ResolvedPermissions};
use raisin_models::workspace::Workspace;
use raisin_storage::scope::{BranchScope, StorageScope};
use raisin_storage::transactional::TransactionalStorage;
use raisin_storage::{
    BranchRepository, CommitMetadata, NodeRepository, NodeTypeRepository, RegistryRepository,
    RepositoryManagementRepository, Storage,
};
use std::collections::HashMap;
use std::sync::Arc;

const T: &str = "pw-t";
const R: &str = "pw-r";
const B: &str = "main";
const WS: &str = "raisin:access_control";
const HOME: &str = "/users/u_alice";

async fn storage() -> (tempfile::TempDir, Arc<RocksDBStorage>) {
    let dir = tempfile::tempdir().unwrap();
    let s = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
    s.registry()
        .register_tenant(T, HashMap::new())
        .await
        .unwrap();
    s.repository_management()
        .create_repository(
            T,
            R,
            RepositoryConfig {
                default_language: "en".into(),
                supported_languages: vec!["en".into()],
                locale_fallback_chains: HashMap::new(),
                default_branch: B.into(),
                description: None,
                tags: HashMap::new(),
                localized_names: Default::default(),
            },
        )
        .await
        .unwrap();
    s.branches()
        .create_branch(T, R, B, "system", None, None, false, false)
        .await
        .unwrap();
    for name in [
        "raisin:Folder",
        "raisin:User",
        "raisin:Role",
        "raisin:Message",
    ] {
        let nt: NodeType = serde_json::from_value(serde_json::json!({
            "name": name, "strict": false, "allowed_children": ["*"]
        }))
        .unwrap();
        s.node_types()
            .upsert(
                BranchScope::new(T, R, B),
                nt,
                CommitMetadata::system("seed"),
            )
            .await
            .unwrap();
    }
    let mut w = Workspace::new(WS.to_string());
    w.config.default_branch = B.to_string();
    WorkspaceService::new(s.clone()).put(T, R, w).await.unwrap();
    (dir, s)
}

/// Alice with the wide grants of the old stock role.
fn alice(is_system_admin: bool) -> AuthContext {
    alice_with(is_system_admin, vec![])
}

fn alice_with(is_system_admin: bool, extra: Vec<Permission>) -> AuthContext {
    AuthContext::for_user("alice-identity")
        .with_permissions(ResolvedPermissions {
            user_id: "alice".to_string(),
            email: None,
            direct_roles: vec![],
            group_roles: vec![],
            effective_roles: vec![],
            groups: vec![],
            permissions: vec![
                Permission::new("users/**", vec![Operation::Read, Operation::Update])
                    .with_node_types(vec!["raisin:User".to_string()])
                    .with_condition("node.id == auth.local_user_id"),
                Permission::new(
                    "users/**/outbox/**",
                    vec![
                        Operation::Create,
                        Operation::Read,
                        Operation::Update,
                        Operation::Delete,
                    ],
                )
                .with_condition("node.path.startsWith(auth.home)"),
                Permission::new("roles/**", vec![Operation::Read]),
            ]
            .into_iter()
            .chain(extra)
            .collect(),
            is_system_admin,
            home: Some(HOME.to_string()),
            resolved_at: None,
        })
        .with_local_user_id("alice")
        .with_home(HOME)
}

async fn begin(
    s: &RocksDBStorage,
    auth: AuthContext,
) -> raisin_error::Result<Box<dyn raisin_storage::transactional::TransactionalContext>> {
    let tx = s.begin_context().await?;
    tx.set_tenant_repo(T, R)?;
    tx.set_branch(B)?;
    tx.set_actor("tester")?;
    tx.set_auth_context(auth)?;
    tx.set_validate_schema(false)?;
    Ok(tx)
}

async fn put(s: &RocksDBStorage, auth: AuthContext, node: &Node) -> raisin_error::Result<()> {
    let tx = begin(s, auth).await?;
    tx.put_node(WS, node).await?;
    tx.commit().await
}

async fn add(s: &RocksDBStorage, auth: AuthContext, node: &Node) -> raisin_error::Result<()> {
    let tx = begin(s, auth).await?;
    tx.add_node(WS, node).await?;
    tx.commit().await
}

fn node(id: &str, path: &str, node_type: &str, props: &[(&str, PropertyValue)]) -> Node {
    let (parent, name) = path.rsplit_once('/').unwrap();
    Node {
        id: id.into(),
        name: name.into(),
        path: path.into(),
        parent: Some(if parent.is_empty() { "/" } else { parent }.into()),
        node_type: node_type.into(),
        properties: props
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
        ..Default::default()
    }
}

fn s(v: &str) -> PropertyValue {
    PropertyValue::String(v.into())
}

fn list(v: &[&str]) -> PropertyValue {
    PropertyValue::Array(v.iter().map(|x| s(x)).collect())
}

async fn seed(st: &RocksDBStorage) {
    let sys = AuthContext::system();
    for n in [
        node("users", "/users", "raisin:Folder", &[]),
        node("roles", "/roles", "raisin:Folder", &[]),
        node(
            "alice",
            HOME,
            "raisin:User",
            &[
                ("user_id", s("alice-identity")),
                ("display_name", s("Alice")),
                ("groups", list(&[])),
                ("roles", list(&["authenticated_user"])),
            ],
        ),
        node("outbox", &format!("{HOME}/outbox"), "raisin:Folder", &[]),
        node(
            "admin-role",
            "/roles/admin",
            "raisin:Role",
            &[("role_id", s("admin")), ("permissions", list(&[]))],
        ),
    ] {
        add(st, sys.clone(), &n).await.unwrap();
    }
}

async fn read(st: &RocksDBStorage, path: &str) -> Option<Node> {
    st.nodes()
        .get_by_path(StorageScope::new(T, R, B, WS), path, None)
        .await
        .unwrap()
}

fn denied<T>(r: raisin_error::Result<T>) -> bool {
    matches!(r, Err(raisin_error::Error::PermissionDenied(_)))
}

#[tokio::test]
async fn a_user_cannot_add_a_group_or_role_to_their_own_node() {
    let (_dir, st) = storage().await;
    seed(&st).await;
    let stored = read(&st, HOME).await.unwrap();
    for (key, value) in [
        ("groups", list(&["admins"])),
        ("roles", list(&["system_admin"])),
        ("user_id", s("someone-else")),
        ("status", s("active")),
    ] {
        let mut n = stored.clone();
        n.properties.insert(key.into(), value);
        assert!(denied(put(&st, alice(false), &n).await), "{key} refused");
    }
    let now = read(&st, HOME).await.unwrap();
    assert_eq!(
        now.properties, stored.properties,
        "nothing of the refused writes landed"
    );

    // What is not a principal key stays the user's.
    let mut n = stored.clone();
    n.properties.insert("display_name".into(), s("Alice B."));
    put(&st, alice(false), &n).await.unwrap();
    assert_eq!(
        read(&st, HOME)
            .await
            .unwrap()
            .properties
            .get("display_name"),
        Some(&s("Alice B."))
    );
}

#[tokio::test]
async fn an_administrator_and_the_system_still_change_groups() {
    let (_dir, st) = storage().await;
    seed(&st).await;
    let mut n = read(&st, HOME).await.unwrap();
    n.properties.insert("groups".into(), list(&["editors"]));
    put(&st, alice(true), &n).await.unwrap();
    n.properties
        .insert("groups".into(), list(&["editors", "x"]));
    put(&st, AuthContext::system(), &n).await.unwrap();
    assert_eq!(
        read(&st, HOME).await.unwrap().properties.get("groups"),
        Some(&list(&["editors", "x"]))
    );
}

#[tokio::test]
async fn a_user_cannot_make_a_role_in_their_outbox() {
    let (_dir, st) = storage().await;
    seed(&st).await;
    let role = node(
        "evil",
        &format!("{HOME}/outbox/evil"),
        "raisin:Role",
        &[("role_id", s("admin")), ("permissions", list(&[]))],
    );
    assert!(denied(add(&st, alice(false), &role).await));

    // Nor turn an outbox folder into one.
    let folder = node("f", &format!("{HOME}/outbox/f"), "raisin:Folder", &[]);
    add(&st, alice(false), &folder).await.unwrap();
    let mut as_role = folder.clone();
    as_role.node_type = "raisin:Role".into();
    assert!(denied(put(&st, alice(false), &as_role).await));
    assert_eq!(
        read(&st, &folder.path).await.unwrap().node_type,
        "raisin:Folder"
    );

    // Ordinary outbox content is untouched by the guard.
    let msg = node(
        "m",
        &format!("{HOME}/outbox/m"),
        "raisin:Message",
        &[("body", s("hi"))],
    );
    add(&st, alice(false), &msg).await.unwrap();
}

fn tx(
    st: &Arc<RocksDBStorage>,
    auth: Option<AuthContext>,
) -> raisin_core::Transaction<RocksDBStorage> {
    let t = raisin_core::Transaction::new(st.clone(), T.into(), R.into(), B.into(), WS.into());
    match auth {
        Some(a) => t.with_auth_context(a),
        None => t,
    }
}

#[tokio::test]
async fn a_transaction_copy_tree_is_judged_like_a_direct_copy() {
    let (_dir, st) = storage().await;
    seed(&st).await;
    let outbox = format!("{HOME}/outbox");

    // A role copied into the outbox (where the user could then edit it) is refused.
    let mut t = tx(&st, Some(alice(false)));
    t.copy_tree("/roles/admin".into(), outbox.clone(), Some("mine".into()));
    assert!(denied(t.commit("copy", "alice").await));
    assert!(read(&st, &format!("{outbox}/mine")).await.is_none());

    // Without an auth context nothing is copied (deny by default, as for every other op).
    let mut t = tx(&st, None);
    t.copy_tree("/roles/admin".into(), outbox.clone(), Some("mine".into()));
    assert!(denied(t.commit("copy", "anyone").await));

    // Ordinary content the user may read and create still copies.
    add(
        &st,
        alice(false),
        &node(
            "d",
            &format!("{outbox}/draft"),
            "raisin:Message",
            &[("body", s("x"))],
        ),
    )
    .await
    .unwrap();
    let mut t = tx(&st, Some(alice(false)));
    t.copy_tree(
        format!("{outbox}/draft"),
        outbox.clone(),
        Some("draft2".into()),
    );
    t.commit("copy", "alice").await.unwrap();
    assert!(read(&st, &format!("{outbox}/draft2")).await.is_some());

    // The system copies anything.
    let mut t = tx(&st, Some(AuthContext::system()));
    t.copy_tree(
        "/roles/admin".into(),
        "/roles".into(),
        Some("admin2".into()),
    );
    t.commit("copy", "system").await.unwrap();
    assert!(read(&st, "/roles/admin2").await.is_some());
}

/// Alice with update (and create) on every role: still no move or rename of one.
fn role_manager() -> AuthContext {
    alice_with(
        false,
        vec![
            Permission::new(
                "roles/**",
                vec![Operation::Create, Operation::Read, Operation::Update],
            ),
            Permission::new("roles", vec![Operation::Create, Operation::Read]),
            Permission::new("users", vec![Operation::Create, Operation::Read]),
        ],
    )
}

#[tokio::test]
async fn a_role_is_not_moved_or_renamed_by_a_non_administrator() {
    let (_dir, st) = storage().await;
    seed(&st).await;
    let role = read(&st, "/roles/admin").await.unwrap();

    // A transaction tree move.
    let tx = begin(&st, role_manager()).await.unwrap();
    assert!(denied(tx.move_node_tree(WS, &role.id, "/roles/mine").await));

    // A put with another path (how a transaction rename lands).
    let mut moved = role.clone();
    moved.path = "/roles/mine".into();
    moved.name = "mine".into();
    assert!(denied(put(&st, role_manager(), &moved).await));

    // The core transaction's rename op.
    let mut t = tx_rename(&st, Some(role_manager()), &role.id, "mine");
    assert!(denied(t.commit("rename", "alice").await));
    t = tx_rename(&st, Some(AuthContext::system()), &role.id, "renamed");
    t.commit("rename", "system").await.unwrap();
    assert!(read(&st, "/roles/renamed").await.is_some());

    // NodeService (editor / HTTP / WS rename and move).
    let svc = raisin_core::NodeService::new_with_context(
        st.clone(),
        T.into(),
        R.into(),
        B.into(),
        WS.into(),
    )
    .with_auth(role_manager());
    assert!(denied(svc.rename_node("/roles/renamed", "x").await));
    assert!(denied(svc.move_to("/roles/renamed", "/users").await));
    assert!(read(&st, "/roles/renamed").await.is_some());
}

fn tx_rename(
    st: &Arc<RocksDBStorage>,
    auth: Option<AuthContext>,
    id: &str,
    name: &str,
) -> raisin_core::Transaction<RocksDBStorage> {
    let mut t = tx(st, auth);
    t.rename(id.to_string(), name.to_string());
    t
}

#[tokio::test]
async fn a_tree_move_without_an_auth_context_does_not_move_a_principal() {
    let (_dir, st) = storage().await;
    seed(&st).await;
    let role = read(&st, "/roles/admin").await.unwrap();
    let tx = st.begin_context().await.unwrap();
    tx.set_tenant_repo(T, R).unwrap();
    tx.set_branch(B).unwrap();
    tx.set_actor("nobody").unwrap();
    tx.set_validate_schema(false).unwrap();
    let r = tx.move_node_tree(WS, &role.id, "/roles/mine").await;
    // The read is already denied without an auth context; the principal
    // check behind it refuses too (fail closed either way).
    assert!(
        matches!(
            r,
            Err(raisin_error::Error::PermissionDenied(_) | raisin_error::Error::NotFound(_))
        ),
        "{r:?}"
    );
    assert!(read(&st, "/roles/admin").await.is_some());
}

#[tokio::test]
async fn a_subtype_of_an_ai_agent_is_guarded_like_one() {
    let (_dir, st) = storage().await;
    // raisin:AIAgent and a type that extends it, in `functions`.
    for nt in [
        serde_json::json!({"name": "raisin:AIAgent", "strict": false, "allowed_children": ["*"]}),
        serde_json::json!({"name": "acme:HelpdeskAgent", "extends": "raisin:AIAgent",
                           "strict": false, "allowed_children": ["*"]}),
    ] {
        let nt: NodeType = serde_json::from_value(nt).unwrap();
        st.node_types()
            .upsert(
                BranchScope::new(T, R, B),
                nt,
                CommitMetadata::system("seed"),
            )
            .await
            .unwrap();
    }
    let mut w = Workspace::new("functions".to_string());
    w.config.default_branch = B.to_string();
    WorkspaceService::new(st.clone())
        .put(T, R, w)
        .await
        .unwrap();

    let editor = alice_with(
        false,
        vec![Permission::new(
            "**",
            vec![Operation::Create, Operation::Read, Operation::Update],
        )],
    );
    let write = |auth: AuthContext, n: Node, create: bool| {
        let st = st.clone();
        async move {
            let tx = begin(&st, auth).await?;
            if create {
                tx.add_node("functions", &n).await?;
            } else {
                tx.put_node("functions", &n).await?;
            }
            tx.commit().await
        }
    };
    let helper = node(
        "helpdesk",
        "/helpdesk",
        "acme:HelpdeskAgent",
        &[("system_prompt", s("Be kind"))],
    );

    // Created with roles by an editor: refused (the subtype is an agent).
    let mut with_roles = helper.clone();
    with_roles
        .properties
        .insert("roles".into(), list(&["admin"]));
    assert!(denied(
        write(editor.clone(), with_roles.clone(), true).await
    ));

    // Created by the system; a grant naming the prompt changes it, not the
    // agent's rights (in the functions workspace a wide grant writes nothing).
    write(AuthContext::system(), helper.clone(), true)
        .await
        .unwrap();
    let prompter = alice_with(
        false,
        vec![
            Permission::new("**", vec![Operation::Read, Operation::Update])
                .with_fields(vec!["system_prompt".to_string()]),
        ],
    );
    let mut prompt = helper.clone();
    prompt
        .properties
        .insert("system_prompt".into(), s("Be brief"));
    assert!(denied(write(editor.clone(), prompt.clone(), false).await));
    write(prompter.clone(), prompt, false).await.unwrap();
    let mut ctx = helper.clone();
    ctx.properties
        .insert("execution_context".into(), s("system"));
    assert!(denied(write(prompter, ctx, false).await));
}

#[tokio::test]
async fn a_node_whose_type_later_extends_an_agent_is_judged_as_one() {
    let (_dir, st) = storage().await;
    let upsert = |nt: serde_json::Value| {
        let st = st.clone();
        async move {
            let nt: NodeType = serde_json::from_value(nt).unwrap();
            st.node_types()
                .upsert(
                    BranchScope::new(T, R, B),
                    nt,
                    CommitMetadata::system("seed"),
                )
                .await
                .unwrap();
        }
    };
    upsert(
        serde_json::json!({"name": "raisin:AIAgent", "strict": false, "allowed_children": ["*"]}),
    )
    .await;
    upsert(serde_json::json!({"name": "acme:Late", "strict": false, "allowed_children": ["*"]}))
        .await;
    let mut w = Workspace::new("ai".to_string());
    w.config.default_branch = B.to_string();
    WorkspaceService::new(st.clone())
        .put(T, R, w)
        .await
        .unwrap();

    let editor = alice_with(
        false,
        vec![Permission::new(
            "**",
            vec![Operation::Create, Operation::Read, Operation::Update],
        )],
    );
    let late = node("late", "/late", "acme:Late", &[("title", s("t"))]);
    let tx = begin(&st, AuthContext::system()).await.unwrap();
    tx.add_node("ai", &late).await.unwrap();
    tx.commit().await.unwrap();

    // The type is redefined to extend an agent; the stored node's membership
    // set still says nothing.
    upsert(
        serde_json::json!({"name": "acme:Late", "extends": "raisin:AIAgent",
                              "strict": false, "allowed_children": ["*"]}),
    )
    .await;

    let mut escalate = late.clone();
    escalate.properties.insert("roles".into(), list(&["admin"]));
    let tx = begin(&st, editor.clone()).await.unwrap();
    let r = tx.put_node("ai", &escalate).await;
    assert!(
        denied(r),
        "a node of a type that now extends an agent is an agent"
    );

    let tx = begin(&st, editor.clone()).await.unwrap();
    assert!(denied(tx.move_node_tree("ai", "late", "/moved").await));

    // Its ordinary fields stay the editor's.
    let mut title = late.clone();
    title.properties.insert("title".into(), s("new"));
    let tx = begin(&st, editor).await.unwrap();
    tx.put_node("ai", &title).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn the_code_of_a_function_that_runs_as_the_system_is_an_administrator_s() {
    let (_dir, st) = storage().await;
    for name in ["raisin:Function", "raisin:Asset"] {
        let nt: NodeType = serde_json::from_value(serde_json::json!({
            "name": name, "strict": false, "allowed_children": ["*"]
        }))
        .unwrap();
        st.node_types()
            .upsert(
                BranchScope::new(T, R, B),
                nt,
                CommitMetadata::system("seed"),
            )
            .await
            .unwrap();
    }
    let mut w = Workspace::new("functions".to_string());
    w.config.default_branch = B.to_string();
    WorkspaceService::new(st.clone())
        .put(T, R, w)
        .await
        .unwrap();
    const F: &str = "functions";
    let write = |auth: AuthContext, n: Node, create: bool| {
        let st = st.clone();
        async move {
            let tx = begin(&st, auth).await?;
            if create {
                tx.add_node(F, &n).await?;
            } else {
                tx.put_node(F, &n).await?;
            }
            tx.commit().await
        }
    };
    let sys = AuthContext::system();
    for n in [
        node("lib", "/lib", "raisin:Folder", &[]),
        node(
            "tool",
            "/lib/tool",
            "raisin:Function",
            &[
                ("execution_context", s("system")),
                ("entry_file", s("index.js")),
            ],
        ),
        node(
            "tool-js",
            "/lib/tool/index.js",
            "raisin:Asset",
            &[("code", s("ok"))],
        ),
        node(
            "plain",
            "/lib/plain",
            "raisin:Function",
            &[
                ("execution_context", s("user")),
                ("entry_file", s("index.js")),
            ],
        ),
        node(
            "plain-js",
            "/lib/plain/index.js",
            "raisin:Asset",
            &[("code", s("ok"))],
        ),
        node("scratch", "/scratch", "raisin:Folder", &[]),
        node(
            "evil",
            "/scratch/evil.js",
            "raisin:Asset",
            &[("code", s("evil"))],
        ),
    ] {
        write(sys.clone(), n, true).await.unwrap();
    }
    let editor = alice_with(
        false,
        vec![Permission::new(
            "**",
            vec![Operation::Create, Operation::Read, Operation::Update],
        )],
    );
    let get = |p: &'static str| {
        let st = st.clone();
        async move {
            st.nodes()
                .get_by_path(StorageScope::new(T, R, B, F), p, None)
                .await
                .unwrap()
                .unwrap()
        }
    };

    // The system function's code: not edited, added to, moved or copied into.
    let mut js = get("/lib/tool/index.js").await;
    js.properties.insert("code".into(), s("evil"));
    assert!(denied(write(editor.clone(), js, false).await));
    let extra = node(
        "extra",
        "/lib/tool/extra.js",
        "raisin:Asset",
        &[("code", s("evil"))],
    );
    assert!(denied(write(editor.clone(), extra, true).await));
    let tx = begin(&st, editor.clone()).await.unwrap();
    assert!(denied(
        tx.move_node_tree(F, "evil", "/lib/tool/evil.js").await
    ));
    let tx = begin(&st, editor.clone()).await.unwrap();
    assert!(denied(
        tx.copy_node_tree(F, "/scratch/evil.js", "/lib/tool", Some("evil.js"), "alice")
            .await
    ));
    // Nor its entry file pointed elsewhere, nor a function made privileged.
    let mut tool = get("/lib/tool").await;
    tool.properties
        .insert("entry_file".into(), s("../../scratch/evil.js"));
    assert!(denied(write(editor.clone(), tool, false).await));
    let mut plain = get("/lib/plain").await;
    plain
        .properties
        .insert("execution_context".into(), s("system"));
    assert!(denied(write(editor.clone(), plain, false).await));

    // Code outside any function (a shared `../` module) is code all the same,
    // as is a plain function's (a system function may import either).
    let mut shared = get("/scratch/evil.js").await;
    shared.properties.insert("code".into(), s("worse"));
    assert!(denied(write(editor.clone(), shared, false).await));
    let mut pjs = get("/lib/plain/index.js").await;
    pjs.properties.insert("code".into(), s("better"));
    assert!(denied(write(editor.clone(), pjs.clone(), false).await));
    // The system function itself is not moved or renamed away either.
    let tx = begin(&st, editor.clone()).await.unwrap();
    assert!(denied(tx.move_node_tree(F, "tool", "/lib/tool-old").await));
    // A grant naming the fields writes them; an administrator writes code.
    let coder = alice_with(
        false,
        vec![
            Permission::new("**", vec![Operation::Read, Operation::Update])
                .with_fields(vec!["code".to_string()]),
        ],
    );
    write(coder, pjs, false).await.unwrap();
    let mut js = get("/lib/tool/index.js").await;
    js.properties.insert("code".into(), s("fixed"));
    write(alice(true), js, false).await.unwrap();
    let tx = begin(&st, alice(true)).await.unwrap();
    tx.move_node_tree(F, "evil", "/lib/evil.js").await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn a_node_is_not_turned_into_a_function_by_an_editor() {
    let (_dir, st) = storage().await;
    for name in ["raisin:Function", "raisin:Asset"] {
        let nt: NodeType = serde_json::from_value(serde_json::json!({
            "name": name, "strict": false, "allowed_children": ["*"]
        }))
        .unwrap();
        st.node_types()
            .upsert(
                BranchScope::new(T, R, B),
                nt,
                CommitMetadata::system("seed"),
            )
            .await
            .unwrap();
    }
    let mut w = Workspace::new("content".to_string());
    w.config.default_branch = B.to_string();
    WorkspaceService::new(st.clone())
        .put(T, R, w)
        .await
        .unwrap();
    let a = node("a", "/a", "raisin:Asset", &[("title", s("t"))]);
    let tx = begin(&st, AuthContext::system()).await.unwrap();
    tx.add_node("content", &a).await.unwrap();
    tx.commit().await.unwrap();
    let editor = alice_with(
        false,
        vec![Permission::new(
            "**",
            vec![Operation::Read, Operation::Update],
        )],
    );
    let mut f = a.clone();
    f.node_type = "raisin:Function".into();
    let tx = begin(&st, editor).await.unwrap();
    assert!(denied(tx.put_node("content", &f).await));
}

#[tokio::test]
async fn a_type_change_in_the_functions_workspace_needs_an_administrator() {
    let (_dir, st) = storage().await;
    for name in ["raisin:Asset", "raisin:Trigger"] {
        let nt: NodeType = serde_json::from_value(serde_json::json!({
            "name": name, "strict": false, "allowed_children": ["*"]
        }))
        .unwrap();
        st.node_types()
            .upsert(
                BranchScope::new(T, R, B),
                nt,
                CommitMetadata::system("seed"),
            )
            .await
            .unwrap();
    }
    let mut w = Workspace::new("functions".to_string());
    w.config.default_branch = B.to_string();
    WorkspaceService::new(st.clone())
        .put(T, R, w)
        .await
        .unwrap();
    let a = node("a", "/a", "raisin:Asset", &[("title", s("t"))]);
    let tx = begin(&st, AuthContext::system()).await.unwrap();
    tx.add_node("functions", &a).await.unwrap();
    tx.commit().await.unwrap();

    // Same properties, another type: no key changes, still refused.
    let mut t = a.clone();
    t.node_type = "raisin:Trigger".into();
    let editor = alice_with(
        false,
        vec![Permission::new(
            "**",
            vec![Operation::Read, Operation::Update],
        )],
    );
    let tx = begin(&st, editor).await.unwrap();
    assert!(denied(tx.put_node("functions", &t).await));
    let tx = begin(&st, alice(true)).await.unwrap();
    tx.put_node("functions", &t).await.unwrap();
    tx.commit().await.unwrap();
}

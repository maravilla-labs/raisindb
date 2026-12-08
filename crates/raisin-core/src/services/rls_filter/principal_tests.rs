//! A person may not change what decides their own rights.
//!
//! The permission service resolves a signed-in user's roles from the `roles`
//! and `groups` of their own `raisin:User` node, a group's roles from the
//! group node and a role's grants from the role node. The stock
//! `authenticated_user` role grants every user `update` on their own user node;
//! before the principal guard that grant (no field list) covered every key, so
//! `groups: [admins]` in one's own node was an escalation to administrator.

use std::collections::HashMap;

use raisin_models::auth::AuthContext;
use raisin_models::nodes::properties::PropertyValue;
use raisin_models::nodes::Node;
use raisin_models::permissions::{Permission, PermissionScope, ResolvedPermissions};

use super::*;

const ACL: &str = "raisin:access_control";
const HOME: &str = "/users/internal/u_alice";

/// The stock `authenticated_user` grants, read from the shipped
/// `access_control.yaml` and parsed the way the permission service parses them.
fn stock_authenticated_user() -> Vec<Permission> {
    let defs = crate::definitions::DefinitionResolver::embedded_only().workspaces();
    let (_, props) = crate::system_updates::stock_roles::defined_roles(&defs)
        .into_iter()
        .find(|(p, _)| p == "/roles/authenticated_user")
        .expect("the stock authenticated_user role");
    let Some(PropertyValue::Array(items)) = props.get("permissions") else {
        panic!("authenticated_user carries permissions");
    };
    items
        .iter()
        .filter_map(crate::services::permission_service::parsing::parse_permission)
        .collect()
}

fn alice(permissions: Vec<Permission>, is_system_admin: bool) -> AuthContext {
    AuthContext::for_user("alice-identity")
        .with_permissions(ResolvedPermissions {
            user_id: "alice-node".to_string(),
            email: Some("alice@example.test".to_string()),
            direct_roles: vec![],
            group_roles: vec![],
            effective_roles: vec!["authenticated_user".to_string()],
            groups: vec![],
            permissions,
            is_system_admin,
            home: Some(HOME.to_string()),
            resolved_at: None,
        })
        .with_local_user_id("alice-node")
        .with_home(HOME)
}

fn s(v: &str) -> PropertyValue {
    PropertyValue::String(v.to_string())
}

fn own_user_node() -> Node {
    let mut properties = HashMap::new();
    properties.insert("user_id".to_string(), s("alice-identity"));
    properties.insert("email".to_string(), s("alice@example.test"));
    properties.insert("display_name".to_string(), s("Alice"));
    properties.insert("status".to_string(), s("active"));
    properties.insert("groups".to_string(), PropertyValue::Array(vec![]));
    properties.insert("roles".to_string(), PropertyValue::Array(vec![]));
    Node {
        id: "alice-node".to_string(),
        name: "u_alice".to_string(),
        path: HOME.to_string(),
        node_type: "raisin:User".to_string(),
        workspace: Some(ACL.to_string()),
        properties,
        ..Default::default()
    }
}

fn scope() -> PermissionScope {
    PermissionScope::new(ACL, "main")
}

fn keys(k: &[&str]) -> Vec<String> {
    k.iter().map(|s| s.to_string()).collect()
}

#[test]
fn stock_role_lets_a_user_update_their_own_node() {
    // The premise: the operation itself is allowed (else the test proves nothing).
    let auth = alice(stock_authenticated_user(), false);
    assert!(can_perform(
        &own_user_node(),
        raisin_models::permissions::Operation::Update,
        &auth,
        &scope()
    ));
}

#[test]
fn a_user_cannot_change_what_decides_their_rights() {
    let auth = alice(stock_authenticated_user(), false);
    let node = own_user_node();
    for key in [
        "groups",
        "roles",
        "user_id",
        "status",
        "email",
        "can_login",
        "birth_date",
    ] {
        let k = keys(&[key]);
        assert_eq!(
            forbidden_update_fields(&node, &k, &auth, &scope()),
            k,
            "`{key}` of one's own user node must be refused"
        );
    }
}

#[tokio::test]
async fn a_user_cannot_change_what_decides_their_rights_async() {
    let auth = alice(stock_authenticated_user(), false);
    let node = own_user_node();
    let k = keys(&["groups", "roles"]);
    assert_eq!(
        forbidden_update_fields_async(&node, &k, &auth, &scope(), None).await,
        k
    );
}

#[test]
fn a_user_can_still_change_their_display_name() {
    let auth = alice(stock_authenticated_user(), false);
    let k = keys(&["display_name"]);
    assert!(forbidden_update_fields(&own_user_node(), &k, &auth, &scope()).is_empty());
}

#[test]
fn a_wide_grant_does_not_cover_principal_keys_an_explicit_one_does() {
    let node = own_user_node();
    let wide = Permission::new(
        "users/**",
        vec![raisin_models::permissions::Operation::Update],
    )
    .with_workspace(ACL);
    let auth = alice(vec![wide.clone()], false);
    assert_eq!(
        forbidden_update_fields(&node, &keys(&["groups"]), &auth, &scope()),
        keys(&["groups"]),
        "a grant without a field list does not reach principal keys"
    );
    assert!(
        forbidden_update_fields(&node, &keys(&["display_name"]), &auth, &scope()).is_empty(),
        "it still covers every other key"
    );

    let mut explicit = wide;
    explicit.fields = Some(keys(&["groups"]));
    let auth = alice(vec![explicit], false);
    assert!(
        forbidden_update_fields(&node, &keys(&["groups"]), &auth, &scope()).is_empty(),
        "a grant that NAMES the key delegates it on purpose"
    );
}

#[test]
fn admin_and_system_still_change_groups() {
    let node = own_user_node();
    let k = keys(&["groups", "roles", "status"]);
    assert!(forbidden_update_fields(&node, &k, &AuthContext::system(), &scope()).is_empty());
    let admin = alice(vec![], true);
    assert!(forbidden_update_fields(&node, &k, &admin, &scope()).is_empty());
}

#[test]
fn creating_a_role_or_group_needs_an_explicit_grant() {
    // A create grant without node_types (the stock outbox grant) admits any type.
    let auth = alice(stock_authenticated_user(), false);
    let path = format!("{HOME}/outbox/r");
    assert_eq!(
        forbidden_create_fields(
            &path,
            "raisin:Role",
            &keys(&["permissions", "role_id"]),
            &auth,
            &scope()
        ),
        keys(&["permissions", "role_id"])
    );
    assert_eq!(
        forbidden_create_fields(
            &path,
            "raisin:Group",
            &keys(&["group_id", "roles"]),
            &auth,
            &scope()
        ),
        keys(&["group_id", "roles"])
    );
    assert_eq!(
        forbidden_create_fields(&path, "raisin:User", &keys(&["user_id"]), &auth, &scope()),
        keys(&["user_id"])
    );
    // Ordinary content in the outbox is untouched.
    assert!(
        forbidden_create_fields(&path, "raisin:Message", &keys(&["body"]), &auth, &scope())
            .is_empty()
    );
}

#[test]
fn principal_keys_outside_the_acl_workspace_are_ordinary() {
    // Only raisin:access_control is read by the permission service.
    let auth = alice(
        vec![Permission::new(
            "**",
            vec![raisin_models::permissions::Operation::Update],
        )],
        false,
    );
    let mut node = own_user_node();
    node.workspace = Some("content".to_string());
    let content = PermissionScope::new("content", "main");
    assert!(forbidden_update_fields(&node, &keys(&["groups"]), &auth, &content).is_empty());
}

#[test]
fn a_node_cannot_be_turned_into_a_principal() {
    let auth = alice(stock_authenticated_user(), false);
    assert!(principal_type_change_refused(
        &auth,
        &scope(),
        &format!("{HOME}/outbox/x"),
        ("raisin:Folder", &[]),
        ("raisin:Role", &[])
    ));
    assert!(!principal_type_change_refused(
        &auth,
        &scope(),
        &format!("{HOME}/outbox/x"),
        ("raisin:Folder", &[]),
        ("raisin:Folder", &[])
    ));
    assert!(!principal_type_change_refused(
        &AuthContext::system(),
        &scope(),
        "/roles/x",
        ("raisin:Folder", &[]),
        ("raisin:Role", &[])
    ));
}

#[test]
fn a_home_condition_does_not_reach_a_home_it_is_a_prefix_of() {
    // `/users/internal/u_alice` is a string prefix of `/users/internal/u_alicex`.
    let auth = alice(stock_authenticated_user(), false);
    let mut other = own_user_node();
    other.id = "m".to_string();
    other.node_type = "raisin:Message".to_string();
    other.path = format!("{HOME}x/inbox/m");
    for op in [
        raisin_models::permissions::Operation::Read,
        raisin_models::permissions::Operation::Update,
        raisin_models::permissions::Operation::Delete,
    ] {
        assert!(
            !can_perform(&other, op, &auth, &scope()),
            "{op:?} on another user's inbox"
        );
    }
    let mut own = other.clone();
    own.path = format!("{HOME}/inbox/m");
    assert!(can_perform(
        &own,
        raisin_models::permissions::Operation::Read,
        &auth,
        &scope()
    ));
    assert!(!can_create_at_path(
        &format!("{HOME}x/outbox/m"),
        "raisin:Message",
        &auth,
        &scope()
    ));
    assert!(can_create_at_path(
        &format!("{HOME}/outbox/m"),
        "raisin:Message",
        &auth,
        &scope()
    ));
}

#[test]
fn a_principal_is_moved_only_by_an_administrator() {
    let node = own_user_node();
    let auth = alice(stock_authenticated_user(), false);
    assert_eq!(
        principal_move_refused(&auth, &scope(), [&node]),
        Some(HOME.to_string())
    );
    assert_eq!(
        principal_move_refused(&alice(vec![], true), &scope(), [&node]),
        None
    );
    assert_eq!(
        principal_move_refused(&AuthContext::system(), &scope(), [&node]),
        None
    );
    let mut folder = node.clone();
    folder.node_type = "raisin:Folder".to_string();
    assert_eq!(principal_move_refused(&auth, &scope(), [&folder]), None);
}

#[test]
fn an_agent_s_rights_are_admin_only_in_any_workspace() {
    let content = PermissionScope::new("ai", "main");
    let editor = alice(
        vec![Permission::new(
            "**",
            vec![
                raisin_models::permissions::Operation::Create,
                raisin_models::permissions::Operation::Update,
            ],
        )],
        false,
    );
    let mut agent = own_user_node();
    agent.node_type = "raisin:Agent".to_string();
    agent.path = "/agents/helper".to_string();
    agent.workspace = Some("ai".to_string());
    let k = keys(&["anonymous", "execution_context", "groups", "roles"]);
    assert_eq!(forbidden_update_fields(&agent, &k, &editor, &content), k);
    assert_eq!(
        forbidden_create_fields("/agents/x", "raisin:Agent", &k, &editor, &content),
        k
    );
    // Its prompt and model stay the editor's.
    assert!(forbidden_update_fields(
        &agent,
        &keys(&["system_prompt", "model"]),
        &editor,
        &content
    )
    .is_empty());
    assert!(forbidden_update_fields(&agent, &k, &alice(vec![], true), &content).is_empty());

    // The configured agent of the ai-tools package, in `functions`.
    let functions = PermissionScope::new("functions", "main");
    agent.node_type = "raisin:AIAgent".to_string();
    agent.workspace = Some("functions".to_string());
    assert_eq!(forbidden_update_fields(&agent, &k, &editor, &functions), k);
    assert!(forbidden_update_fields(
        &agent,
        &keys(&["system_prompt"]),
        &editor,
        &PermissionScope::new("ai", "main")
    )
    .is_empty());
}

#[test]
fn a_subtype_of_an_agent_is_guarded_like_one() {
    let functions = PermissionScope::new("functions", "main");
    let editor = alice(
        vec![Permission::new(
            "**",
            vec![
                raisin_models::permissions::Operation::Create,
                raisin_models::permissions::Operation::Update,
            ],
        )],
        false,
    );
    let k = keys(&[
        "allow_anonymous",
        "anonymous",
        "execution_context",
        "groups",
        "roles",
    ]);
    let supertypes = vec!["raisin:AIAgent".to_string()];

    // A stored node of a type that extends raisin:AIAgent (stamped membership).
    let mut helper = own_user_node();
    helper.node_type = "acme:HelpdeskAgent".to_string();
    helper.path = "/agents/helpdesk".to_string();
    helper.workspace = Some("functions".to_string());
    helper.properties.insert(
        "$supertypes".to_string(),
        PropertyValue::Array(vec![s("raisin:AIAgent")]),
    );
    assert!(is_agent(&helper));
    assert_eq!(forbidden_update_fields(&helper, &k, &editor, &functions), k);
    assert!(forbidden_update_fields(
        &helper,
        &keys(&["system_prompt"]),
        &editor,
        &PermissionScope::new("ai", "main")
    )
    .is_empty());

    // Created as that subtype (the membership resolved from its type).
    assert_eq!(
        forbidden_create_fields_for(
            "/agents/x",
            "acme:HelpdeskAgent",
            &supertypes,
            &k,
            &editor,
            &functions
        ),
        k
    );
    // Turned into one.
    assert!(principal_type_change_refused(
        &editor,
        &functions,
        "/agents/x",
        ("raisin:Folder", &[]),
        ("acme:HelpdeskAgent", &supertypes)
    ));
    // Moved.
    assert!(principal_move_refused(&editor, &functions, [&helper]).is_some());

    // Not an agent: an ordinary node with a `roles` field (outside the
    // functions workspace, where every key is guarded).
    helper.properties.remove("$supertypes");
    assert!(!is_agent(&helper));
    assert!(forbidden_update_fields(
        &helper,
        &keys(&["roles"]),
        &editor,
        &PermissionScope::new("ai", "main")
    )
    .is_empty());
}

#[test]
fn a_function_s_privileges_are_guarded_by_type_in_every_workspace() {
    let editor = alice(
        vec![Permission::new(
            "**",
            vec![
                raisin_models::permissions::Operation::Create,
                raisin_models::permissions::Operation::Update,
            ],
        )],
        false,
    );
    let privileges = keys(&[
        "execution_context",
        "requiresAdmin",
        "network_policy",
        "secret_policy",
        "identity_policy",
        "email_policy",
        "resource_limits",
        "mcp_proxy",
    ]);
    // (In the functions workspace every key is guarded besides: see below.)
    for ws in ["ai", "content"] {
        let scope = PermissionScope::new(ws, "main");
        let mut f = own_user_node();
        f.node_type = "raisin:Function".to_string();
        f.path = "/lib/tool".to_string();
        f.workspace = Some(ws.to_string());
        assert_eq!(
            forbidden_update_fields(&f, &privileges, &editor, &scope),
            privileges
        );
        assert_eq!(
            forbidden_create_fields("/lib/x", "raisin:Function", &privileges, &editor, &scope),
            privileges
        );
        // A subtype is a function.
        let sub = vec!["raisin:Function".to_string()];
        assert_eq!(
            forbidden_create_fields_for("/lib/x", "acme:Tool", &sub, &privileges, &editor, &scope),
            privileges
        );
        // Its code selection is the editor's while it runs with the caller's rights...
        let code = keys(&["entry_file", "language", "title"]);
        assert!(forbidden_update_fields(&f, &code, &editor, &scope).is_empty());
        // ...and not once it runs as the system or may escalate.
        f.properties.insert("execution_context".into(), s("system"));
        assert_eq!(
            forbidden_update_fields(&f, &code, &editor, &scope),
            keys(&["entry_file", "language"])
        );
        f.properties.insert("execution_context".into(), s("user"));
        f.properties
            .insert("requiresAdmin".into(), PropertyValue::Boolean(true));
        assert_eq!(
            forbidden_update_fields(&f, &code, &editor, &scope),
            keys(&["entry_file", "language"])
        );
        // It still moves; another type's `execution_context` is ordinary.
        assert!(principal_move_refused(&editor, &scope, [&f]).is_none());
        f.node_type = "raisin:Folder".to_string();
        assert!(forbidden_update_fields(&f, &privileges, &editor, &scope).is_empty());
    }
    // An explicit field grant and an administrator still set them.
    let named = alice(
        vec![
            Permission::new("**", vec![raisin_models::permissions::Operation::Update])
                .with_fields(vec!["execution_context".to_string()]),
        ],
        false,
    );
    let scope = PermissionScope::new("functions", "main");
    let mut f = own_user_node();
    f.node_type = "raisin:Function".to_string();
    f.path = "/lib/tool".to_string();
    assert!(forbidden_update_fields(&f, &keys(&["execution_context"]), &named, &scope).is_empty());
    assert!(forbidden_update_fields(&f, &privileges, &alice(vec![], true), &scope).is_empty());
}

#[test]
fn the_functions_workspace_is_written_only_with_named_fields() {
    let scope = PermissionScope::new("functions", "main");
    let editor = alice(
        vec![Permission::new(
            "**",
            vec![
                raisin_models::permissions::Operation::Create,
                raisin_models::permissions::Operation::Update,
            ],
        )],
        false,
    );
    let k = keys(&["file", "title"]);
    // Code anywhere in the workspace (a shared `../` module included), a
    // trigger, a function's harmless fields: none is a wide grant's.
    for (path, node_type) in [
        ("/lib/shared/util.js", "raisin:Asset"),
        ("/lib/tool/index.js", "raisin:Asset"),
        ("/triggers/on-x", "raisin:Trigger"),
        ("/lib/tool", "raisin:Function"),
    ] {
        let mut n = own_user_node();
        n.node_type = node_type.to_string();
        n.path = path.to_string();
        assert_eq!(
            forbidden_update_fields(&n, &k, &editor, &scope),
            k,
            "{path}"
        );
        assert_eq!(
            forbidden_create_fields(path, node_type, &k, &editor, &scope),
            k,
            "{path}"
        );
        assert!(code_restructure_refused(&editor, &scope, path), "{path}");
    }
    // A grant naming the fields, an administrator and the system still write.
    let named = alice(
        vec![Permission::new(
            "/lib/**",
            vec![raisin_models::permissions::Operation::Update],
        )
        .with_fields(vec!["file".to_string(), "title".to_string()])],
        false,
    );
    let mut js = own_user_node();
    js.node_type = "raisin:Asset".to_string();
    js.path = "/lib/shared/util.js".to_string();
    assert!(forbidden_update_fields(&js, &k, &named, &scope).is_empty());
    let admin = alice(vec![], true);
    assert!(forbidden_update_fields(&js, &k, &admin, &scope).is_empty());
    assert!(!code_restructure_refused(
        &admin,
        &scope,
        "/lib/shared/util.js"
    ));
    assert!(!code_restructure_refused(
        &AuthContext::system(),
        &scope,
        "/lib/x"
    ));
    // Elsewhere a move is not a code move.
    assert!(!code_restructure_refused(
        &editor,
        &PermissionScope::new("content", "main"),
        "/x"
    ));
}

#[test]
fn a_node_is_not_turned_into_or_out_of_a_function_by_an_editor() {
    let scope = PermissionScope::new("content", "main");
    let editor = alice(
        vec![Permission::new(
            "**",
            vec![raisin_models::permissions::Operation::Update],
        )],
        false,
    );
    let sub = vec!["raisin:Function".to_string()];
    assert!(principal_type_change_refused(
        &editor,
        &scope,
        "/x",
        ("raisin:Folder", &[]),
        ("raisin:Function", &[])
    ));
    assert!(principal_type_change_refused(
        &editor,
        &scope,
        "/x",
        ("acme:Tool", &sub),
        ("raisin:Folder", &[])
    ));
    assert!(!principal_type_change_refused(
        &alice(vec![], true),
        &scope,
        "/x",
        ("raisin:Folder", &[]),
        ("raisin:Function", &[])
    ));
}

#[test]
fn any_type_change_in_the_functions_workspace_is_an_administrator_s() {
    let scope = PermissionScope::new("functions", "main");
    let editor = alice(
        vec![Permission::new(
            "**",
            vec![raisin_models::permissions::Operation::Update],
        )],
        false,
    );
    assert!(principal_type_change_refused(
        &editor,
        &scope,
        "/lib/x",
        ("raisin:Asset", &[]),
        ("raisin:Trigger", &[])
    ));
    assert!(!principal_type_change_refused(
        &alice(vec![], true),
        &scope,
        "/lib/x",
        ("raisin:Asset", &[]),
        ("raisin:Trigger", &[])
    ));
    // Elsewhere an ordinary type change stays the editor's.
    assert!(!principal_type_change_refused(
        &editor,
        &PermissionScope::new("content", "main"),
        "/x",
        ("raisin:Asset", &[]),
        ("raisin:Folder", &[])
    ));
}

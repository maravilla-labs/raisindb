use raisin_models::permissions::ResolvedPermissions;

use super::*;
use raisin_models::permissions::{Operation, Permission, PermissionScope};
use std::collections::HashMap;

fn make_auth(user_id: &str, permissions: Vec<Permission>) -> AuthContext {
    AuthContext::for_user(user_id).with_permissions(ResolvedPermissions {
        user_id: user_id.to_string(),
        email: None,
        direct_roles: vec![],
        group_roles: vec![],
        effective_roles: vec![],
        groups: vec![],
        permissions,
        is_system_admin: false,
        home: None,
        resolved_at: None,
    })
}

fn make_node(path: &str, node_type: &str) -> Node {
    Node {
        id: "test-id".to_string(),
        name: "test".to_string(),
        path: path.to_string(),
        node_type: node_type.to_string(),
        properties: HashMap::new(),
        ..Default::default()
    }
}

fn make_permission(path: &str, ops: Vec<Operation>) -> Permission {
    Permission::new(path, ops)
}

fn make_scope() -> PermissionScope {
    PermissionScope::new("content", "main")
}

#[test]
fn test_system_context_bypasses() {
    let auth = AuthContext::system();
    let node = make_node("/content/secret", "Secret");
    let scope = make_scope();

    let result = filter_node(node.clone(), &auth, &scope);
    assert!(result.is_some());
}

#[test]
fn test_no_permissions_denies() {
    let auth = AuthContext::for_user("user1");
    let node = make_node("/content/article", "Article");
    let scope = make_scope();

    let result = filter_node(node, &auth, &scope);
    assert!(result.is_none());
}

#[test]
fn test_matching_permission_allows() {
    let auth = make_auth(
        "user1",
        vec![make_permission("content/**", vec![Operation::Read])],
    );
    let node = make_node("/content/article", "Article");
    let scope = make_scope();

    let result = filter_node(node, &auth, &scope);
    assert!(result.is_some());
}

#[test]
fn test_no_matching_permission_denies() {
    let auth = make_auth(
        "user1",
        vec![make_permission("users/**", vec![Operation::Read])],
    );
    let node = make_node("/content/article", "Article");
    let scope = make_scope();

    let result = filter_node(node, &auth, &scope);
    assert!(result.is_none());
}

#[test]
fn test_wrong_operation_denies() {
    let auth = make_auth(
        "user1",
        vec![make_permission("content/**", vec![Operation::Update])],
    );
    let node = make_node("/content/article", "Article");
    let scope = make_scope();

    let result = filter_node(node, &auth, &scope);
    assert!(result.is_none());
}

// === Scope-based tests ===

#[test]
fn test_workspace_scope_restriction() {
    let auth = make_auth(
        "user1",
        vec![Permission::new("**", vec![Operation::Read]).with_workspace("marketing")],
    );
    let node = make_node("/articles/news", "Article");

    let scope_content = PermissionScope::new("content", "main");
    assert!(filter_node(node.clone(), &auth, &scope_content).is_none());

    let scope_marketing = PermissionScope::new("marketing", "main");
    assert!(filter_node(node.clone(), &auth, &scope_marketing).is_some());
}

#[test]
fn test_branch_pattern_restriction() {
    let auth = make_auth(
        "user1",
        vec![Permission::new("**", vec![Operation::Read]).with_branch_pattern("features/*")],
    );
    let node = make_node("/articles/news", "Article");

    let scope_main = PermissionScope::new("content", "main");
    assert!(filter_node(node.clone(), &auth, &scope_main).is_none());

    let scope_feature = PermissionScope::new("content", "features/auth");
    assert!(filter_node(node.clone(), &auth, &scope_feature).is_some());
}

#[test]
fn test_combined_scope_restriction() {
    let auth = make_auth(
        "user1",
        vec![Permission::new("**", vec![Operation::Read])
            .with_workspace("content")
            .with_branch_pattern("main")],
    );
    let node = make_node("/articles/news", "Article");

    let scope_match = PermissionScope::new("content", "main");
    assert!(filter_node(node.clone(), &auth, &scope_match).is_some());

    let scope_wrong_ws = PermissionScope::new("media", "main");
    assert!(filter_node(node.clone(), &auth, &scope_wrong_ws).is_none());

    let scope_wrong_branch = PermissionScope::new("content", "develop");
    assert!(filter_node(node.clone(), &auth, &scope_wrong_branch).is_none());
}

#[test]
fn test_no_scope_restriction_matches_all() {
    let auth = make_auth("user1", vec![Permission::new("**", vec![Operation::Read])]);
    let node = make_node("/articles/news", "Article");

    let scope1 = PermissionScope::new("content", "main");
    let scope2 = PermissionScope::new("marketing", "features/test");
    let scope3 = PermissionScope::new("any", "any");

    assert!(filter_node(node.clone(), &auth, &scope1).is_some());
    assert!(filter_node(node.clone(), &auth, &scope2).is_some());
    assert!(filter_node(node.clone(), &auth, &scope3).is_some());
}

// === auth.user_key ===

#[test]
fn test_user_key_condition_matches_the_keyed_home_only() {
    let key = "u_0123456789abcdefABCDEF";
    let cond = "node.owner_key == auth.user_key";
    let mut auth = make_auth(
        "user1",
        vec![Permission::new("content/**", vec![Operation::Read]).with_condition(cond)],
    );
    auth.resolved_home = Some(format!("/users/internal/{key}"));
    let scope = make_scope();

    let mut mine = make_node("/content/a", "Article");
    mine.properties.insert(
        "owner_key".to_string(),
        raisin_models::nodes::properties::PropertyValue::String(key.to_string()),
    );
    assert!(filter_node(mine.clone(), &auth, &scope).is_some());

    let mut other = make_node("/content/b", "Article");
    other.properties.insert(
        "owner_key".to_string(),
        raisin_models::nodes::properties::PropertyValue::String(
            "u_ZZZZZZZZZZZZZZZZZZZZZZ".to_string(),
        ),
    );
    assert!(filter_node(other, &auth, &scope).is_none());

    // A legacy (email slug) home has no key: auth.user_key is null, never a match.
    let mut legacy = make_auth(
        "user1",
        vec![Permission::new("content/**", vec![Operation::Read]).with_condition(cond)],
    );
    legacy.resolved_home = Some("/users/internal/alice-at-x-com".to_string());
    assert!(filter_node(mine, &legacy, &scope).is_none());
}

// === Stewardship context tests ===

#[test]
fn test_stewardship_context_in_rel_condition() {
    let mut auth = make_auth(
        "steward1",
        vec![Permission::new("content/**", vec![Operation::Read])
            .with_condition("node.owner_id == auth.acting_as_ward")],
    );

    auth.acting_as_ward = Some("ward123".to_string());
    auth.active_stewardship_source = Some("guardian_of".to_string());

    let scope = make_scope();

    let mut node_owned_by_ward = make_node("/content/article", "Article");
    node_owned_by_ward.owner_id = Some("ward123".to_string());
    assert!(filter_node(node_owned_by_ward, &auth, &scope).is_some());

    let mut node_owned_by_other = make_node("/content/article", "Article");
    node_owned_by_other.owner_id = Some("other_user".to_string());
    assert!(filter_node(node_owned_by_other, &auth, &scope).is_none());
}

#[test]
fn test_stewardship_or_owner_condition() {
    let mut auth = make_auth(
        "user1",
        vec![
            Permission::new("content/**", vec![Operation::Read]).with_condition(
                "node.owner_id == auth.local_user_id || node.owner_id == auth.acting_as_ward",
            ),
        ],
    );

    auth.local_user_id = Some("user1".to_string());
    auth.acting_as_ward = Some("ward456".to_string());

    let scope = make_scope();

    let mut own_node = make_node("/content/article1", "Article");
    own_node.owner_id = Some("user1".to_string());
    assert!(filter_node(own_node, &auth, &scope).is_some());

    let mut ward_node = make_node("/content/article2", "Article");
    ward_node.owner_id = Some("ward456".to_string());
    assert!(filter_node(ward_node, &auth, &scope).is_some());

    let mut other_node = make_node("/content/article3", "Article");
    other_node.owner_id = Some("other_user".to_string());
    assert!(filter_node(other_node, &auth, &scope).is_none());
}

#[test]
fn test_no_stewardship_context_is_null() {
    let auth = make_auth(
        "user1",
        vec![Permission::new("content/**", vec![Operation::Read])
            .with_condition("auth.acting_as_ward == null")],
    );

    let scope = make_scope();
    let node = make_node("/content/article", "Article");

    assert!(filter_node(node, &auth, &scope).is_some());
}

#[test]
fn test_active_stewardship_source_in_condition() {
    let mut auth = make_auth(
        "steward1",
        vec![Permission::new("content/**", vec![Operation::Read])
            .with_condition("auth.active_stewardship_source == 'guardian_of'")],
    );

    auth.acting_as_ward = Some("ward789".to_string());
    auth.active_stewardship_source = Some("guardian_of".to_string());

    let scope = make_scope();
    let node = make_node("/content/article", "Article");

    assert!(filter_node(node, &auth, &scope).is_some());
}

// === Graph (RELATES) RLS tests — async path ===

/// Mock resolver that records the path query it received and returns a fixed
/// answer. Lets us assert RELATES conditions are routed to the resolver and that
/// allow/deny follows its verdict.
struct MockResolver {
    answer: bool,
}

#[async_trait::async_trait]
impl raisin_rel::eval::RelationResolver for MockResolver {
    async fn has_path(
        &self,
        _source_id: &str,
        _target_id: &str,
        _relation_types: &[String],
        _min_depth: u32,
        _max_depth: u32,
        _direction: raisin_rel::RelDirection,
    ) -> Result<bool, raisin_rel::EvalError> {
        Ok(self.answer)
    }
}

fn relates_auth() -> AuthContext {
    make_auth(
        "guardian1",
        vec![Permission::new("content/**", vec![Operation::Read])
            .with_condition("node.created_by RELATES auth.local_user_id VIA 'PARENT_OF'")],
    )
    .with_local_user_id("guardian1")
}

fn child_node() -> Node {
    let mut n = make_node("/content/child", "Article");
    n.created_by = Some("child-user".to_string());
    n
}

#[test]
fn test_uses_graph_rls_detection() {
    // A RELATES condition is detected (hot-path guard picks the async lane).
    assert!(relates_auth().uses_graph_rls());

    // A plain condition is not.
    let plain = make_auth(
        "user1",
        vec![Permission::new("content/**", vec![Operation::Read])
            .with_condition("node.owner_id == auth.local_user_id")],
    );
    assert!(!plain.uses_graph_rls());

    // No conditions at all → not graph RLS.
    let none = make_auth(
        "user1",
        vec![make_permission("content/**", vec![Operation::Read])],
    );
    assert!(!none.uses_graph_rls());
}

#[tokio::test]
async fn test_relates_allows_when_path_exists() {
    let auth = relates_auth();
    let resolver = MockResolver { answer: true };
    let result = filter_node_async(child_node(), &auth, &make_scope(), Some(&resolver)).await;
    assert!(result.is_some(), "guardian with PARENT_OF path should read");
}

#[tokio::test]
async fn test_relates_denies_when_no_path() {
    let auth = relates_auth();
    let resolver = MockResolver { answer: false };
    let result = filter_node_async(child_node(), &auth, &make_scope(), Some(&resolver)).await;
    assert!(result.is_none(), "no PARENT_OF path should deny");
}

#[tokio::test]
async fn test_relates_fails_closed_without_resolver() {
    // Without a resolver the async path falls back to sync evaluation, which
    // cannot evaluate RELATES and therefore denies (fail-closed).
    let auth = relates_auth();
    let result = filter_node_async(child_node(), &auth, &make_scope(), None).await;
    assert!(
        result.is_none(),
        "RELATES must fail closed with no resolver"
    );
}

#[tokio::test]
async fn test_can_perform_async_relates_allow_deny() {
    let auth = relates_auth();
    let node = child_node();
    let scope = make_scope();

    let allow = MockResolver { answer: true };
    assert!(can_perform_async(&node, Operation::Read, &auth, &scope, Some(&allow)).await);

    let deny = MockResolver { answer: false };
    assert!(!can_perform_async(&node, Operation::Read, &auth, &scope, Some(&deny)).await);
}

#[tokio::test]
async fn test_async_non_relates_condition_still_works() {
    // A plain (non-graph) condition must still evaluate correctly on the async
    // path even when a resolver is present.
    let mut auth = make_auth(
        "user1",
        vec![Permission::new("content/**", vec![Operation::Read])
            .with_condition("node.owner_id == auth.local_user_id")],
    );
    auth.local_user_id = Some("user1".to_string());
    let resolver = MockResolver { answer: false };

    let mut own = make_node("/content/a", "Article");
    own.owner_id = Some("user1".to_string());
    assert!(
        filter_node_async(own, &auth, &make_scope(), Some(&resolver))
            .await
            .is_some()
    );

    let mut other = make_node("/content/b", "Article");
    other.owner_id = Some("someone-else".to_string());
    assert!(
        filter_node_async(other, &auth, &make_scope(), Some(&resolver))
            .await
            .is_none()
    );
}

// ── Grants are ADDITIVE ─────────────────────────────────────────────────────
//
// The bug these pin: reads resolved the single most SPECIFIC matching
// permission and denied when that one's condition failed, while creates
// already unioned across every match. So a narrow conditional grant HID rows a
// broad unconditional grant allowed — measured live, an administrator with
// `/users/** read` saw exactly one user (themselves), because
// `authenticated_user` grants `raisin:User` with `node.id == auth.local_user_id`
// and that rule was more specific. Every listing that offers people was empty
// but one, while a direct read of the same node succeeded.

/// A conditional grant that does NOT match must not veto a broad one that does.
#[test]
fn a_failing_condition_does_not_hide_what_another_grant_allows() {
    let mut narrow = make_permission("/users/**", vec![Operation::Read]);
    narrow.node_types = Some(vec!["raisin:User".to_string()]);
    narrow.condition = Some("node.id == 'somebody-else'".to_string());
    let broad = make_permission("/**", vec![Operation::Read]);

    let auth = make_auth("admin", vec![narrow, broad]);
    let node = make_node("/users/internal/alice", "raisin:User");

    assert!(
        filter_node(node, &auth, &make_scope()).is_some(),
        "the unconditional grant still allows the read"
    );
}

/// …and with no other grant, the condition still decides.
#[test]
fn a_failing_condition_alone_still_denies() {
    let mut narrow = make_permission("/users/**", vec![Operation::Read]);
    narrow.condition = Some("node.id == 'somebody-else'".to_string());

    let auth = make_auth("admin", vec![narrow]);
    let node = make_node("/users/internal/alice", "raisin:User");

    assert!(filter_node(node, &auth, &make_scope()).is_none());
}

/// The same union applies to a write check, not only to reads.
#[test]
fn can_perform_unions_across_grants_too() {
    let mut narrow = make_permission("/users/**", vec![Operation::Update]);
    narrow.condition = Some("node.id == 'somebody-else'".to_string());
    let broad = make_permission("/**", vec![Operation::Update]);

    let auth = make_auth("admin", vec![narrow, broad]);
    let node = make_node("/users/internal/alice", "raisin:User");

    assert!(can_perform(&node, Operation::Update, &auth, &make_scope()));
}

/// A SATISFIED condition on the most specific grant still wins, so field
/// filtering keeps applying the narrowest rule that actually granted access.
#[test]
fn the_most_specific_satisfied_grant_is_the_one_that_applies() {
    let mut narrow = make_permission("/users/**", vec![Operation::Read]);
    narrow.condition = Some("node.node_type == 'raisin:User'".to_string());
    narrow.except_fields = Some(vec!["email".to_string()]);
    let broad = make_permission("/**", vec![Operation::Read]);

    let auth = make_auth("admin", vec![narrow, broad]);
    let mut node = make_node("/users/internal/alice", "raisin:User");
    node.properties.insert(
        "email".to_string(),
        raisin_models::nodes::properties::PropertyValue::String("a@b.c".to_string()),
    );

    let filtered = filter_node(node, &auth, &make_scope()).expect("allowed");
    assert!(
        !filtered.properties.contains_key("email"),
        "the narrow grant's field filter must be the one applied"
    );
}

// ---------------------------------------------------------------------------
// Visitor sessions (anonymous chat homes)
// ---------------------------------------------------------------------------

mod visitor_sessions {
    use super::*;

    const WS: &str = "raisin:access_control";
    const HOME_A: &str = "/visitors/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HOME_B: &str = "/visitors/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn scope() -> PermissionScope {
        PermissionScope::new(WS, "main")
    }

    /// The anonymous role of a CARELESS site: read on the whole
    /// access-control workspace. The visitor rule must hold regardless.
    fn anonymous_with_broad_read(home: Option<&str>) -> AuthContext {
        let broad =
            make_permission("**", vec![Operation::Read, Operation::Create]).with_workspace(WS);
        let ctx = AuthContext::anonymous_user("anon-node")
            .with_permissions(ResolvedPermissions::anonymous(vec![broad]));
        match home {
            Some(h) => ctx.with_visitor_home(h),
            None => ctx,
        }
    }

    fn chat(home: &str) -> Node {
        make_node(
            &format!("{home}/inbox/chats/vchat-1/msg-1"),
            "raisin:Message",
        )
    }

    #[test]
    fn a_session_reads_its_own_conversation() {
        let a = anonymous_with_broad_read(Some(HOME_A));
        assert!(filter_node(chat(HOME_A), &a, &scope()).is_some());
        assert!(can_perform(&chat(HOME_A), Operation::Read, &a, &scope()));
    }

    #[test]
    fn two_sessions_cannot_see_each_others_homes_or_conversations() {
        let a = anonymous_with_broad_read(Some(HOME_A));
        let b = anonymous_with_broad_read(Some(HOME_B));
        assert!(filter_node(chat(HOME_B), &a, &scope()).is_none());
        assert!(filter_node(chat(HOME_A), &b, &scope()).is_none());
        let home_b = make_node(HOME_B, "raisin:VisitorSession");
        assert!(filter_node(home_b, &a, &scope()).is_none());
    }

    #[test]
    fn an_unbound_anonymous_caller_sees_no_visitor_home() {
        let anon = anonymous_with_broad_read(None);
        assert!(filter_node(chat(HOME_A), &anon, &scope()).is_none());
        let root = make_node("/visitors", "raisin:AclFolder");
        assert!(filter_node(root, &anon, &scope()).is_none());
    }

    /// A logged-in user whose role reads the whole workspace still cannot
    /// read a visitor's conversation.
    #[test]
    fn a_user_with_a_broad_grant_cannot_read_a_visitor_home() {
        let broad = make_permission("**", vec![Operation::Read]).with_workspace(WS);
        let user = make_auth("alice", vec![broad]);
        assert!(filter_node(chat(HOME_A), &user, &scope()).is_none());
    }

    #[test]
    fn a_session_cannot_write_its_home_directly() {
        let a = anonymous_with_broad_read(Some(HOME_A));
        let outbox = format!("{HOME_A}/outbox/msg-1");
        assert!(!can_create_at_path(&outbox, "raisin:Message", &a, &scope()));
        assert!(!can_perform(&chat(HOME_A), Operation::Update, &a, &scope()));
        assert!(!can_perform(&chat(HOME_A), Operation::Delete, &a, &scope()));
    }

    #[test]
    fn the_system_and_admins_see_every_visitor_home() {
        assert!(filter_node(chat(HOME_A), &AuthContext::system(), &scope()).is_some());
        let mut admin = ResolvedPermissions::empty("admin");
        admin.is_system_admin = true;
        let admin = AuthContext::for_user("admin").with_permissions(admin);
        assert!(filter_node(chat(HOME_A), &admin, &scope()).is_some());
    }

    #[test]
    fn the_same_path_in_another_workspace_is_not_the_visitor_zone() {
        let a = anonymous_with_broad_read(Some(HOME_A));
        let content = PermissionScope::new("content", "main");
        // No grant in `content` → the ordinary rules deny, not the zone.
        assert!(filter_node(chat(HOME_B), &a, &content).is_none());
    }

    #[tokio::test]
    async fn the_async_paths_apply_the_same_rule() {
        let a = anonymous_with_broad_read(Some(HOME_A));
        assert!(filter_node_async(chat(HOME_A), &a, &scope(), None)
            .await
            .is_some());
        assert!(filter_node_async(chat(HOME_B), &a, &scope(), None)
            .await
            .is_none());
        assert!(!can_perform_async(&chat(HOME_B), Operation::Read, &a, &scope(), None).await);
        assert!(
            !can_create_at_path_async(
                &format!("{HOME_A}/outbox/m"),
                "raisin:Message",
                &a,
                &scope(),
                None
            )
            .await
        );
    }
}

// ── field limits on writes (rls_filter::fields) ─────────────────────────────

use raisin_models::nodes::properties::PropertyValue;

fn props(pairs: &[(&str, &str)]) -> HashMap<String, PropertyValue> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), PropertyValue::String(v.to_string())))
        .collect()
}

fn work_order(crew: &[&str]) -> Node {
    let mut n = make_node("/content/wo-1", "ba:WorkOrder");
    n.properties = props(&[("status", "dispatched"), ("price", "100"), ("notes", "")]);
    n.properties.insert(
        "crew_tags".to_string(),
        PropertyValue::Array(
            crew.iter()
                .map(|c| PropertyValue::String(c.to_string()))
                .collect(),
        ),
    );
    n
}

fn technician(groups: &[&str], permissions: Vec<Permission>) -> AuthContext {
    let mut auth = make_auth("tech", permissions);
    auth.groups = groups.iter().map(|g| g.to_string()).collect();
    auth
}

fn field_update(fields: &[&str]) -> Permission {
    Permission::new("content/**", vec![Operation::Read, Operation::Update])
        .with_node_types(vec!["ba:WorkOrder".to_string()])
        .with_fields(fields.iter().map(|f| f.to_string()).collect())
        .with_condition("node.crew_tags.containsAny(auth.groups)")
}

#[test]
fn changed_keys_are_added_removed_and_changed_never_reserved() {
    let before = props(&[("a", "1"), ("b", "2"), ("c", "3"), ("$supertypes", "x")]);
    let after = props(&[
        ("a", "1"),
        ("b", "changed"),
        ("d", "new"),
        ("$supertypes", "y"),
    ]);
    assert_eq!(changed_property_keys(&before, &after), vec!["b", "c", "d"]);
    assert!(changed_property_keys(&before, &before).is_empty());
}

#[test]
fn update_may_change_the_listed_fields() {
    let auth = technician(&["/employees/a"], vec![field_update(&["status", "notes"])]);
    let node = work_order(&["/employees/a"]);
    let keys = vec!["notes".to_string(), "status".to_string()];
    assert!(forbidden_update_fields(&node, &keys, &auth, &make_scope()).is_empty());
}

#[test]
fn update_refuses_a_key_no_grant_covers() {
    let auth = technician(&["/employees/a"], vec![field_update(&["status", "notes"])]);
    let node = work_order(&["/employees/a"]);
    let keys = vec!["price".to_string(), "status".to_string()];
    assert_eq!(
        forbidden_update_fields(&node, &keys, &auth, &make_scope()),
        vec!["price"]
    );
}

#[test]
fn update_grant_whose_condition_fails_covers_nothing() {
    // not on the crew: the grant does not apply, every changed key is refused
    let auth = technician(&["/employees/z"], vec![field_update(&["status"])]);
    let node = work_order(&["/employees/a"]);
    let keys = vec!["status".to_string()];
    assert_eq!(
        forbidden_update_fields(&node, &keys, &auth, &make_scope()),
        vec!["status"]
    );
    assert!(!can_perform(&node, Operation::Update, &auth, &make_scope()));
}

#[test]
fn two_grants_combine_their_fields() {
    let notes_only = Permission::new("content/**", vec![Operation::Update])
        .with_fields(vec!["notes".to_string()]);
    let all_but_price = Permission::new("content/**", vec![Operation::Update])
        .with_except_fields(vec!["price".to_string()]);
    let node = work_order(&["/employees/a"]);
    let keys = vec![
        "notes".to_string(),
        "status".to_string(),
        "price".to_string(),
    ];
    let auth = technician(&[], vec![notes_only.clone(), all_but_price]);
    assert_eq!(
        forbidden_update_fields(&node, &keys, &auth, &make_scope()),
        vec!["price"]
    );
    let auth = technician(&[], vec![notes_only]);
    assert_eq!(
        forbidden_update_fields(&node, &keys, &auth, &make_scope()),
        vec!["status", "price"]
    );
}

#[test]
fn a_grant_without_field_lists_covers_every_field() {
    let open = Permission::new("content/**", vec![Operation::Update]);
    let narrow = Permission::new("content/**", vec![Operation::Update])
        .with_fields(vec!["notes".to_string()]);
    let auth = technician(&[], vec![narrow, open]);
    let node = work_order(&[]);
    let keys = vec!["price".to_string(), "anything".to_string()];
    assert!(forbidden_update_fields(&node, &keys, &auth, &make_scope()).is_empty());
}

#[test]
fn read_only_field_grants_do_not_cover_writes() {
    // a read grant's field list says nothing about writes; the update grant decides
    let read =
        Permission::new("content/**", vec![Operation::Read]).with_fields(vec!["price".to_string()]);
    let update = Permission::new("content/**", vec![Operation::Update])
        .with_fields(vec!["notes".to_string()]);
    let auth = technician(&[], vec![read, update]);
    let node = work_order(&[]);
    assert_eq!(
        forbidden_update_fields(&node, &["price".to_string()], &auth, &make_scope()),
        vec!["price"]
    );
}

#[test]
fn system_and_system_admin_are_unaffected() {
    let node = work_order(&[]);
    let keys = vec!["price".to_string()];
    assert!(
        forbidden_update_fields(&node, &keys, &AuthContext::system(), &make_scope()).is_empty()
    );
    let admin = AuthContext::for_user("admin").with_permissions(ResolvedPermissions {
        user_id: "admin".to_string(),
        email: None,
        direct_roles: vec![],
        group_roles: vec![],
        effective_roles: vec![],
        groups: vec![],
        permissions: vec![],
        is_system_admin: true,
        home: None,
        resolved_at: None,
    });
    assert!(forbidden_update_fields(&node, &keys, &admin, &make_scope()).is_empty());
    assert!(forbidden_create_fields(
        "/content/x",
        "T",
        &keys,
        &AuthContext::system(),
        &make_scope()
    )
    .is_empty());
}

#[test]
fn create_may_set_only_the_covered_fields() {
    let create = Permission::new("content/**", vec![Operation::Create])
        .with_node_types(vec!["T".to_string()])
        .with_except_fields(vec!["price".to_string()]);
    let auth = technician(&[], vec![create]);
    let keys = vec!["notes".to_string(), "price".to_string()];
    assert_eq!(
        forbidden_create_fields("/content/x", "T", &keys, &auth, &make_scope()),
        vec!["price"]
    );
    // an open create grant beside it covers everything
    let open = Permission::new("content/**", vec![Operation::Create]);
    let narrow = Permission::new("content/**", vec![Operation::Create])
        .with_fields(vec!["notes".to_string()]);
    let auth = technician(&[], vec![narrow, open]);
    assert!(forbidden_create_fields("/content/x", "T", &keys, &auth, &make_scope()).is_empty());
}

#[test]
fn contains_any_condition_scopes_reads_by_crew() {
    let read = Permission::new("content/**", vec![Operation::Read])
        .with_condition("node.crew_tags.containsAny(auth.groups)");
    let mine = technician(&["ba_technicians", "/employees/a"], vec![read.clone()]);
    let other = technician(&["ba_technicians", "/employees/z"], vec![read.clone()]);
    let nobody = technician(&[], vec![read]);
    let node = work_order(&["/employees/a", "/employees/b"]);
    assert!(filter_node(node.clone(), &mine, &make_scope()).is_some());
    assert!(filter_node(node.clone(), &other, &make_scope()).is_none());
    assert!(filter_node(node.clone(), &nobody, &make_scope()).is_none());
    // a node without crew_tags is nobody's
    let mut untagged = node;
    untagged.properties.remove("crew_tags");
    assert!(filter_node(untagged, &mine, &make_scope()).is_none());
}

#[test]
fn a_property_path_names_the_literal_key_and_the_walked_field() {
    let k = |p: &str| property_path_write_keys(p);
    assert_eq!(k("status"), vec!["status"]);
    assert_eq!(k("status.x"), vec!["status", "status.x"]);
    assert_eq!(k("status/../price"), vec!["status/", "status/../price"]);
    assert_eq!(k(".price"), vec![".price", "price"]);
    assert_eq!(k("..price.x"), vec!["..price.x", "price"]);
    assert_eq!(k("items[0].title"), vec!["items", "items[0].title"]);
    assert_eq!(k(""), vec![""]);
    assert_eq!(k("."), vec!["."]);
    assert_eq!(
        k("$mixins"),
        vec!["$mixins"],
        "a named reserved key is judged"
    );
}

#[test]
fn a_property_path_write_is_judged_under_every_interpretation() {
    // the technician may update `status` (and `notes`), never `price`
    let node = work_order(&["/employees/a"]);
    let auth = technician(&["/employees/a"], vec![field_update(&["status", "notes"])]);
    let refused = |p: &str| {
        forbidden_update_fields(&node, &property_path_write_keys(p), &auth, &make_scope())
    };
    // allowed: the plain key
    assert!(refused("status").is_empty());
    assert!(refused("notes").is_empty());
    // forbidden top-level key, however it is spelled
    for p in [
        "price",
        ".price",
        "..price",
        "price.x",
        "price/x",
        "/price",
        "price[0]",
        "status/../price",
        "status.x/../../price",
        "",
        ".",
        "/",
        "$mixins",
    ] {
        assert!(!refused(p).is_empty(), "{p:?} must be refused");
    }
    // an allowed top-level key with a path behind it is a key of its own to a backend
    // that stores the path literally: refused under field lists
    for p in [
        "status.x",
        "status/x",
        "status..x",
        ".status",
        "status/../status",
    ] {
        assert!(!refused(p).is_empty(), "{p:?} must be refused");
    }
    // a grant without field lists covers every spelling
    let open = technician(
        &["/employees/a"],
        vec![Permission::new(
            "content/**",
            vec![Operation::Read, Operation::Update],
        )],
    );
    for p in ["status.x", "price", ".price", ""] {
        assert!(
            forbidden_update_fields(&node, &property_path_write_keys(p), &open, &make_scope())
                .is_empty(),
            "{p:?}"
        );
    }
}

#[test]
fn reserved_keys_are_judged_except_the_server_stamped_ones() {
    let before = props(&[
        ("a", "1"),
        ("$legacy", "x"),
        ("$mixins", "m"),
        ("$supertypes", "s"),
    ]);
    // the membership sets are restamped by the engine: never judged
    let after = props(&[
        ("a", "1"),
        ("$legacy", "x"),
        ("$mixins", "other"),
        ("$supertypes", "other"),
    ]);
    assert!(changed_property_keys(&before, &after).is_empty());
    // any other `$` key: added, changed, removed
    let added = props(&[
        ("a", "1"),
        ("$legacy", "x"),
        ("$new", "1"),
        ("$mixins", "m"),
        ("$supertypes", "s"),
    ]);
    assert_eq!(changed_property_keys(&before, &added), vec!["$new"]);
    let changed = props(&[
        ("a", "1"),
        ("$legacy", "y"),
        ("$mixins", "m"),
        ("$supertypes", "s"),
    ]);
    assert_eq!(changed_property_keys(&before, &changed), vec!["$legacy"]);
    let removed = props(&[("a", "1"), ("$mixins", "m"), ("$supertypes", "s")]);
    assert_eq!(changed_property_keys(&before, &removed), vec!["$legacy"]);
    assert_eq!(set_property_keys(&added), vec!["$legacy", "$new", "a"]);
    // and a field-limited grant does not cover them
    let node = work_order(&["/employees/a"]);
    let auth = technician(&["/employees/a"], vec![field_update(&["status"])]);
    assert_eq!(
        forbidden_update_fields(&node, &["$legacy".to_string()], &auth, &make_scope()),
        vec!["$legacy"]
    );
    assert!(forbidden_update_fields(
        &node,
        &["$legacy".to_string()],
        &AuthContext::system(),
        &make_scope()
    )
    .is_empty());
}

/// What `UPDATE ws SET properties = properties || $1::jsonb` hands the write
/// path for a stored bag: every value rendered to JSON and read back with
/// `PropertyValue::from_json`.
fn sql_round_trip(stored: &HashMap<String, PropertyValue>) -> HashMap<String, PropertyValue> {
    stored
        .iter()
        .map(|(k, v)| {
            let json = serde_json::to_value(v).expect("render");
            (k.clone(), PropertyValue::from_json(&json))
        })
        .collect()
}

/// A stored bag as the typed deserializer (node API, functions) writes it.
fn stored_bag() -> HashMap<String, PropertyValue> {
    let date: PropertyValue =
        serde_json::from_value(serde_json::json!("2026-12-04T07:00:00Z")).expect("date");
    assert!(matches!(date, PropertyValue::Date(_)), "stored as Date");
    HashMap::from([
        ("scheduled_at".to_string(), date),
        ("parts_short".to_string(), PropertyValue::Vector(vec![])),
        ("weights".to_string(), PropertyValue::Vector(vec![0.5, 2.0])),
        ("qty".to_string(), PropertyValue::Float(1.0)),
        ("count".to_string(), PropertyValue::Integer(3)),
        (
            "notes".to_string(),
            PropertyValue::String("a note".to_string()),
        ),
        ("cleared".to_string(), PropertyValue::Null),
    ])
}

#[test]
fn the_same_value_in_another_representation_is_not_a_change() {
    let stored = stored_bag();
    let echoed = sql_round_trip(&stored);
    // the SQL path really does change the representations
    assert!(matches!(echoed["scheduled_at"], PropertyValue::String(_)));
    assert!(matches!(echoed["parts_short"], PropertyValue::Array(_)));
    assert_ne!(stored["scheduled_at"], echoed["scheduled_at"]);
    // but nothing changed
    assert!(changed_property_keys(&stored, &echoed).is_empty());
    // and those keys are the ones held in another representation
    assert_eq!(
        representation_only_keys(&stored, &echoed),
        vec!["parts_short", "scheduled_at", "weights"]
    );
    assert!(representation_only_keys(&stored, &stored).is_empty());
    // one-sided: the STORED value is the reference. Writing the typed forms over
    // the stored round-tripped ones (Date over String, Vector over Array) is a change.
    assert_eq!(
        changed_property_keys(&echoed, &stored),
        vec!["parts_short", "scheduled_at", "weights"]
    );
    // the stored Date echoed as a string in any spelling of the same instant
    for spelling in [
        "2026-12-04T07:00:00Z",
        "2026-12-04T07:00:00+00:00",
        "2026-12-04T08:00:00+01:00",
    ] {
        let mut other = echoed.clone();
        other.insert(
            "scheduled_at".to_string(),
            PropertyValue::String(spelling.to_string()),
        );
        assert!(
            changed_property_keys(&stored, &other).is_empty(),
            "{spelling}"
        );
    }
    // a String stored, the same instant written as a Date: a type change, a change
    let as_string = HashMap::from([(
        "at".to_string(),
        PropertyValue::String("2026-12-04T07:00:00Z".to_string()),
    )]);
    let as_date = HashMap::from([("at".to_string(), stored["scheduled_at"].clone())]);
    assert_eq!(changed_property_keys(&as_string, &as_date), vec!["at"]);
    // and two STRINGS are compared as text: respelling one is a change
    let respelled = HashMap::from([(
        "at".to_string(),
        PropertyValue::String("2026-12-04T07:00:00+00:00".to_string()),
    )]);
    assert_eq!(changed_property_keys(&as_string, &respelled), vec!["at"]);
    // a field-limited write together with the echo: only the field it changes
    let mut patch = echoed.clone();
    patch.insert(
        "notes".to_string(),
        PropertyValue::String("changed".to_string()),
    );
    assert_eq!(changed_property_keys(&stored, &patch), vec!["notes"]);
}

#[test]
fn a_real_change_is_still_a_change_whatever_its_representation() {
    let stored = stored_bag();
    let echoed = sql_round_trip(&stored);
    let with = |k: &str, v: PropertyValue| {
        let mut m = echoed.clone();
        m.insert(k.to_string(), v);
        m
    };
    let s = |v: &str| PropertyValue::String(v.to_string());
    for (key, value) in [
        // another instant, as a string and as a Date
        ("scheduled_at", s("2026-12-05T07:00:00Z")),
        (
            "scheduled_at",
            serde_json::from_value(serde_json::json!("2026-12-04T07:00:01Z")).unwrap(),
        ),
        // the date replaced by text, by null
        ("scheduled_at", s("tomorrow")),
        ("scheduled_at", PropertyValue::Null),
        // the empty list given an element, replaced by null or an empty object
        ("parts_short", PropertyValue::Array(vec![s("x")])),
        ("parts_short", PropertyValue::Null),
        ("parts_short", PropertyValue::Object(HashMap::new())),
        // a list with another element
        (
            "weights",
            PropertyValue::Array(vec![PropertyValue::Float(0.5), PropertyValue::Float(3.0)]),
        ),
        // a number to another number, a float to an integer of the same size, to a string
        ("qty", PropertyValue::Float(2.0)),
        ("qty", PropertyValue::Integer(1)),
        ("count", PropertyValue::Float(3.5)),
        ("count", s("3")),
        // text to null, null to text
        ("notes", PropertyValue::Null),
        ("cleared", s("")),
    ] {
        assert_eq!(
            changed_property_keys(&stored, &with(key, value.clone())),
            vec![key.to_string()],
            "{key} = {value:?} must count as a change"
        );
    }
    // a key added, even as null, and a key removed
    assert_eq!(
        changed_property_keys(&stored, &with("new_key", PropertyValue::Null)),
        vec!["new_key"]
    );
    let mut removed = echoed.clone();
    removed.remove("parts_short");
    assert_eq!(
        changed_property_keys(&stored, &removed),
        vec!["parts_short"]
    );
}

#[test]
fn a_field_limited_technician_may_echo_a_stamped_work_order() {
    // The regression: the field app's `properties || {notes}` on a work order the
    // worker had stamped (scheduled_at as Date, parts_short as an empty list).
    let auth = technician(&["/employees/a"], vec![field_update(&["notes", "status"])]);
    let mut node = work_order(&["/employees/a"]);
    node.properties.extend(stored_bag());
    let mut written = sql_round_trip(&node.properties);
    written.insert(
        "notes".to_string(),
        PropertyValue::String("on site".to_string()),
    );
    let keys = changed_property_keys(&node.properties, &written);
    assert_eq!(keys, vec!["notes"]);
    assert!(forbidden_update_fields(&node, &keys, &auth, &make_scope()).is_empty());
    // and the stamped date itself stays out of reach
    written.insert(
        "scheduled_at".to_string(),
        PropertyValue::String("2027-01-01T00:00:00Z".to_string()),
    );
    let keys = changed_property_keys(&node.properties, &written);
    assert_eq!(
        forbidden_update_fields(&node, &keys, &auth, &make_scope()),
        vec!["scheduled_at"]
    );
}

#[test]
fn an_echo_keeps_the_stored_value_of_every_field_the_caller_may_not_change() {
    // What the transaction does after the field check: the keys held in another
    // representation that the caller has no grant on get the STORED value back.
    let auth = technician(&["/employees/a"], vec![field_update(&["notes", "due"])]);
    let mut node = work_order(&["/employees/a"]);
    node.properties.extend(stored_bag());
    let due: PropertyValue =
        serde_json::from_value(serde_json::json!("2026-12-10T12:00:00Z")).unwrap();
    node.properties.insert("due".to_string(), due);
    let mut written = sql_round_trip(&node.properties);
    // other spellings of the stored instants: of a locked field and of the caller's own
    written.insert(
        "scheduled_at".to_string(),
        PropertyValue::String("2026-12-04T08:00:00+01:00".to_string()),
    );
    written.insert(
        "due".to_string(),
        PropertyValue::String("2026-12-10T13:00:00+01:00".to_string()),
    );
    written.insert("notes".to_string(), PropertyValue::String("x".to_string()));

    let changed = changed_property_keys(&node.properties, &written);
    assert_eq!(changed, vec!["notes"]);
    assert!(forbidden_update_fields(&node, &changed, &auth, &make_scope()).is_empty());
    let echoed = representation_only_keys(&node.properties, &written);
    assert_eq!(
        echoed,
        vec!["due", "parts_short", "scheduled_at", "weights"]
    );
    let locked = forbidden_update_fields(&node, &echoed, &auth, &make_scope());
    assert_eq!(locked, vec!["parts_short", "scheduled_at", "weights"]);
    keep_stored_values(&node.properties, &mut written, &locked);

    // the locked fields: exactly what was stored, type and value
    for key in ["parts_short", "scheduled_at", "weights"] {
        assert_eq!(written[key], node.properties[key], "{key}");
    }
    assert!(matches!(written["scheduled_at"], PropertyValue::Date(_)));
    assert!(matches!(written["parts_short"], PropertyValue::Vector(_)));
    // the caller's own field keeps what the caller wrote
    assert_eq!(
        written["due"],
        PropertyValue::String("2026-12-10T13:00:00+01:00".to_string())
    );
    assert_eq!(written["notes"], PropertyValue::String("x".to_string()));
    // nothing changed: nothing restored
    let mut same = node.properties.clone();
    keep_stored_values(&node.properties, &mut same, &locked);
    assert_eq!(same, node.properties);
}

/// `trusted_token_issuers` decides who may sign in, so the repo auth config is
/// the operator's: no grant, wildcard permission or admin flag lets a user
/// change it, while the system context (the management API) can.
#[test]
fn the_repo_auth_config_is_writable_only_by_the_system_context() {
    let cfg = make_node("/config/repos/studio", "raisin:RepoAuthConfig");
    let everything = vec![make_permission(
        "/**",
        vec![
            Operation::Create,
            Operation::Read,
            Operation::Update,
            Operation::Delete,
        ],
    )];
    let user = make_auth("u1", everything);
    let scope = PermissionScope::new("raisin:system", "main");

    assert!(
        can_perform(&cfg, Operation::Read, &user, &scope),
        "reading stays an ordinary grant"
    );
    for op in [Operation::Create, Operation::Update, Operation::Delete] {
        assert!(!can_perform(&cfg, op, &user, &scope), "{op:?}");
    }
    assert!(!can_create_at_path(
        "/config/repos/studio",
        "raisin:RepoAuthConfig",
        &user,
        &scope
    ));
    // Other node types under the same grant are unaffected.
    let other = make_node("/config/repos/x", "raisin:Folder");
    assert!(can_perform(&other, Operation::Update, &user, &scope));
    assert!(can_create_at_path(
        "/config/repos/x",
        "raisin:Folder",
        &user,
        &scope
    ));

    // An admin flag does not help.
    let admin = AuthContext::for_user("u2").with_permissions(ResolvedPermissions {
        user_id: "u2".to_string(),
        email: None,
        direct_roles: vec![],
        group_roles: vec![],
        effective_roles: vec![],
        groups: vec![],
        permissions: vec![],
        is_system_admin: true,
        home: None,
        resolved_at: None,
    });
    assert!(can_perform(&other, Operation::Update, &admin, &scope));
    assert!(!can_perform(&cfg, Operation::Update, &admin, &scope));
    assert!(!can_create_at_path(
        "/config/repos/studio",
        "raisin:RepoAuthConfig",
        &admin,
        &scope
    ));

    // The operator (system context) can.
    let system = AuthContext::system();
    for op in [Operation::Create, Operation::Update, Operation::Delete] {
        assert!(can_perform(&cfg, op, &system, &scope), "{op:?}");
    }
    assert!(can_create_at_path(
        "/config/repos/studio",
        "raisin:RepoAuthConfig",
        &system,
        &scope
    ));
}

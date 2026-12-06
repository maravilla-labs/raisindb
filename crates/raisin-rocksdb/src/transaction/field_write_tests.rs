//! A grant's `fields` / `except_fields` govern what a write may CHANGE (rls_filter::fields), through the
//! transaction's `put_node` / `add_node`, the path every SQL, API and function write takes.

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

const T: &str = "fw-t";
const R: &str = "fw-r";
const B: &str = "main";
const WS: &str = "content";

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
    let folder: NodeType = serde_json::from_value(serde_json::json!({
        "name": "raisin:Folder", "strict": false, "allowed_children": ["*"]
    }))
    .unwrap();
    s.node_types()
        .upsert(
            BranchScope::new(T, R, B),
            folder,
            CommitMetadata::system("seed"),
        )
        .await
        .unwrap();
    let mut w = Workspace::new(WS.to_string());
    w.config.default_branch = B.to_string();
    WorkspaceService::new(s.clone()).put(T, R, w).await.unwrap();
    (dir, s)
}

fn user(id: &str, groups: &[&str], permissions: Vec<Permission>) -> AuthContext {
    let mut a = AuthContext::for_user(id).with_permissions(ResolvedPermissions {
        user_id: id.to_string(),
        email: None,
        direct_roles: vec![],
        group_roles: vec![],
        effective_roles: vec![],
        groups: vec![],
        permissions,
        is_system_admin: false,
        home: None,
        resolved_at: None,
    });
    a.groups = groups.iter().map(|g| g.to_string()).collect();
    a
}

async fn write(
    s: &RocksDBStorage,
    auth: AuthContext,
    node: &Node,
    create: bool,
) -> raisin_error::Result<()> {
    let tx = s.begin_context().await?;
    tx.set_tenant_repo(T, R)?;
    tx.set_branch(B)?;
    tx.set_actor("tester")?;
    tx.set_auth_context(auth)?;
    tx.set_validate_schema(false)?;
    if create {
        tx.add_node(WS, node).await?;
    } else {
        tx.put_node(WS, node).await?;
    }
    tx.commit().await
}

fn str_props(pairs: &[(&str, &str)]) -> HashMap<String, PropertyValue> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), PropertyValue::String(v.to_string())))
        .collect()
}

fn work_order(crew: &[&str]) -> Node {
    let mut properties = str_props(&[("status", "dispatched"), ("price", "100"), ("notes", "")]);
    properties.insert(
        "crew".into(),
        PropertyValue::Array(
            crew.iter()
                .map(|c| PropertyValue::String(c.to_string()))
                .collect(),
        ),
    );
    Node {
        id: "wo1".into(),
        name: "wo1".into(),
        path: "/wo1".into(),
        parent: Some("/".into()),
        node_type: "raisin:Folder".into(),
        properties,
        ..Default::default()
    }
}

async fn read(s: &RocksDBStorage) -> Node {
    s.nodes()
        .get_by_path(StorageScope::new(T, R, B, WS), "/wo1", None)
        .await
        .unwrap()
        .unwrap()
}

fn crew_read() -> Permission {
    Permission::new("**", vec![Operation::Read])
        .with_condition("node.crew.containsAny(auth.groups)")
}

fn crew_update(fields: &[&str]) -> Permission {
    Permission::new("**", vec![Operation::Update])
        .with_fields(fields.iter().map(|f| f.to_string()).collect())
        .with_condition("node.crew.containsAny(auth.groups)")
}

fn set(n: &Node, key: &str, value: &str) -> Node {
    let mut n = n.clone();
    n.properties
        .insert(key.into(), PropertyValue::String(value.into()));
    n
}

fn denied(r: raisin_error::Result<()>) -> bool {
    matches!(r, Err(raisin_error::Error::PermissionDenied(_)))
}

#[tokio::test]
async fn an_update_changes_only_the_fields_a_grant_covers() {
    let (_dir, s) = storage().await;
    write(
        &s,
        AuthContext::system(),
        &work_order(&["/employees/a"]),
        true,
    )
    .await
    .unwrap();
    let tech = user(
        "tech",
        &["/employees/a"],
        vec![crew_read(), crew_update(&["status", "notes"])],
    );

    // allowed: the listed fields
    let stored = read(&s).await;
    write(
        &s,
        tech.clone(),
        &set(&set(&stored, "status", "in_progress"), "notes", "done soon"),
        false,
    )
    .await
    .unwrap();
    let got = read(&s).await;
    assert_eq!(
        got.properties.get("status"),
        Some(&PropertyValue::String("in_progress".into()))
    );

    // refused: a key no grant covers, and nothing of the write lands
    let r = write(
        &s,
        tech.clone(),
        &set(&set(&got, "price", "1"), "notes", "x"),
        false,
    )
    .await;
    assert!(denied(r), "price is not the technician's to change");
    let after = read(&s).await;
    assert_eq!(
        after.properties.get("price"),
        Some(&PropertyValue::String("100".into()))
    );
    assert_eq!(
        after.properties.get("notes"),
        Some(&PropertyValue::String("done soon".into()))
    );

    // removing a key is a change too
    let mut without = after.clone();
    without.properties.remove("price");
    assert!(denied(write(&s, tech.clone(), &without, false).await));

    // an echo of a key it may not write, unchanged, is no change
    write(&s, tech.clone(), &set(&after, "status", "done"), false)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_grant_whose_condition_fails_on_the_stored_node_covers_nothing() {
    let (_dir, s) = storage().await;
    write(
        &s,
        AuthContext::system(),
        &work_order(&["/employees/a"]),
        true,
    )
    .await
    .unwrap();
    // reads every work order, may update only one it is on the crew of
    let other = user(
        "other",
        &["/employees/z"],
        vec![
            Permission::new("**", vec![Operation::Read]),
            crew_update(&["status"]),
        ],
    );
    let stored = read(&s).await;
    assert!(denied(
        write(&s, other, &set(&stored, "status", "done"), false).await
    ));
}

#[tokio::test]
async fn two_grants_combine_and_an_open_grant_covers_every_field() {
    let (_dir, s) = storage().await;
    write(
        &s,
        AuthContext::system(),
        &work_order(&["/employees/a"]),
        true,
    )
    .await
    .unwrap();
    let notes_only =
        Permission::new("**", vec![Operation::Update]).with_fields(vec!["notes".into()]);
    let status_only = Permission::new("**", vec![Operation::Update])
        .with_except_fields(vec!["price".into(), "notes".into()]);
    let both = user(
        "both",
        &[],
        vec![
            Permission::new("**", vec![Operation::Read]),
            notes_only.clone(),
            status_only,
        ],
    );
    let stored = read(&s).await;
    write(
        &s,
        both.clone(),
        &set(&set(&stored, "notes", "n"), "status", "s"),
        false,
    )
    .await
    .unwrap();
    let stored = read(&s).await;
    assert!(denied(
        write(&s, both, &set(&stored, "price", "2"), false).await
    ));

    let open = user(
        "open",
        &[],
        vec![
            Permission::new("**", vec![Operation::Read]),
            notes_only,
            Permission::new("**", vec![Operation::Update]),
        ],
    );
    let stored = read(&s).await;
    write(&s, open, &set(&stored, "price", "3"), false)
        .await
        .unwrap();
    assert_eq!(
        read(&s).await.properties.get("price"),
        Some(&PropertyValue::String("3".into()))
    );
}

#[tokio::test]
async fn the_system_context_is_unaffected() {
    let (_dir, s) = storage().await;
    write(&s, AuthContext::system(), &work_order(&[]), true)
        .await
        .unwrap();
    let stored = read(&s).await;
    write(
        &s,
        AuthContext::system(),
        &set(&stored, "price", "9"),
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        read(&s).await.properties.get("price"),
        Some(&PropertyValue::String("9".into()))
    );
}

#[tokio::test]
async fn a_create_sets_only_the_fields_a_create_grant_covers() {
    let (_dir, s) = storage().await;
    let creator = user(
        "creator",
        &[],
        vec![
            Permission::new("**", vec![Operation::Create, Operation::Read])
                .with_except_fields(vec!["price".into()]),
        ],
    );
    assert!(
        denied(write(&s, creator.clone(), &work_order(&[]), true).await),
        "the new node sets price"
    );
    let mut clean = work_order(&[]);
    clean.properties.remove("price");
    write(&s, creator, &clean, true).await.unwrap();
}

/// `NodeService::update_property_by_path` stores the path as RocksDB does (one
/// literal key): whatever the spelling, a field-limited caller changes only a key
/// its grant covers.
#[tokio::test]
async fn a_property_path_write_is_held_to_the_fields_however_it_is_spelled() {
    let (_dir, s) = storage().await;
    write(
        &s,
        AuthContext::system(),
        &work_order(&["/employees/a"]),
        true,
    )
    .await
    .unwrap();
    let tech = user(
        "tech",
        &["/employees/a"],
        vec![crew_read(), crew_update(&["status", "notes"])],
    );
    let svc = |auth: AuthContext| {
        raisin_core::NodeService::new_with_context(
            s.clone(),
            T.into(),
            R.into(),
            B.into(),
            WS.into(),
        )
        .with_auth(auth)
    };
    let v = |x: &str| PropertyValue::String(x.into());

    svc(tech.clone())
        .update_property_by_path("/wo1", "status", v("in_progress"))
        .await
        .unwrap();
    assert_eq!(
        read(&s).await.properties.get("status"),
        Some(&v("in_progress"))
    );

    for p in [
        "price",
        ".price",
        "..price",
        "price.x",
        "/price",
        "status.x",
        "status/../price",
        "status..x",
        "",
        "$mixins",
    ] {
        let r = svc(tech.clone())
            .update_property_by_path("/wo1", p, v("1"))
            .await;
        assert!(denied(r), "{p:?} must be refused");
    }
    let after = read(&s).await;
    assert_eq!(after.properties.get("price"), Some(&v("100")));
    // `$` keys are the server's stamps (supertypes, mixins), not the caller's
    let mut keys: Vec<&String> = after
        .properties
        .keys()
        .filter(|k| !k.starts_with('$'))
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        vec!["crew", "notes", "price", "status"],
        "no stray key landed"
    );

    // the system context is unaffected
    svc(AuthContext::system())
        .update_property_by_path("/wo1", "price", v("7"))
        .await
        .unwrap();
    assert_eq!(read(&s).await.properties.get("price"), Some(&v("7")));
}

/// Reserved `$` keys: a client never sets one (the write path strips them before
/// the field check and stamps the membership sets after it), and a field-limited
/// caller cannot remove a stored one.
#[tokio::test]
async fn reserved_keys_are_never_the_callers() {
    let (_dir, s) = storage().await;
    write(
        &s,
        AuthContext::system(),
        &work_order(&["/employees/a"]),
        true,
    )
    .await
    .unwrap();
    let tech = user(
        "tech",
        &["/employees/a"],
        vec![crew_read(), crew_update(&["status", "notes"])],
    );
    let stored = read(&s).await;
    assert!(
        stored.properties.contains_key("$supertypes"),
        "the engine stamps membership"
    );

    // a normal write echoing the stamped keys passes
    write(&s, tech.clone(), &set(&stored, "notes", "n1"), false)
        .await
        .unwrap();

    // adding or changing a `$` key: the write passes, the key never lands, the
    // stamped sets stay the engine's
    let mut forged = set(&read(&s).await, "notes", "n2");
    forged
        .properties
        .insert("$admin".into(), PropertyValue::String("yes".into()));
    forged.properties.insert(
        "$supertypes".into(),
        PropertyValue::Array(vec![PropertyValue::String("raisin:Anything".into())]),
    );
    write(&s, tech.clone(), &forged, false).await.unwrap();
    let after = read(&s).await;
    assert!(!after.properties.contains_key("$admin"));
    assert_eq!(
        after.properties.get("$supertypes"),
        stored.properties.get("$supertypes")
    );
    assert_eq!(
        after.properties.get("notes"),
        Some(&PropertyValue::String("n2".into()))
    );

    // a create cannot plant one either
    let creator = user(
        "creator",
        &[],
        vec![
            Permission::new("**", vec![Operation::Create, Operation::Read])
                .with_fields(vec!["status".into(), "crew".into()]),
        ],
    );
    let mut fresh = work_order(&[]);
    fresh.id = "wo2".into();
    fresh.name = "wo2".into();
    fresh.path = "/wo2".into();
    fresh.properties.remove("price");
    fresh.properties.remove("notes");
    fresh
        .properties
        .insert("$admin".into(), PropertyValue::String("yes".into()));
    write(&s, creator, &fresh, true).await.unwrap();
    let wo2 = s
        .nodes()
        .get_by_path(StorageScope::new(T, R, B, WS), "/wo2", None)
        .await
        .unwrap()
        .unwrap();
    assert!(!wo2.properties.contains_key("$admin"));

    // a stored `$` key (only a storage-level write puts one there) cannot be
    // removed by a field-limited caller; the system context still can
    raisin_core::NodeService::new_with_context(s.clone(), T.into(), R.into(), B.into(), WS.into())
        .with_auth(AuthContext::system())
        .update_property_by_path("/wo1", "$legacy", PropertyValue::String("keep".into()))
        .await
        .unwrap();
    let with_legacy = read(&s).await;
    assert!(with_legacy.properties.contains_key("$legacy"));
    assert!(denied(
        write(&s, tech, &set(&with_legacy, "notes", "n3"), false).await
    ));
    assert!(read(&s).await.properties.contains_key("$legacy"));
    write(
        &s,
        AuthContext::system(),
        &set(&with_legacy, "notes", "n3"),
        false,
    )
    .await
    .unwrap();
}

/// `UPDATE ws SET properties = properties || $1::jsonb` as the SQL executor runs it: the stored bag rendered to JSON,
/// read back with `PropertyValue::from_json`, the patch merged in.
fn sql_merge(stored: &Node, patch: &[(&str, PropertyValue)]) -> Node {
    let mut n = stored.clone();
    n.properties = stored
        .properties
        .iter()
        .map(|(k, v)| {
            (
                k.clone(),
                PropertyValue::from_json(&serde_json::to_value(v).unwrap()),
            )
        })
        .collect();
    for (k, v) in patch {
        n.properties.insert(k.to_string(), v.clone());
    }
    n
}

#[tokio::test]
async fn an_sql_merge_echoes_a_stored_date_and_empty_list_without_changing_them() {
    let (_dir, s) = storage().await;
    // stored the way a function writes it: the RFC3339 string as Date, the empty list as Vector
    let mut wo = work_order(&["/employees/a"]);
    let date: PropertyValue =
        serde_json::from_value(serde_json::json!("2026-12-04T07:00:00Z")).unwrap();
    assert!(matches!(date, PropertyValue::Date(_)));
    wo.properties.insert("scheduled_at".into(), date.clone());
    wo.properties
        .insert("parts_short".into(), PropertyValue::Vector(vec![]));
    write(&s, AuthContext::system(), &wo, true).await.unwrap();
    let stored = read(&s).await;
    assert_eq!(
        stored.properties.get("scheduled_at"),
        Some(&date),
        "the stored value is a Date"
    );
    let tech = user(
        "tech",
        &["/employees/a"],
        vec![crew_read(), crew_update(&["status", "notes"])],
    );

    // the field app's write: only notes changes; the echoed Date (now a String) and [] (now Array) are no change
    let notes = PropertyValue::String("on site".into());
    write(
        &s,
        tech.clone(),
        &sql_merge(&stored, &[("notes", notes.clone())]),
        false,
    )
    .await
    .expect("an echo of unchanged values in another representation is not refused");
    let after = read(&s).await;
    assert_eq!(after.properties.get("notes"), Some(&notes));
    // and the echo persisted nothing of its own: the stored representations are kept
    assert_eq!(after.properties.get("scheduled_at"), Some(&date));
    assert_eq!(
        after.properties.get("parts_short"),
        Some(&PropertyValue::Vector(vec![]))
    );

    // a real change of either is still refused, and nothing of it lands
    let now = read(&s).await;
    for (key, value) in [
        (
            "scheduled_at",
            PropertyValue::String("2027-01-01T00:00:00Z".into()),
        ),
        ("scheduled_at", PropertyValue::Null),
        (
            "parts_short",
            PropertyValue::Array(vec![PropertyValue::String("x".into())]),
        ),
        ("parts_short", PropertyValue::Null),
    ] {
        let r = write(
            &s,
            tech.clone(),
            &sql_merge(
                &now,
                &[
                    ("notes", PropertyValue::String("x".into())),
                    (key, value.clone()),
                ],
            ),
            false,
        )
        .await;
        assert!(denied(r), "{key} = {value:?} must be refused");
        assert_eq!(read(&s).await.properties.get("notes"), Some(&notes));
    }
}

#[tokio::test]
async fn equivalence_never_persists_another_representation_of_a_field_the_caller_may_not_change() {
    let (_dir, s) = storage().await;
    let date = |v: &str| -> PropertyValue { serde_json::from_value(serde_json::json!(v)).unwrap() };
    let mut wo = work_order(&["/employees/a"]);
    wo.properties
        .insert("scheduled_at".into(), date("2026-12-04T07:00:00Z"));
    wo.properties
        .insert("due".into(), date("2026-12-10T12:00:00Z"));
    wo.properties
        .insert("planned".into(), PropertyValue::Float(2.0));
    write(&s, AuthContext::system(), &wo, true).await.unwrap();
    let stored = read(&s).await;
    // (an RFC3339 STRING is read back from storage as a Date, so a stored string date cannot be
    // set up here; rls_filter's tests cover a Date written over a String)
    assert_eq!(
        stored.properties.get("planned"),
        Some(&PropertyValue::Float(2.0))
    );
    // `due` is the technician's own field, `scheduled_at` and `planned` are not
    let tech = user(
        "tech",
        &["/employees/a"],
        vec![crew_read(), crew_update(&["notes", "due"])],
    );

    // another spelling of the stored instant: accepted, but the STORED Date is what stays
    let respelled = sql_merge(
        &stored,
        &[
            ("notes", PropertyValue::String("a".into())),
            (
                "scheduled_at",
                PropertyValue::String("2026-12-04T08:00:00+01:00".into()),
            ),
            (
                "due",
                PropertyValue::String("2026-12-10T13:00:00+01:00".into()),
            ),
        ],
    );
    write(&s, tech.clone(), &respelled, false).await.unwrap();
    let got = read(&s).await;
    assert_eq!(
        got.properties.get("scheduled_at"),
        stored.properties.get("scheduled_at"),
        "type and value kept"
    );
    // (storage reads an RFC3339 string back as a Date and a list of floats as a Vector, so the
    // representation a write persisted is not visible here; which values the transaction puts
    // back is pinned in rls_filter's tests)

    // a number of another kind (Integer over the stored Float of the same size) is a change:
    // refused, nothing lands
    let mut retyped = got.clone();
    retyped
        .properties
        .insert("planned".into(), PropertyValue::Integer(2));
    retyped
        .properties
        .insert("notes".into(), PropertyValue::String("b".into()));
    assert!(denied(write(&s, tech.clone(), &retyped, false).await));
    let now = read(&s).await;
    assert_eq!(
        now.properties.get("planned"),
        Some(&PropertyValue::Float(2.0))
    );
    assert_eq!(
        now.properties.get("notes"),
        Some(&PropertyValue::String("a".into()))
    );

    // a genuinely different instant of a locked field is refused
    let moved = sql_merge(
        &now,
        &[(
            "scheduled_at",
            PropertyValue::String("2026-12-04T09:00:00Z".into()),
        )],
    );
    assert!(denied(write(&s, tech.clone(), &moved, false).await));
    assert_eq!(
        read(&s).await.properties.get("scheduled_at"),
        stored.properties.get("scheduled_at")
    );
}

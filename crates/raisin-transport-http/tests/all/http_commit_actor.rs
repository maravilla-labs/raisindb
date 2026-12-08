//! The `commit` command runs as its caller: the transaction carries the
//! caller's auth context (RLS on every operation) and is recorded under the
//! caller's own actor. Only the system / operator / an administrator may name
//! another actor (the name is also a capability: the sync actor may write
//! engine-owned keys).

use std::collections::HashMap;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use raisin_models::nodes::properties::PropertyValue;
use raisin_storage::{NodeRepository, Storage, StorageScope};
use serde_json::{json, Value};

use crate::support::{admin, create_at, send, Fixture, TENANT};

const REPO: &str = "cmtact";
const BRANCH: &str = "main";
const WS: &str = "content";
const NT: &str = "t";

fn acl_node(
    id: &str,
    path: &str,
    node_type: &str,
    parent: &str,
    workspace: &str,
    props: HashMap<String, PropertyValue>,
) -> raisin_models::nodes::Node {
    raisin_models::nodes::Node {
        id: id.to_string(),
        name: path.rsplit('/').next().unwrap_or(id).to_string(),
        path: path.to_string(),
        node_type: node_type.to_string(),
        properties: props,
        parent: Some(parent.to_string()),
        version: 1,
        created_at: Some(chrono::Utc::now()),
        updated_at: Some(chrono::Utc::now()),
        tenant_id: Some(TENANT.to_string()),
        workspace: Some(workspace.to_string()),
        ..Default::default()
    }
}

fn grant(path: &str, ops: &[&str]) -> PropertyValue {
    PropertyValue::Object(HashMap::from([
        ("workspace".to_string(), PropertyValue::String(WS.into())),
        ("path".to_string(), PropertyValue::String(path.into())),
        (
            "operations".to_string(),
            PropertyValue::Array(
                ops.iter()
                    .map(|o| PropertyValue::String((*o).into()))
                    .collect(),
            ),
        ),
    ]))
}

/// Anonymous access on; the anonymous caller reads everything and updates
/// only under `/writable` (a real, RLS-scoped, non-system principal).
async fn world(label: &str) -> Fixture {
    let fx = Fixture::new(label, REPO, BRANCH, &[WS], &[NT]).await;
    let base = format!("/api/repository/{REPO}/{BRANCH}/head/{WS}");
    for path in ["/locked", "/locked/page", "/writable", "/writable/page"] {
        let name = path.rsplit('/').next().unwrap();
        let id = format!("id-{}", path.trim_start_matches('/').replace('/', "-"));
        let (status, text) = create_at(&fx.app, &base, &id, name, path, NT).await;
        assert!(status.is_success(), "create {path}: {status} {text}");
    }
    for ws in ["raisin:system", "raisin:access_control"] {
        crate::support::create_workspace(&fx.app, REPO, ws).await;
    }
    let nodes = fx.storage.nodes_impl();
    let sys = "raisin:system";
    let acl = "raisin:access_control";
    let seed = [
        (
            sys,
            acl_node(
                "config",
                "/config",
                "raisin:Folder",
                "/",
                sys,
                HashMap::new(),
            ),
        ),
        (
            sys,
            acl_node(
                "repos",
                "/config/repos",
                "raisin:Folder",
                "config",
                sys,
                HashMap::new(),
            ),
        ),
        (
            sys,
            acl_node(
                REPO,
                &format!("/config/repos/{REPO}"),
                "raisin:RepoAuthConfig",
                "repos",
                sys,
                HashMap::from([(
                    "anonymous_enabled".to_string(),
                    PropertyValue::Boolean(true),
                )]),
            ),
        ),
        (
            acl,
            acl_node(
                "users",
                "/users",
                "raisin:AclFolder",
                "/",
                acl,
                HashMap::new(),
            ),
        ),
        (
            acl,
            acl_node(
                "roles",
                "/roles",
                "raisin:AclFolder",
                "/",
                acl,
                HashMap::new(),
            ),
        ),
        (
            acl,
            acl_node(
                "anonymous-role",
                "/roles/anonymous",
                "raisin:Role",
                "roles",
                acl,
                HashMap::from([
                    (
                        "role_id".to_string(),
                        PropertyValue::String("anonymous".into()),
                    ),
                    ("inherits".to_string(), PropertyValue::Array(vec![])),
                    (
                        "permissions".to_string(),
                        PropertyValue::Array(vec![
                            grant("/**", &["read"]),
                            grant("/writable/**", &["read", "update"]),
                        ]),
                    ),
                ]),
            ),
        ),
        (
            acl,
            acl_node(
                "anonymous-user",
                "/users/anonymous",
                "raisin:User",
                "users",
                acl,
                HashMap::from([
                    (
                        "user_id".to_string(),
                        PropertyValue::String("anonymous".into()),
                    ),
                    (
                        "roles".to_string(),
                        PropertyValue::Array(vec![PropertyValue::String("anonymous".into())]),
                    ),
                ]),
            ),
        ),
    ];
    for (ws, n) in seed {
        nodes.add(TENANT, REPO, BRANCH, ws, n).await.unwrap();
    }
    fx
}

async fn commit(
    fx: &Fixture,
    path: &str,
    actor: Option<&str>,
    title: &str,
    as_admin: bool,
) -> (StatusCode, String) {
    let id = format!("id-{}", path.trim_start_matches('/').replace('/', "-"));
    let mut body = json!({
        "message": "edit",
        "operations": [{ "type": "update", "node_id": id, "properties": { "title": title } }],
    });
    if let Some(a) = actor {
        body["actor"] = Value::String(a.into());
    }
    let mut req = Request::builder()
        .method("POST")
        .uri(format!(
            "/api/repository/{REPO}/{BRANCH}/head/{WS}{path}/raisin:cmd/commit"
        ))
        .header("content-type", "application/json");
    if as_admin {
        req = admin(req);
    }
    send(
        &fx.raw,
        req.body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    )
    .await
}

async fn stored(fx: &Fixture, path: &str) -> raisin_models::nodes::Node {
    fx.storage
        .nodes()
        .get_by_path(StorageScope::new(TENANT, REPO, BRANCH, WS), path, None)
        .await
        .unwrap()
        .unwrap()
}

fn title(n: &raisin_models::nodes::Node) -> Option<String> {
    match n.properties.get("title") {
        Some(PropertyValue::String(s)) => Some(s.clone()),
        _ => None,
    }
}

#[tokio::test]
async fn a_commit_runs_as_its_caller() {
    let fx = world("as-caller").await;

    // A caller with update under /writable: the commit goes through, recorded
    // under the caller.
    let (status, text) = commit(&fx, "/writable/page", None, "mine", false).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let n = stored(&fx, "/writable/page").await;
    assert_eq!(title(&n).as_deref(), Some("mine"));
    // The anonymous principal is its user node.
    assert_eq!(n.updated_by.as_deref(), Some("anonymous-user"));

    // Without an update grant: refused, nothing written.
    let (status, text) = commit(&fx, "/locked/page", None, "nope", false).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert_eq!(title(&stored(&fx, "/locked/page").await), None);
}

#[tokio::test]
async fn a_caller_cannot_name_another_actor() {
    let fx = world("mismatch").await;
    for actor in ["admin", raisin_models::nodes::SYNC_ACTOR] {
        let (status, text) = commit(&fx, "/writable/page", Some(actor), "x", false).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{actor}: {text}");
        assert!(text.contains("ACTOR_MISMATCH"), "{text}");
    }
    assert_eq!(title(&stored(&fx, "/writable/page").await), None);
    // Naming oneself is fine.
    let (status, text) = commit(&fx, "/writable/page", Some("anonymous-user"), "y", false).await;
    assert_eq!(status, StatusCode::OK, "{text}");
}

#[tokio::test]
async fn the_operator_still_names_the_actor() {
    let fx = world("operator").await;
    let (status, text) = commit(&fx, "/locked/page", Some("importer"), "imported", true).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let n = stored(&fx, "/locked/page").await;
    // (The node's updated_by is stamped from the auth context at the storage
    // layer; the named actor is the commit's.)
    assert_eq!(title(&n).as_deref(), Some("imported"));
}

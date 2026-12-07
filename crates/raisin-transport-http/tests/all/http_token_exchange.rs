//! `POST /auth/{repo}/token-exchange`: a token signed by a trusted issuer is
//! redeemed for the same session `POST /auth/{repo}/login` answers.
//!
//! The issuer is a generated Ed25519 key whose public half is served as a JWKS
//! from a local listener; the repo trusts it through `trusted_token_issuers` on
//! `raisin:system:/config/repos/<repo>`.

#![cfg(all(feature = "storage-rocksdb", not(feature = "s3")))]

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ed25519_dalek::{Signer, SigningKey};
use raisin_models::auth::AuthContext;
use raisin_models::nodes::properties::PropertyValue;
use raisin_rocksdb::RocksDBStorage;
use serde_json::{json, Value};

use crate::support::{
    create_repository, create_workspace, fresh_storage, register_node_type, send, TENANT,
};

const REPO: &str = "studio";
const ISS: &str = "https://app.example.test";
const AUD: &str = "studio:acme";
const ACL: &str = "raisin:access_control";

struct Env {
    app: axum::Router,
    auth: Arc<raisin_rocksdb::AuthService>,
    storage: Arc<RocksDBStorage>,
    key: SigningKey,
    jwks_uri: String,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn b64(v: &Value) -> String {
    URL_SAFE_NO_PAD.encode(serde_json::to_vec(v).unwrap())
}

fn sign(key: &SigningKey, header: &Value, claims: &Value) -> String {
    let input = format!("{}.{}", b64(header), b64(claims));
    let sig = key.sign(input.as_bytes());
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig.to_bytes()))
}

fn header() -> Value {
    json!({ "alg": "EdDSA", "kid": "k1", "typ": "maravilla-sso+jwt" })
}

fn claims(email: &str, roles: &[&str]) -> Value {
    let iat = now();
    json!({
        "iss": ISS, "aud": AUD, "sub": "pw_test", "email": email,
        "email_verified": true, "name": "Ada Lovelace", "repo": REPO,
        "roles": roles, "iat": iat, "exp": iat + 60,
        "jti": nanoid::nanoid!(22),
    })
}

async fn serve_jwks(key: &SigningKey) -> String {
    let doc = json!({ "keys": [{
        "kty": "OKP", "crv": "Ed25519", "kid": "k1", "use": "sig",
        "x": URL_SAFE_NO_PAD.encode(key.verifying_key().as_bytes()),
    }]})
    .to_string();
    let app = axum::Router::new().route(
        "/jwks.json",
        axum::routing::get(move || {
            let doc = doc.clone();
            async move { ([("content-type", "application/json")], doc) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/jwks.json")
}

fn issuer_entry(jwks_uri: &str) -> PropertyValue {
    serde_json::from_value(json!({
        "issuer": ISS, "jwks_uri": jwks_uri, "audience": AUD,
        "allowed_roles": ["studio_admin", "studio_editor", "studio_viewer"],
    }))
    .unwrap()
}

async fn env(label: &str, trust: bool) -> Env {
    // The issuer here is a plain-http listener on 127.0.0.1: only dev mode
    // lets the engine fetch a key set from there.
    raisin_crypto::set_dev_mode(true);
    let storage = fresh_storage(label);
    let auth = Arc::new(raisin_rocksdb::AuthService::new(
        raisin_rocksdb::AdminUserStore::new(storage.db().clone()),
        "http-token-exchange-jwt-secret".to_string(),
    ));
    let bin = Arc::new(raisin_binary::FilesystemBinaryStorage::new(
        "./.data/uploads",
        Some("/files".into()),
    ));
    let audit = Arc::new(storage.audit_repository());
    let adapter = Arc::new(raisin_core::RepoAuditAdapter::new(audit.clone()));
    let ws_svc =
        Arc::new(raisin_core::services::workspace_service::WorkspaceService::new(storage.clone()));
    let (app, _state) = raisin_transport_http::router_with_bin_and_audit(
        storage.clone(),
        ws_svc,
        bin,
        audit,
        adapter,
        false,
        false,
        "0.0.0-test".to_string(),
        &[],
        None,
        None,
        None,
        None,
        None,
        None,
        Some(storage.clone()),
        Some(auth.clone()),
        None,
        None,
        None,
    );
    create_repository(&app, REPO, "main").await;
    // A bare test repo has none of the engine's global node types or system
    // workspaces: give it the few the sign-in touches.
    for node_type in [
        "raisin:Folder",
        "raisin:AclFolder",
        "raisin:RepoAuthConfig",
        "raisin:User",
        "raisin:OneTimeToken",
    ] {
        register_node_type(&storage, REPO, "main", node_type).await;
    }
    for ws in ["raisin:system", ACL] {
        create_workspace(&app, REPO, ws).await;
    }

    let key = SigningKey::from_bytes(&[42u8; 32]);
    let jwks_uri = serve_jwks(&key).await;
    if trust {
        let mut props = HashMap::new();
        props.insert(
            "trusted_token_issuers".to_string(),
            PropertyValue::Array(vec![issuer_entry(&jwks_uri)]),
        );
        props.insert("repo_id".to_string(), PropertyValue::String(REPO.into()));
        let node = raisin_models::nodes::Node {
            name: REPO.to_string(),
            node_type: "raisin:RepoAuthConfig".to_string(),
            properties: props,
            ..Default::default()
        };
        raisin_core::services::node_service::NodeService::new_with_context(
            storage.clone(),
            TENANT.to_string(),
            REPO.to_string(),
            "main".to_string(),
            "raisin:system".to_string(),
        )
        .with_auth(AuthContext::system().as_operator())
        .add_deep_node("/config/repos", node)
        .await
        .expect("write the repo auth config");
    }
    Env {
        app,
        auth,
        storage,
        key,
        jwks_uri,
    }
}

fn exchange_request(repo: &str, body: Vec<u8>) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(format!("/auth/{repo}/token-exchange"))
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap()
}

async fn exchange(env: &Env, token: &str) -> (StatusCode, Value) {
    let (status, text) = send(
        &env.app,
        exchange_request(
            REPO,
            serde_json::to_vec(&json!({ "token": token })).unwrap(),
        ),
    )
    .await;
    (
        status,
        without_timestamp(serde_json::from_str(&text).unwrap_or(Value::String(text))),
    )
}

/// Error bodies carry the time they were made; everything else must be equal.
fn without_timestamp(mut body: Value) -> Value {
    if let Some(o) = body.as_object_mut() {
        o.remove("timestamp");
    }
    body
}

async fn me(env: &Env, access_token: &str) -> Value {
    let req = Request::builder()
        .method("GET")
        .uri(format!("/auth/{REPO}/me"))
        .header("authorization", format!("Bearer {access_token}"))
        .body(Body::empty())
        .unwrap();
    let (status, text) = send(&env.app, req).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    serde_json::from_str(&text).unwrap()
}

/// Roles on the user node at `home` (the path the sign-in answered with).
async fn user_roles(env: &Env, home: &str) -> Vec<String> {
    let node = raisin_core::services::node_service::NodeService::new_with_context(
        env.storage.clone(),
        TENANT.to_string(),
        REPO.to_string(),
        "main".to_string(),
        ACL.to_string(),
    )
    .with_auth(AuthContext::system())
    .get_by_path(home)
    .await
    .unwrap()
    .expect("user node");
    match node.properties.get("roles") {
        Some(PropertyValue::Array(items)) => items
            .iter()
            .filter_map(|v| match v {
                PropertyValue::String(s) => Some(s.clone()),
                _ => None,
            })
            .collect(),
        other => panic!("no roles on the user node: {other:?}"),
    }
}

#[tokio::test]
async fn a_valid_token_signs_the_member_in_and_adds_the_allowed_roles() {
    let env = env("sso-happy", true).await;
    let token = sign(
        &env.key,
        &header(),
        &claims("Ada@Example.com", &["studio_admin", "not_allowed"]),
    );
    let (status, body) = exchange(&env, &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The same answer shape as /auth/{repo}/login.
    assert_eq!(body["token_type"], "Bearer");
    assert!(body["access_token"].as_str().is_some_and(|t| !t.is_empty()));
    assert!(body["refresh_token"]
        .as_str()
        .is_some_and(|t| !t.is_empty()));
    assert!(body["expires_at"].as_i64().unwrap() > now());
    assert_eq!(body["identity"]["email"], "ada@example.com");
    assert_eq!(body["identity"]["email_verified"], true);
    assert!(body["identity"]["home"]
        .as_str()
        .is_some_and(|h| h.contains("/users/internal/")));

    // Registration is closed on this repo (no allow_registration) and the
    // member was still created; the session works and carries the role.
    let home = body["identity"]["home"].as_str().unwrap();
    let roles = user_roles(&env, home).await;
    assert!(roles.contains(&"studio_admin".to_string()), "{roles:?}");
    assert!(
        roles.contains(&"authenticated_user".to_string()),
        "{roles:?}"
    );
    assert!(!roles.contains(&"not_allowed".to_string()), "{roles:?}");
    let who = me(&env, body["access_token"].as_str().unwrap()).await;
    assert_eq!(who["email"], "ada@example.com", "{who}");
}

#[tokio::test]
async fn a_token_is_redeemed_once() {
    let env = env("sso-replay", true).await;
    let token = sign(
        &env.key,
        &header(),
        &claims("ada@example.com", &["studio_editor"]),
    );
    assert_eq!(exchange(&env, &token).await.0, StatusCode::OK);
    let (status, body) = exchange(&env, &token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "INVALID_TOKEN", "{body}");
}

/// The issuer may add claims the engine does not know (Flightdeck's `state`,
/// which only the relying browser checks): they are signed, so they cannot be
/// forged, and they neither break the exchange nor change what it grants.
#[tokio::test]
async fn a_token_with_unknown_claims_still_exchanges() {
    let env = env("sso-extra-claims", true).await;
    let mut c = claims("ada@example.com", &["studio_editor"]);
    c["state"] = json!("c3RhdGUtZnJvbS10aGUtYnJvd3Nlcg");
    c["x_note"] = json!({ "anything": [1, 2, 3] });
    let token = sign(&env.key, &header(), &c);
    let (status, body) = exchange(&env, &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let home = body["identity"]["home"].as_str().unwrap().to_string();
    let roles = user_roles(&env, &home).await;
    assert!(roles.contains(&"studio_editor".to_string()), "{roles:?}");
    assert!(!roles.contains(&"studio_admin".to_string()), "{roles:?}");
}

#[tokio::test]
async fn roles_are_added_never_removed() {
    let env = env("sso-roles", true).await;
    let first = sign(
        &env.key,
        &header(),
        &claims("ada@example.com", &["studio_admin"]),
    );
    let (status, first_body) = exchange(&env, &first).await;
    assert_eq!(status, StatusCode::OK, "{first_body}");
    let home = first_body["identity"]["home"].as_str().unwrap().to_string();
    // A later sign-in with a lower role must not take the admin role away.
    let second = sign(
        &env.key,
        &header(),
        &claims("ada@example.com", &["studio_viewer"]),
    );
    assert_eq!(exchange(&env, &second).await.0, StatusCode::OK);
    let roles = user_roles(&env, &home).await;
    assert!(roles.contains(&"studio_admin".to_string()), "{roles:?}");
    assert!(roles.contains(&"studio_viewer".to_string()), "{roles:?}");
}

#[tokio::test]
async fn an_existing_identity_is_found_by_email() {
    let env = env("sso-existing", true).await;
    let a = exchange(
        &env,
        &sign(
            &env.key,
            &header(),
            &claims("ada@example.com", &["studio_editor"]),
        ),
    )
    .await;
    let b = exchange(
        &env,
        &sign(
            &env.key,
            &header(),
            &claims("ADA@example.com", &["studio_editor"]),
        ),
    )
    .await;
    assert_eq!(a.0, StatusCode::OK);
    assert_eq!(b.0, StatusCode::OK);
    assert_eq!(
        a.1["identity"]["identity_id"],
        b.1["identity"]["identity_id"]
    );
}

#[tokio::test]
async fn a_disabled_identity_is_refused() {
    let env = env("sso-disabled", true).await;
    let a = exchange(
        &env,
        &sign(
            &env.key,
            &header(),
            &claims("ada@example.com", &["studio_editor"]),
        ),
    )
    .await;
    assert_eq!(a.0, StatusCode::OK);
    let identities = raisin_rocksdb::repositories::IdentityRepository::new(
        env.storage.db().clone(),
        env.storage.operation_capture().clone(),
    );
    let mut identity = identities
        .find_by_email(TENANT, "ada@example.com")
        .await
        .unwrap()
        .unwrap();
    identity.is_active = false;
    identities.upsert(TENANT, &identity, "test").await.unwrap();

    let (status, body) = exchange(
        &env,
        &sign(
            &env.key,
            &header(),
            &claims("ada@example.com", &["studio_editor"]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "INVALID_TOKEN");
}

/// Every way a token can be wrong answers with the identical 401.
#[tokio::test]
async fn every_refusal_is_the_same_401() {
    let env = env("sso-refusals", true).await;
    let other = SigningKey::from_bytes(&[43u8; 32]);
    let t = now();
    let with = |f: &dyn Fn(&mut Value)| {
        let mut c = claims("ada@example.com", &["studio_admin"]);
        f(&mut c);
        sign(&env.key, &header(), &c)
    };
    let tokens: Vec<(&str, String)> = vec![
        ("garbage", "not a token".to_string()),
        (
            "forged signature",
            sign(
                &other,
                &header(),
                &claims("ada@example.com", &["studio_admin"]),
            ),
        ),
        (
            "wrong typ",
            sign(
                &env.key,
                &json!({"alg":"EdDSA","kid":"k1","typ":"JWT"}),
                &claims("ada@example.com", &["studio_admin"]),
            ),
        ),
        (
            "wrong alg",
            sign(
                &env.key,
                &json!({"alg":"HS256","kid":"k1","typ":"maravilla-sso+jwt"}),
                &claims("ada@example.com", &["studio_admin"]),
            ),
        ),
        (
            "unknown kid",
            sign(
                &env.key,
                &json!({"alg":"EdDSA","kid":"zzz","typ":"maravilla-sso+jwt"}),
                &claims("ada@example.com", &["studio_admin"]),
            ),
        ),
        (
            "wrong issuer",
            with(&|c| c["iss"] = json!("https://evil.test")),
        ),
        (
            "wrong audience",
            with(&|c| c["aud"] = json!("studio:other")),
        ),
        ("wrong repo", with(&|c| c["repo"] = json!("shop"))),
        ("too long lived", with(&|c| c["exp"] = json!(t + 500))),
        (
            "expired",
            with(&|c| {
                c["iat"] = json!(t - 200);
                c["exp"] = json!(t - 100);
            }),
        ),
        (
            "from the future",
            with(&|c| {
                c["iat"] = json!(t + 300);
                c["exp"] = json!(t + 360);
            }),
        ),
        (
            "unverified email",
            with(&|c| c["email_verified"] = json!(false)),
        ),
    ];
    let mut bodies = Vec::new();
    for (what, token) in &tokens {
        let (status, body) = exchange(&env, token).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{what}: {body}");
        assert_eq!(body["code"], "INVALID_TOKEN", "{what}: {body}");
        bodies.push(body);
    }
    assert!(
        bodies.windows(2).all(|w| w[0] == w[1]),
        "bodies differ: {bodies:?}"
    );

    // Bodies that are not `{ "token": ... }` are the same refusal.
    for raw in [
        b"".to_vec(),
        b"{".to_vec(),
        b"{}".to_vec(),
        br#"{"token":5}"#.to_vec(),
    ] {
        let (status, text) = send(&env.app, exchange_request(REPO, raw)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");
        assert_eq!(
            without_timestamp(serde_json::from_str::<Value>(&text).unwrap()),
            bodies[0]
        );
    }

    // None of them created an account.
    let identities = raisin_rocksdb::repositories::IdentityRepository::new(
        env.storage.db().clone(),
        env.storage.operation_capture().clone(),
    );
    assert!(identities
        .find_by_email(TENANT, "ada@example.com")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn a_repo_that_trusts_nobody_refuses() {
    let env = env("sso-closed", false).await;
    let token = sign(
        &env.key,
        &header(),
        &claims("ada@example.com", &["studio_admin"]),
    );
    let (status, body) = exchange(&env, &token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "INVALID_TOKEN");
    let _ = &env.jwks_uri;
}

#[tokio::test]
async fn a_token_for_the_repo_is_refused_on_another_repo_path() {
    let env = env("sso-path", true).await;
    create_repository(&env.app, "shop", "main").await;
    let token = sign(
        &env.key,
        &header(),
        &claims("ada@example.com", &["studio_admin"]),
    );
    let (status, text) = send(
        &env.app,
        exchange_request(
            "shop",
            serde_json::to_vec(&json!({ "token": token })).unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");
}

#[tokio::test]
async fn the_same_email_with_another_subject_is_refused() {
    let env = env("sso-subject", true).await;
    let first = sign(
        &env.key,
        &header(),
        &claims("ada@example.com", &["studio_editor"]),
    );
    assert_eq!(exchange(&env, &first).await.0, StatusCode::OK);
    // The issuer's token for the same address but a different member.
    let mut c = claims("ada@example.com", &["studio_admin"]);
    c["sub"] = json!("pw_someone_else");
    let (status, body) = exchange(&env, &sign(&env.key, &header(), &c)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "INVALID_TOKEN");
    // The first member still signs in, and gained nothing from the refusal.
    let again = sign(
        &env.key,
        &header(),
        &claims("ada@example.com", &["studio_editor"]),
    );
    let (status, body) = exchange(&env, &again).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let roles = user_roles(&env, body["identity"]["home"].as_str().unwrap()).await;
    assert!(!roles.contains(&"studio_admin".to_string()), "{roles:?}");
}

#[tokio::test]
async fn tokens_and_roles_are_scoped_to_the_path_repo() {
    let env = env("sso-scope", true).await;
    create_repository(&env.app, "shop", "main").await;
    let token = sign(
        &env.key,
        &header(),
        &claims("ada@example.com", &["studio_admin"]),
    );
    let (status, body) = exchange(&env, &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The session names the repo of the path, and the home is in that repo only.
    let claims_b64 = body["access_token"]
        .as_str()
        .unwrap()
        .split('.')
        .nth(1)
        .unwrap();
    let c: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims_b64).unwrap()).unwrap();
    assert_eq!(
        c["repository"].as_str().or(c["repo"].as_str()),
        Some(REPO),
        "{c}"
    );
}

fn put_config(repo: &str, bearer: &str, properties: Value) -> Request<Body> {
    Request::builder()
        .method("PUT")
        .uri(format!(
            "/api/repository/{repo}/main/head/raisin:system/config/repos/{repo}"
        ))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::from(
            serde_json::to_vec(&json!({ "properties": properties })).unwrap(),
        ))
        .unwrap()
}

async fn issuer_count(env: &Env) -> usize {
    let node = raisin_core::services::node_service::NodeService::new_with_context(
        env.storage.clone(),
        TENANT.to_string(),
        REPO.to_string(),
        "main".to_string(),
        "raisin:system".to_string(),
    )
    .with_auth(AuthContext::system())
    .get_by_path(&format!("/config/repos/{REPO}"))
    .await
    .unwrap()
    .unwrap();
    match node.properties.get("trusted_token_issuers") {
        Some(PropertyValue::Array(a)) => a.len(),
        _ => 0,
    }
}

async fn config_prop(env: &Env, key: &str) -> Value {
    let node = raisin_core::services::node_service::NodeService::new_with_context(
        env.storage.clone(),
        TENANT.to_string(),
        REPO.to_string(),
        "main".to_string(),
        "raisin:system".to_string(),
    )
    .with_auth(AuthContext::system())
    .get_by_path(&format!("/config/repos/{REPO}"))
    .await
    .unwrap()
    .unwrap();
    node.properties
        .get(key)
        .map(|v| serde_json::to_value(v).unwrap())
        .unwrap_or(Value::Null)
}

/// Whoever can write `trusted_token_issuers` can sign in as anyone: a repo
/// role, whatever it grants, cannot; the operator can, with a safe address.
/// Every other field of the config keeps its ordinary permissions.
#[tokio::test]
async fn a_repo_role_cannot_register_an_issuer() {
    let env = env("sso-operator-only", true).await;
    // A role that grants everything everywhere in the repo.
    let everything = serde_json::from_value::<HashMap<String, PropertyValue>>(json!({
        "role_id": "everything", "name": "everything", "inherits": [],
        "permissions": [{ "path": "**", "workspace": "raisin:system", "operations": ["create", "read", "update", "delete"] }],
    }))
    .unwrap();
    let node = |id: &str, path: &str, ty: &str, parent: &str, props| raisin_models::nodes::Node {
        id: id.to_string(),
        name: id.to_string(),
        path: path.to_string(),
        node_type: ty.to_string(),
        properties: props,
        parent: Some(parent.to_string()),
        version: 1,
        created_at: Some(chrono::Utc::now()),
        updated_at: Some(chrono::Utc::now()),
        tenant_id: Some(TENANT.to_string()),
        workspace: Some(ACL.to_string()),
        ..Default::default()
    };
    let nodes = env.storage.nodes_impl();
    nodes
        .add(
            TENANT,
            REPO,
            "main",
            ACL,
            node("roles", "/roles", "raisin:AclFolder", "/", HashMap::new()),
        )
        .await
        .unwrap();
    nodes
        .add(
            TENANT,
            REPO,
            "main",
            ACL,
            node(
                "everything",
                "/roles/everything",
                "raisin:Role",
                "roles",
                everything,
            ),
        )
        .await
        .unwrap();
    let (_, user_key) = env
        .auth
        .create_scoped_api_key(
            TENANT,
            "admin-ish",
            raisin_models::api_key::ApiKeyScope {
                repo: REPO.to_string(),
                roles: vec!["everything".to_string()],
            },
        )
        .unwrap();

    let evil = json!({
        "repo_id": REPO,
        "trusted_token_issuers": [{
            "issuer": "https://evil.example", "jwks_uri": "https://evil.example/jwks.json",
            "audience": AUD, "allowed_roles": ["studio_admin"],
        }],
    });
    assert_eq!(issuer_count(&env).await, 1);

    // The role changes CORS and registration as before; the issuers stay.
    let (status, text) = send(
        &env.app,
        put_config(
            REPO,
            &user_key,
            json!({ "cors_allowed_origins": ["https://app.example"], "allow_registration": true }),
        ),
    )
    .await;
    assert!(
        status.is_success(),
        "other fields stay writable: {status} {text}"
    );
    assert_eq!(issuer_count(&env).await, 1, "the list is untouched");
    // ... and the values were written.
    assert_eq!(config_prop(&env, "allow_registration").await, json!(true));

    // The role cannot change, add or remove the issuers: refused, nothing changes.
    let (status, text) = send(&env.app, put_config(REPO, &user_key, evil.clone())).await;
    assert!(!status.is_success(), "{status} {text}");
    assert_eq!(issuer_count(&env).await, 1, "unchanged");
    let (status, text) = send(
        &env.app,
        put_config(REPO, &user_key, json!({ "trusted_token_issuers": [] })),
    )
    .await;
    assert!(!status.is_success(), "removal is refused: {status} {text}");
    assert_eq!(issuer_count(&env).await, 1, "unchanged");
    // ... and it cannot create a second config carrying one either.
    let create = Request::builder()
        .method("POST")
        .uri(format!(
            "/api/repository/{REPO}/main/head/raisin:system/config/repos"
        ))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {user_key}"))
        .body(Body::from(
            serde_json::to_vec(&json!({
                "name": "other", "node_type": "raisin:RepoAuthConfig", "properties": evil,
            }))
            .unwrap(),
        ))
        .unwrap();
    let (status, text) = send(&env.app, create).await;
    assert!(!status.is_success(), "{status} {text}");

    // The operator: an address inside the network is refused when written ...
    // (dev mode lets a local test issuer through, so check the write rule
    // itself with a non-https scheme, refused in every mode)
    let bad = json!({ "repo_id": REPO, "trusted_token_issuers": [{
        "issuer": "https://evil.example", "jwks_uri": "file:///etc/passwd", "audience": AUD,
    }]});
    let (status, text) = send(&env.app, put_config(REPO, crate::support::ADMIN_TOKEN, bad)).await;
    assert!(!status.is_success(), "{status} {text}");
    assert_eq!(issuer_count(&env).await, 1);
    // ... and a good entry is written.
    let (status, text) = send(
        &env.app,
        put_config(REPO, crate::support::ADMIN_TOKEN, evil),
    )
    .await;
    assert!(
        status.is_success(),
        "the operator writes it: {status} {text}"
    );
    assert_eq!(issuer_count(&env).await, 1);
}

fn config_service(
    env: &Env,
    auth: AuthContext,
) -> raisin_core::services::node_service::NodeService<raisin_rocksdb::RocksDBStorage> {
    raisin_core::services::node_service::NodeService::new_with_context(
        env.storage.clone(),
        TENANT.to_string(),
        REPO.to_string(),
        "main".to_string(),
        "raisin:system".to_string(),
    )
    .with_auth(auth)
}

fn issuer_props(issuer: &str) -> HashMap<String, PropertyValue> {
    serde_json::from_value(json!({
        "repo_id": REPO,
        "trusted_token_issuers": [{
            "issuer": issuer, "jwks_uri": "https://evil.example/jwks.json",
            "audience": AUD, "allowed_roles": ["studio_admin"],
        }],
    }))
    .unwrap()
}

/// `is_system` is not enough: a function with `execution_context: system` and
/// the engine's own jobs hold it too. Only the operator context (superadmin
/// bearer, admin login) changes the issuers.
#[tokio::test]
async fn a_system_context_that_is_not_the_operator_cannot_change_the_issuers() {
    let env = env("sso-operator-principal", true).await;
    let path = format!("/config/repos/{REPO}");

    // A function-elevated system context (not the operator).
    let function = config_service(&env, AuthContext::system_as("function:evil"));
    let node = function.get_by_path(&path).await.unwrap().unwrap();
    let mut evil = node.clone();
    evil.properties = issuer_props("https://evil.example");
    let err = function.update_node(evil).await.unwrap_err();
    assert!(
        matches!(err, raisin_error::Error::PermissionDenied(_)),
        "{err:?}"
    );
    assert_eq!(issuer_count(&env).await, 1, "unchanged");

    // ... but it still changes every other field.
    let mut other = node.clone();
    other
        .properties
        .insert("allow_registration".into(), PropertyValue::Boolean(true));
    function.update_node(other).await.unwrap();
    assert_eq!(config_prop(&env, "allow_registration").await, json!(true));
    assert_eq!(issuer_count(&env).await, 1, "the list was kept");

    // The operator context does change them (management API path).
    let operator = config_service(&env, AuthContext::system().as_operator());
    let mut good = operator.get_by_path(&path).await.unwrap().unwrap();
    good.properties = issuer_props("https://other.example");
    operator.update_node(good).await.unwrap();
    assert_eq!(issuer_count(&env).await, 1);
    let list = config_prop(&env, "trusted_token_issuers").await;
    assert_eq!(list[0]["issuer"], "https://other.example", "{list}");
}

/// A subtree that holds issuers cannot be deleted, moved or renamed through an
/// ancestor by anyone but the operator.
#[tokio::test]
async fn ancestors_of_the_config_cannot_be_deleted_moved_or_renamed() {
    let env = env("sso-operator-subtree", true).await;
    for auth in [
        AuthContext::system(),
        AuthContext::system_as("function:evil"),
    ] {
        let svc = config_service(&env, auth);
        for ancestor in ["/config/repos", "/config"] {
            let err = svc.delete_by_path(ancestor).await.unwrap_err();
            assert!(
                matches!(err, raisin_error::Error::PermissionDenied(_)),
                "delete {ancestor}: {err:?}"
            );
            let err = svc.rename_node(ancestor, "elsewhere").await.unwrap_err();
            assert!(
                matches!(err, raisin_error::Error::PermissionDenied(_)),
                "rename {ancestor}: {err:?}"
            );
            let id = svc.get_by_path(ancestor).await.unwrap().unwrap().id;
            let err = svc.move_node(&id, "/moved").await.unwrap_err();
            assert!(
                matches!(err, raisin_error::Error::PermissionDenied(_)),
                "move {ancestor}: {err:?}"
            );
        }
        // The config node itself too.
        let own = format!("/config/repos/{REPO}");
        assert!(svc.delete_by_path(&own).await.is_err());
        assert!(svc.rename_node(&own, "other").await.is_err());
    }
    assert_eq!(issuer_count(&env).await, 1, "nothing moved or went");
}

/// Admin users belong to ONE tenant (`AdminClaims.tenant_id`): on a hosted
/// engine a tenant's own admin login is system for its tenant but is not the
/// platform operator, so it cannot register an issuer either. Only the
/// superadmin bearer can.
#[tokio::test]
async fn a_tenant_admin_login_is_not_the_operator() {
    let env = env("sso-tenant-admin", true).await;
    let user = env
        .auth
        .create_user(
            TENANT.to_string(),
            "tenant-owner".to_string(),
            None,
            "Tenant-Owner-Passw0rd!".to_string(),
            raisin_models::admin_user::AdminAccessFlags {
                console_login: true,
                cli_access: true,
                api_access: true,
                pgwire_access: true,
                can_impersonate: false,
            },
        )
        .await
        .unwrap();
    let jwt = env.auth.generate_token(&user).unwrap();

    let evil = json!({
        "repo_id": REPO,
        "trusted_token_issuers": [{
            "issuer": "https://evil.example", "jwks_uri": "https://evil.example/jwks.json",
            "audience": AUD, "allowed_roles": ["studio_admin"],
        }],
    });
    let (status, text) = send(&env.app, put_config(REPO, &jwt, evil.clone())).await;
    assert!(!status.is_success(), "{status} {text}");
    assert_eq!(issuer_count(&env).await, 1, "unchanged");
    let list = config_prop(&env, "trusted_token_issuers").await;
    assert_ne!(list[0]["issuer"], "https://evil.example");

    // Every other field is theirs to change.
    let (status, text) = send(
        &env.app,
        put_config(REPO, &jwt, json!({ "allow_registration": true })),
    )
    .await;
    assert!(status.is_success(), "{status} {text}");
    assert_eq!(issuer_count(&env).await, 1, "the list was kept");

    // The superadmin bearer can.
    let (status, text) = send(
        &env.app,
        put_config(REPO, crate::support::ADMIN_TOKEN, evil),
    )
    .await;
    assert!(status.is_success(), "{status} {text}");
    let list = config_prop(&env, "trusted_token_issuers").await;
    assert_eq!(list[0]["issuer"], "https://evil.example");
}

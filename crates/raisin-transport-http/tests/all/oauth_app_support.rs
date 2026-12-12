#![cfg(all(feature = "storage-rocksdb", not(feature = "s3")))]

//! OAuth app clients: a native app signs a person in through the system browser
//! (authorization code + PKCE, resource `{issuer}/auth/{repo}`) and receives a
//! normal identity session.
//!
//! Covers both ways the person is identified: the built-in password form, and a
//! delegated sign-in page (`login_url`) that approves with the person's own
//! identity token at `POST /auth/{repo}/oauth/decision`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use raisin_models::auth::{AuthContext, Identity, LocalCredentials};
use raisin_models::nodes::properties::PropertyValue;
use raisin_rocksdb::repositories::IdentityRepository;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::support::{
    create_repository, create_workspace, fresh_storage, register_node_type, send, TENANT,
};

pub(crate) const REPO: &str = "studio";
pub(crate) const HOST: &str = "db.example.com";
pub(crate) const CLIENT: &str = "studio-desktop";
pub(crate) const REDIRECT: &str = "mstudio://oauth/callback";
pub(crate) const RESOURCE: &str = "https://db.example.com/auth/studio";
pub(crate) const PAGE: &str = "https://studio.example.test/oauth/consent";
pub(crate) const PAGE_ORIGIN: &str = "https://studio.example.test";
pub(crate) const ADA: &str = "ada@example.com";
pub(crate) const PASSWORD: &str = "correct horse battery staple";

pub(crate) struct Env {
    pub(crate) app: axum::Router,
    pub(crate) state: raisin_transport_http::state::AppState,
    pub(crate) storage: Arc<crate::support::TestStorage>,
    pub(crate) auth: Arc<raisin_rocksdb::AuthService>,
}

pub(crate) struct Config {
    /// Register the desktop app as an app client.
    pub(crate) app_client: bool,
    /// Delegate sign-in to a page.
    pub(crate) login_url: Option<&'static str>,
    /// CORS origins of the repo.
    pub(crate) origins: Vec<&'static str>,
    /// `app_approval_max_auth_age_seconds`, when the test sets one.
    pub(crate) max_auth_age: Option<i64>,
}

pub(crate) fn pkce() -> (String, String) {
    let verifier = URL_SAFE_NO_PAD.encode(nanoid::nanoid!(40).as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

pub(crate) async fn env(label: &str, cfg: Config) -> Env {
    let storage = fresh_storage(label);
    let auth = Arc::new(raisin_rocksdb::AuthService::new(
        raisin_rocksdb::AdminUserStore::new(storage.db().clone()),
        "http-oauth-app-jwt-secret".to_string(),
    ));
    let bin = Arc::new(raisin_binary::FilesystemBinaryStorage::new(
        "./.data/uploads",
        Some("/files".into()),
    ));
    let audit = Arc::new(storage.audit_repository());
    let adapter = Arc::new(raisin_core::RepoAuditAdapter::new(audit.clone()));
    let ws_svc =
        Arc::new(raisin_core::services::workspace_service::WorkspaceService::new(storage.clone()));
    let (app, state) = raisin_transport_http::router_with_bin_and_audit(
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
    for node_type in [
        "raisin:Folder",
        "raisin:AclFolder",
        "raisin:RepoAuthConfig",
        "raisin:User",
        "raisin:OneTimeToken",
    ] {
        register_node_type(&storage, REPO, "main", node_type).await;
    }
    for ws in ["raisin:system", "raisin:access_control"] {
        create_workspace(&app, REPO, ws).await;
    }

    // The repo's auth config.
    let mut props = HashMap::new();
    props.insert("repo_id".to_string(), PropertyValue::String(REPO.into()));
    if cfg.app_client {
        props.insert(
            "app_clients".to_string(),
            PropertyValue::Array(vec![serde_json::from_value(json!({
                "client_id": CLIENT,
                "client_name": "Studio",
                "redirect_uris": [REDIRECT],
            }))
            .unwrap()]),
        );
    }
    if let Some(url) = cfg.login_url {
        props.insert("login_url".to_string(), PropertyValue::String(url.into()));
    }
    if let Some(n) = cfg.max_auth_age {
        props.insert(
            "app_approval_max_auth_age_seconds".to_string(),
            PropertyValue::Integer(n),
        );
    }
    props.insert(
        "cors_allowed_origins".to_string(),
        PropertyValue::Array(
            cfg.origins
                .iter()
                .map(|o| PropertyValue::String((*o).to_string()))
                .collect(),
        ),
    );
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

    // Ada, with a password.
    let mut ada = Identity::new("id-ada".into(), TENANT.into(), ADA.into());
    ada.email_verified = true;
    ada.local_credentials = Some(LocalCredentials::new(
        raisin_auth::password::hash_password(PASSWORD)
            .await
            .unwrap(),
    ));
    IdentityRepository::new(storage.db().clone(), storage.operation_capture().clone())
        .upsert(TENANT, &ada, "test")
        .await
        .unwrap();

    Env {
        app,
        state,
        storage,
        auth,
    }
}

pub(crate) fn app_only() -> Config {
    Config {
        app_client: true,
        login_url: None,
        origins: vec![],
        max_auth_age: None,
    }
}

pub(crate) fn delegated() -> Config {
    Config {
        app_client: true,
        login_url: Some(PAGE),
        origins: vec![PAGE_ORIGIN],
        max_auth_age: None,
    }
}

pub(crate) fn authorize_uri(
    client: &str,
    redirect: &str,
    challenge: Option<&str>,
    resource: &str,
) -> String {
    let mut uri = format!(
        "/authorize?response_type=code&client_id={client}&redirect_uri={}&state=st-1\
         &resource={}&device_name={}",
        urlencoding::encode(redirect),
        urlencoding::encode(resource),
        urlencoding::encode("Ada's Mac"),
    );
    if let Some(c) = challenge {
        uri.push_str(&format!("&code_challenge={c}&code_challenge_method=S256"));
    }
    uri
}

pub(crate) async fn get(env: &Env, uri: &str) -> axum::response::Response {
    use tower::ServiceExt;
    env.app
        .clone()
        .oneshot(
            Request::builder()
                .uri(uri)
                .header("host", HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

pub(crate) async fn body_text(resp: axum::response::Response) -> String {
    use http_body_util::BodyExt;
    String::from_utf8_lossy(&resp.into_body().collect().await.unwrap().to_bytes()).to_string()
}

pub(crate) async fn body_json(resp: axum::response::Response) -> Value {
    serde_json::from_str(&body_text(resp).await).unwrap_or(Value::Null)
}

pub(crate) fn location(resp: &axum::response::Response) -> String {
    resp.headers()
        .get("location")
        .expect("a redirect")
        .to_str()
        .unwrap()
        .to_string()
}

pub(crate) fn query_of(url: &str, key: &str) -> Option<String> {
    url::Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.to_string())
}

pub(crate) async fn post_form(env: &Env, uri: &str, form: String) -> axum::response::Response {
    use tower::ServiceExt;
    env.app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("host", HOST)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap()
}

pub(crate) async fn post_json(
    env: &Env,
    uri: &str,
    bearer: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("host", HOST)
        .header("content-type", "application/json");
    if let Some(t) = bearer {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let (status, text) = send(&env.app, req.body(Body::from(body.to_string())).unwrap()).await;
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

/// Redeem `code` at `/token`.
pub(crate) async fn token(
    env: &Env,
    code: &str,
    verifier: Option<&str>,
    redirect: &str,
) -> (StatusCode, Value) {
    let mut form = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&client_id={CLIENT}",
        urlencoding::encode(code),
        urlencoding::encode(redirect),
    );
    if let Some(v) = verifier {
        form.push_str(&format!("&code_verifier={v}"));
    }
    let resp = post_form(env, "/token", form).await;
    (resp.status(), body_json(resp).await)
}

/// The built-in form: GET it, POST the password, return the code.
pub(crate) async fn code_through_the_form(env: &Env, challenge: &str) -> String {
    let resp = get(
        env,
        &authorize_uri(CLIENT, REDIRECT, Some(challenge), RESOURCE),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_text(resp).await;
    assert!(html.contains("full access"), "consent must say so: {html}");

    let form = format!(
        "response_type=code&client_id={CLIENT}&redirect_uri={}&state=st-1&resource={}\
         &code_challenge={challenge}&code_challenge_method=S256&repo={REPO}&device_name={}\
         &email={}&password={}",
        urlencoding::encode(REDIRECT),
        urlencoding::encode(RESOURCE),
        urlencoding::encode("Ada's Mac"),
        urlencoding::encode(ADA),
        urlencoding::encode(PASSWORD),
    );
    let resp = post_form(env, "/authorize", form).await;
    assert!(resp.status().is_redirection(), "{}", resp.status());
    let to = location(&resp);
    assert!(to.starts_with(REDIRECT), "{to}");
    assert_eq!(
        query_of(&to, "state").as_deref(),
        Some("st-1"),
        "state passes through"
    );
    query_of(&to, "code").expect("a code")
}

pub(crate) async fn authed_get(env: &Env, uri: &str, bearer: &str) -> (StatusCode, Value) {
    let (s, t) = send(
        &env.app,
        Request::builder()
            .uri(uri)
            .header("host", HOST)
            .header("authorization", format!("Bearer {bearer}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    (s, serde_json::from_str(&t).unwrap_or(Value::Null))
}

/// A browser sign-in of Ada at `repo` (what Studio holds), returning its access token.
pub(crate) async fn browser_token(env: &Env, repo: &str) -> String {
    let (status, body) = post_json(
        env,
        &format!("/auth/{repo}/login"),
        None,
        json!({ "email": ADA, "password": PASSWORD }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["access_token"].as_str().unwrap().to_string()
}

/// GET /authorize, expecting the redirect to the page, and return the handle.
pub(crate) async fn handle_from_authorize(env: &Env, challenge: &str) -> String {
    let resp = get(
        env,
        &authorize_uri(CLIENT, REDIRECT, Some(challenge), RESOURCE),
    )
    .await;
    assert!(resp.status().is_redirection(), "{}", resp.status());
    let to = location(&resp);
    assert!(to.starts_with(PAGE), "{to}");
    query_of(&to, "request").expect("an opaque request handle")
}

pub(crate) fn decision(handle: &str, what: &str) -> Value {
    json!({ "request": handle, "decision": what })
}

/// Overwrite the repo's `app_clients` list (empty = the app was delisted).
pub(crate) async fn set_app_clients(env: &Env, listed: bool) {
    let value = if listed {
        PropertyValue::Array(vec![serde_json::from_value(json!({
            "client_id": CLIENT,
            "client_name": "Studio",
            "redirect_uris": [REDIRECT],
        }))
        .unwrap()])
    } else {
        PropertyValue::Array(vec![])
    };
    raisin_core::services::node_service::NodeService::new_with_context(
        env.storage.clone(),
        TENANT.to_string(),
        REPO.to_string(),
        "main".to_string(),
        "raisin:system".to_string(),
    )
    .with_auth(AuthContext::system().as_operator())
    .update_property_by_path(&format!("/config/repos/{REPO}"), "app_clients", value)
    .await
    .expect("rewrite app_clients");
}

/// A delegated sign-in end to end: the page approves with `approver`, the app
/// redeems the code. Returns the `/token` body (an app session's tokens).
pub(crate) async fn app_session_via_page(env: &Env, approver: &str) -> Value {
    let (verifier, challenge) = pkce();
    let handle = handle_from_authorize(env, &challenge).await;
    let (s, out) = post_json(
        env,
        &format!("/auth/{REPO}/oauth/decision"),
        Some(approver),
        decision(&handle, "approve"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{out}");
    let code = query_of(out["redirect_to"].as_str().unwrap(), "code").unwrap();
    let (s, body) = token(env, &code, Some(&verifier), REDIRECT).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    body
}

/// Replace the listed app client's redirect URIs.
pub(crate) async fn set_app_redirects(env: &Env, uris: &[&str]) {
    let value = PropertyValue::Array(vec![serde_json::from_value(json!({
        "client_id": CLIENT,
        "client_name": "Studio",
        "redirect_uris": uris,
    }))
    .unwrap()]);
    raisin_core::services::node_service::NodeService::new_with_context(
        env.storage.clone(),
        TENANT.to_string(),
        REPO.to_string(),
        "main".to_string(),
        "raisin:system".to_string(),
    )
    .with_auth(AuthContext::system().as_operator())
    .update_property_by_path(&format!("/config/repos/{REPO}"), "app_clients", value)
    .await
    .expect("rewrite redirects");
}

/// Take the repo's auth config node away (what a failed or lagging read looks
/// like to the engine) and return it so it can be put back.
pub(crate) async fn remove_config(env: &Env) -> raisin_models::nodes::Node {
    let svc = raisin_core::services::node_service::NodeService::new_with_context(
        env.storage.clone(),
        TENANT.to_string(),
        REPO.to_string(),
        "main".to_string(),
        "raisin:system".to_string(),
    )
    .with_auth(AuthContext::system().as_operator());
    let node = svc
        .get_by_path(&format!("/config/repos/{REPO}"))
        .await
        .unwrap()
        .expect("the config node");
    assert!(svc.delete(&node.id).await.unwrap());
    node
}

pub(crate) async fn restore_config(env: &Env, mut node: raisin_models::nodes::Node) {
    node.id = String::new();
    raisin_core::services::node_service::NodeService::new_with_context(
        env.storage.clone(),
        TENANT.to_string(),
        REPO.to_string(),
        "main".to_string(),
        "raisin:system".to_string(),
    )
    .with_auth(AuthContext::system().as_operator())
    .add_deep_node("/config/repos", node)
    .await
    .expect("restore the config");
}

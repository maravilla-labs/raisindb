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

const REPO: &str = "studio";
const HOST: &str = "db.example.com";
const CLIENT: &str = "studio-desktop";
const REDIRECT: &str = "mstudio://oauth/callback";
const RESOURCE: &str = "https://db.example.com/auth/studio";
const PAGE: &str = "https://studio.example.test/oauth/consent";
const PAGE_ORIGIN: &str = "https://studio.example.test";
const ADA: &str = "ada@example.com";
const PASSWORD: &str = "correct horse battery staple";

struct Env {
    app: axum::Router,
    auth: Arc<raisin_rocksdb::AuthService>,
}

struct Config {
    /// Register the desktop app as an app client.
    app_client: bool,
    /// Delegate sign-in to a page.
    login_url: Option<&'static str>,
    /// CORS origins of the repo.
    origins: Vec<&'static str>,
}

fn pkce() -> (String, String) {
    let verifier = URL_SAFE_NO_PAD.encode(nanoid::nanoid!(40).as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

async fn env(label: &str, cfg: Config) -> Env {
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

    Env { app, auth }
}

fn app_only() -> Config {
    Config {
        app_client: true,
        login_url: None,
        origins: vec![],
    }
}

fn delegated() -> Config {
    Config {
        app_client: true,
        login_url: Some(PAGE),
        origins: vec![PAGE_ORIGIN],
    }
}

fn authorize_uri(client: &str, redirect: &str, challenge: Option<&str>, resource: &str) -> String {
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

async fn get(env: &Env, uri: &str) -> axum::response::Response {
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

async fn body_text(resp: axum::response::Response) -> String {
    use http_body_util::BodyExt;
    String::from_utf8_lossy(&resp.into_body().collect().await.unwrap().to_bytes()).to_string()
}

async fn body_json(resp: axum::response::Response) -> Value {
    serde_json::from_str(&body_text(resp).await).unwrap_or(Value::Null)
}

fn location(resp: &axum::response::Response) -> String {
    resp.headers()
        .get("location")
        .expect("a redirect")
        .to_str()
        .unwrap()
        .to_string()
}

fn query_of(url: &str, key: &str) -> Option<String> {
    url::Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.to_string())
}

async fn post_form(env: &Env, uri: &str, form: String) -> axum::response::Response {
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

async fn post_json(env: &Env, uri: &str, bearer: Option<&str>, body: Value) -> (StatusCode, Value) {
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
async fn token(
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
async fn code_through_the_form(env: &Env, challenge: &str) -> String {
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

async fn authed_get(env: &Env, uri: &str, bearer: &str) -> (StatusCode, Value) {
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
async fn browser_token(env: &Env, repo: &str) -> String {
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

// ---------------------------------------------------------------------------
// The full flow through the built-in form
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_app_gets_a_normal_identity_session() {
    let env = env("app-session", app_only()).await;
    let (verifier, challenge) = pkce();
    let code = code_through_the_form(&env, &challenge).await;

    let (status, body) = token(&env, &code, Some(&verifier), REDIRECT).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["token_type"], "Bearer");
    assert_eq!(body["identity"]["email"], ADA);
    let access = body["access_token"].as_str().unwrap().to_string();
    let refresh = body["refresh_token"].as_str().unwrap().to_string();

    // A login token: no audience, so the validator the WebSocket handshake and
    // the identity routes share accepts it, and it names the repo.
    let claims = env
        .auth
        .validate_user_token(&access)
        .expect("a login token");
    assert_eq!(claims.sub, "id-ada");
    assert_eq!(claims.repository.as_deref(), Some(REPO));
    assert_eq!(claims.auth_strategy, "oauth_app");

    // The identity HTTP routes accept it.
    let (s, me) = authed_get(&env, &format!("/auth/{REPO}/me"), &access).await;
    assert_eq!(s, StatusCode::OK, "{me}");
    assert_eq!(me["email"], ADA);

    // It is in the session list, labelled, and current.
    let (s, list) = authed_get(&env, "/auth/sessions", &access).await;
    assert_eq!(s, StatusCode::OK, "{list}");
    let mine = &list["sessions"][0];
    assert_eq!(mine["auth_strategy"], "oauth_app");
    assert_eq!(mine["device_name"], "Studio on Ada's Mac");
    assert_eq!(mine["is_current"], true);

    // It refreshes at the identity endpoint, and rotates.
    let (s, refreshed) = post_json(
        &env,
        &format!("/auth/{REPO}/refresh"),
        None,
        json!({ "refresh_token": refresh }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{refreshed}");
    let rotated = refreshed["refresh_token"].as_str().unwrap().to_string();
    assert_ne!(rotated, refresh);
    assert!(env
        .auth
        .validate_user_token(refreshed["access_token"].as_str().unwrap())
        .is_ok());

    // Revoking the session ends the next refresh.
    let sid = mine["id"].as_str().unwrap();
    let (s, _) = send(
        &env.app,
        Request::builder()
            .method("DELETE")
            .uri(format!("/auth/sessions/{sid}"))
            .header("host", HOST)
            .header("authorization", format!("Bearer {access}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, after) = post_json(
        &env,
        &format!("/auth/{REPO}/refresh"),
        None,
        json!({ "refresh_token": rotated }),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{after}");
}

/// Refresh is the identity endpoint's: it rotates, and a duplicate of the
/// rotation that just happened (a page and its parallel requests) is a GRACE
/// answer that carries no new credential. The replay-after-grace behaviour
/// (reuse revokes the session) is the identity refresh's own, shared with
/// browser logins, and is not re-tested here.
#[tokio::test]
async fn an_app_session_rotates_through_the_identity_refresh() {
    let env = env("app-refresh-rotation", app_only()).await;
    let (verifier, challenge) = pkce();
    let code = code_through_the_form(&env, &challenge).await;
    let (_, body) = token(&env, &code, Some(&verifier), REDIRECT).await;
    let first = body["refresh_token"].as_str().unwrap().to_string();

    let uri = format!("/auth/{REPO}/refresh");
    let (s, second) = post_json(&env, &uri, None, json!({ "refresh_token": first })).await;
    assert_eq!(s, StatusCode::OK, "{second}");
    let rotated = second["refresh_token"].as_str().unwrap();
    assert_ne!(rotated, first);
    assert!(
        second.get("grace").is_none(),
        "a real rotation is not a grace answer"
    );

    let (s, dup) = post_json(&env, &uri, None, json!({ "refresh_token": first })).await;
    assert_eq!(s, StatusCode::OK, "{dup}");
    assert_eq!(dup["grace"], true);
    assert_eq!(
        dup["refresh_token"],
        first.as_str(),
        "no new credential in a grace answer"
    );

    // The rotated token keeps working.
    let (s, third) = post_json(&env, &uri, None, json!({ "refresh_token": rotated })).await;
    assert_eq!(s, StatusCode::OK, "{third}");
}

// ---------------------------------------------------------------------------
// The code and PKCE
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_code_redeems_once() {
    let env = env("app-code-once", app_only()).await;
    let (verifier, challenge) = pkce();
    let code = code_through_the_form(&env, &challenge).await;
    assert_eq!(
        token(&env, &code, Some(&verifier), REDIRECT).await.0,
        StatusCode::OK
    );
    let (s, body) = token(&env, &code, Some(&verifier), REDIRECT).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_grant", "{body}");
}

#[tokio::test]
async fn pkce_is_required_and_verified() {
    let env = env("app-pkce", app_only()).await;

    // No challenge at authorize.
    let resp = get(&env, &authorize_uri(CLIENT, REDIRECT, None, RESOURCE)).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["error"], "invalid_request");

    // A wrong verifier, and none at all, at the token endpoint.
    let (verifier, challenge) = pkce();
    let code = code_through_the_form(&env, &challenge).await;
    let (_, other) = pkce();
    let (s, body) = token(&env, &code, Some(&other), REDIRECT).await;
    assert_eq!(
        (s, body["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid_grant"))
    );
    let code = code_through_the_form(&env, &challenge).await;
    assert_eq!(
        token(&env, &code, None, REDIRECT).await.0,
        StatusCode::BAD_REQUEST
    );
    // The right one still works on a fresh code.
    let code = code_through_the_form(&env, &challenge).await;
    assert_eq!(
        token(&env, &code, Some(&verifier), REDIRECT).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn the_redirect_uri_matches_exactly() {
    let env = env("app-redirect", app_only()).await;
    let (verifier, challenge) = pkce();
    for wrong in [
        "mstudio://oauth/callback/",
        "mstudio://oauth/other",
        "https://evil.example/cb",
    ] {
        let resp = get(
            &env,
            &authorize_uri(CLIENT, wrong, Some(&challenge), RESOURCE),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{wrong}");
        assert!(
            !resp.headers().contains_key("location"),
            "never redirect to {wrong}"
        );
    }
    // And at the token endpoint the redirect must be the one the code was bound to.
    let code = code_through_the_form(&env, &challenge).await;
    let (s, _) = token(&env, &code, Some(&verifier), "mstudio://oauth/other").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

// ---------------------------------------------------------------------------
// Who may ask
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_dynamically_registered_client_cannot_get_an_app_session() {
    let env = env("app-dcr-refused", app_only()).await;
    let (status, reg) = post_json(
        &env,
        "/register",
        None,
        json!({
            "redirect_uris": ["http://127.0.0.1:9000/cb"],
            "token_endpoint_auth_method": "none",
            "client_name": "Studio",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{reg}");
    let dcr = reg["client_id"].as_str().unwrap();
    let (_, challenge) = pkce();
    let resp = get(
        &env,
        &authorize_uri(dcr, "http://127.0.0.1:9000/cb", Some(&challenge), RESOURCE),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["error"], "unauthorized_client");

    // Nor can it claim the app client's name: only the configured id counts.
    let resp = get(
        &env,
        &authorize_uri("studio-desktop-2", REDIRECT, Some(&challenge), RESOURCE),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_repo_without_app_clients_refuses_every_app_sign_in() {
    let env = env(
        "app-none-configured",
        Config {
            app_client: false,
            login_url: None,
            origins: vec![],
        },
    )
    .await;
    let (_, challenge) = pkce();
    let resp = get(
        &env,
        &authorize_uri(CLIENT, REDIRECT, Some(&challenge), RESOURCE),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["error"], "unauthorized_client");
}

#[tokio::test]
async fn the_resource_must_be_on_this_issuers_origin() {
    let env = env("app-origin", app_only()).await;
    let (_, challenge) = pkce();
    let resp = get(
        &env,
        &authorize_uri(
            CLIENT,
            REDIRECT,
            Some(&challenge),
            "https://evil.example/auth/studio",
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["error"], "invalid_target");
}

/// The regression guard for the other kind of grant: an MCP token is still
/// bound to its resource and still refused as a login token.
#[tokio::test]
async fn an_mcp_token_is_still_not_a_login_token() {
    let env = env("app-mcp-regression", app_only()).await;
    let grant = raisin_auth::authserver::TokenGrant {
        identity_id: "id-ada".into(),
        email: ADA.into(),
        tenant_id: TENANT.into(),
        repository: REPO.into(),
        branch: "main".into(),
        audience: "https://db.example.com/mcp/studio/main/assistant".into(),
        scope: "reader".into(),
        client_id: "client_x".into(),
    };
    let (mcp, _) = env.auth.mint_oauth_access_token(&grant).unwrap();
    let err = env.auth.validate_user_token(&mcp).unwrap_err().to_string();
    assert!(err.contains("Resource-bound"), "{err}");
    // And the identity routes treat it as no login at all.
    let (s, _) = authed_get(&env, "/auth/sessions", &mcp).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

// ---------------------------------------------------------------------------
// The delegated sign-in page
// ---------------------------------------------------------------------------

/// GET /authorize, expecting the redirect to the page, and return the handle.
async fn handle_from_authorize(env: &Env, challenge: &str) -> String {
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

fn decision(handle: &str, what: &str) -> Value {
    json!({ "request": handle, "decision": what })
}

#[tokio::test]
async fn a_delegated_sign_in_binds_the_code_to_the_identity_that_approved() {
    let env = env("app-delegated", delegated()).await;
    let (verifier, challenge) = pkce();
    let handle = handle_from_authorize(&env, &challenge).await;
    // The handle reveals none of the request.
    assert!(!handle.contains("studio-desktop") && !handle.contains("mstudio"));

    // The page can ask what it is approving.
    let resp = get(
        &env,
        &format!(
            "/auth/{REPO}/oauth/request?request={}",
            urlencoding::encode(&handle)
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let info = body_json(resp).await;
    assert_eq!(info["client_name"], "Studio");
    assert_eq!(info["device_name"], "Studio on Ada's Mac");

    // Approve with Ada's own browser token.
    let studio = browser_token(&env, REPO).await;
    let (s, out) = post_json(
        &env,
        &format!("/auth/{REPO}/oauth/decision"),
        Some(&studio),
        decision(&handle, "approve"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{out}");
    let to = out["redirect_to"].as_str().unwrap();
    assert!(to.starts_with(REDIRECT), "{to}");
    assert_eq!(query_of(to, "state").as_deref(), Some("st-1"));
    let code = query_of(to, "code").unwrap();

    let (s, body) = token(&env, &code, Some(&verifier), REDIRECT).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let claims = env
        .auth
        .validate_user_token(body["access_token"].as_str().unwrap())
        .unwrap();
    assert_eq!(claims.sub, "id-ada", "bound to the approver");
    assert_eq!(claims.auth_strategy, "oauth_app");

    // One request, one decision.
    let (s, again) = post_json(
        &env,
        &format!("/auth/{REPO}/oauth/decision"),
        Some(&studio),
        decision(&handle, "approve"),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{again}");
}

#[tokio::test]
async fn denying_answers_access_denied_with_the_state() {
    let env = env("app-denied", delegated()).await;
    let (_, challenge) = pkce();
    let handle = handle_from_authorize(&env, &challenge).await;
    let studio = browser_token(&env, REPO).await;
    let (s, out) = post_json(
        &env,
        &format!("/auth/{REPO}/oauth/decision"),
        Some(&studio),
        decision(&handle, "deny"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{out}");
    let to = out["redirect_to"].as_str().unwrap();
    assert_eq!(query_of(to, "error").as_deref(), Some("access_denied"));
    assert_eq!(query_of(to, "state").as_deref(), Some("st-1"));
    assert!(query_of(to, "code").is_none());
}

#[tokio::test]
async fn the_decision_endpoint_refuses_the_wrong_caller_and_the_wrong_request() {
    let env = env("app-decision-refusals", delegated()).await;
    let (_, challenge) = pkce();
    let handle = handle_from_authorize(&env, &challenge).await;
    let uri = format!("/auth/{REPO}/oauth/decision");

    // No token, a garbage token.
    let (s, _) = post_json(&env, &uri, None, decision(&handle, "approve")).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = post_json(&env, &uri, Some("not-a-jwt"), decision(&handle, "approve")).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // An MCP token is not an identity token.
    let grant = raisin_auth::authserver::TokenGrant {
        identity_id: "id-ada".into(),
        email: ADA.into(),
        tenant_id: TENANT.into(),
        repository: REPO.into(),
        branch: "main".into(),
        audience: "https://db.example.com/mcp/studio/main/assistant".into(),
        scope: String::new(),
        client_id: "client_x".into(),
    };
    let (mcp, _) = env.auth.mint_oauth_access_token(&grant).unwrap();
    let (s, _) = post_json(&env, &uri, Some(&mcp), decision(&handle, "approve")).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // A real login, but for another repository.
    let elsewhere = browser_token(&env, "elsewhere").await;
    let (s, out) = post_json(&env, &uri, Some(&elsewhere), decision(&handle, "approve")).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{out}");

    // A tampered, truncated or foreign handle, and a bad decision.
    let studio = browser_token(&env, REPO).await;
    let mut tampered = handle.clone();
    tampered.replace_range(10..12, if &handle[10..12] == "AA" { "BB" } else { "AA" });
    for bad in [
        tampered.as_str(),
        &handle[..handle.len() / 2],
        "garbage",
        "",
    ] {
        let (s, out) = post_json(&env, &uri, Some(&studio), decision(bad, "approve")).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}: {out}");
    }
    let (s, _) = post_json(&env, &uri, Some(&studio), decision(&handle, "maybe")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // None of those used the request up: the real approval still works.
    let (s, out) = post_json(&env, &uri, Some(&studio), decision(&handle, "approve")).await;
    assert_eq!(s, StatusCode::OK, "{out}");

    // A handle made for this repo cannot be decided through another repo's path.
    let other = handle_from_authorize(&env, &challenge).await;
    let (s, _) = post_json(
        &env,
        "/auth/elsewhere/oauth/decision",
        Some(&elsewhere),
        decision(&other, "approve"),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_signed_out_approver_cannot_decide() {
    let env = env("app-decision-signed-out", delegated()).await;
    let (_, challenge) = pkce();
    let handle = handle_from_authorize(&env, &challenge).await;
    let studio = browser_token(&env, REPO).await;
    // The approver's session ends (logout) before the page decides.
    let (s, _) = send(
        &env.app,
        Request::builder()
            .method("POST")
            .uri("/auth/logout")
            .header("host", HOST)
            .header("authorization", format!("Bearer {studio}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = post_json(
        &env,
        &format!("/auth/{REPO}/oauth/decision"),
        Some(&studio),
        decision(&handle, "approve"),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_login_page_outside_the_cors_origins_is_not_used() {
    let env = env(
        "app-login-url-untrusted",
        Config {
            app_client: true,
            login_url: Some(PAGE),
            origins: vec!["https://someone-else.example.test"],
        },
    )
    .await;
    let (_, challenge) = pkce();
    let resp = get(
        &env,
        &authorize_uri(CLIENT, REDIRECT, Some(&challenge), RESOURCE),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!resp.headers().contains_key("location"));
}

#[tokio::test]
async fn a_delegating_repo_has_no_password_form() {
    let env = env("app-no-form", delegated()).await;
    let (_, challenge) = pkce();
    let form = format!(
        "response_type=code&client_id={CLIENT}&redirect_uri={}&state=s&resource={}\
         &code_challenge={challenge}&code_challenge_method=S256&repo={REPO}\
         &email={}&password={}",
        urlencoding::encode(REDIRECT),
        urlencoding::encode(RESOURCE),
        urlencoding::encode(ADA),
        urlencoding::encode(PASSWORD),
    );
    let resp = post_form(&env, "/authorize", form).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

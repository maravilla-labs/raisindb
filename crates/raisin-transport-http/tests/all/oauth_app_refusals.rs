#![cfg(all(feature = "storage-rocksdb", not(feature = "s3")))]

//! OAuth app clients: what is refused (who may ask, wrong callers, wrong requests).

use crate::oauth_app_support::*;
use crate::support::{send, TENANT};
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::json;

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
            max_auth_age: None,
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
            max_auth_age: None,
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

#![cfg(all(feature = "storage-rocksdb", not(feature = "s3")))]

//! OAuth app clients, security review: who may approve, what a delisting ends,
//! and the page and form hardening.

use crate::oauth_app_support::*;
use crate::support::TENANT;

use axum::http::StatusCode;
use serde_json::{json, Value};

const SECRET: &str = "http-oauth-app-jwt-secret";

/// `token` with its `token_type` claim replaced, re-signed with the test secret.
fn forged_impersonation(token: &str) -> String {
    use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
    let mut claims = decode::<Value>(
        token,
        &DecodingKey::from_secret(SECRET.as_bytes()),
        &Validation::default(),
    )
    .unwrap()
    .claims;
    claims["token_type"] = json!({
        "type": "impersonation",
        "target_identity_id": "id-ada",
        "admin_identity_id": "id-admin",
    });
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap()
}

fn decision_uri() -> String {
    format!("/auth/{REPO}/oauth/decision")
}

// ---------------------------------------------------------------------------
// Who may approve
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_fresh_sign_in_approves_and_a_stale_one_must_sign_in_again() {
    let mut cfg = delegated();
    cfg.max_auth_age = Some(1);
    let env = env("app-reauth", cfg).await;
    let (_, challenge) = pkce();
    let handle = handle_from_authorize(&env, &challenge).await;

    let tok = browser_token(&env, REPO).await;
    tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
    let (s, out) = post_json(
        &env,
        &decision_uri(),
        Some(&tok),
        decision(&handle, "approve"),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{out}");
    assert_eq!(out["error"], "reauth_required");
    assert_eq!(out["max_auth_age_seconds"], 1);

    // Signing in again is what makes it work, and the request was not used up.
    let fresh = browser_token(&env, REPO).await;
    let (s, out) = post_json(
        &env,
        &decision_uri(),
        Some(&fresh),
        decision(&handle, "approve"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{out}");
}

#[tokio::test]
async fn refreshing_does_not_make_an_old_session_recent() {
    let mut cfg = delegated();
    cfg.max_auth_age = Some(1);
    let env = env("app-reauth-refresh", cfg).await;
    let (_, challenge) = pkce();
    let handle = handle_from_authorize(&env, &challenge).await;

    let (_, login) = post_json(
        &env,
        &format!("/auth/{REPO}/login"),
        None,
        json!({ "email": ADA, "password": PASSWORD }),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
    let (s, renewed) = post_json(
        &env,
        &format!("/auth/{REPO}/refresh"),
        None,
        json!({ "refresh_token": login["refresh_token"] }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{renewed}");
    let newer = renewed["access_token"].as_str().unwrap();
    let (s, out) = post_json(
        &env,
        &decision_uri(),
        Some(newer),
        decision(&handle, "approve"),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{out}");
    assert_eq!(out["error"], "reauth_required");
}

#[tokio::test]
async fn an_app_session_cannot_approve_another_app() {
    let env = env("app-approver-app", delegated()).await;
    let page = browser_token(&env, REPO).await;
    let app = app_session_via_page(&env, &page).await;
    let app_token = app["access_token"].as_str().unwrap();

    let (_, challenge) = pkce();
    let handle = handle_from_authorize(&env, &challenge).await;
    let (s, out) = post_json(
        &env,
        &decision_uri(),
        Some(app_token),
        decision(&handle, "approve"),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{out}");
    assert_eq!(out["error"], "approver_not_allowed");
}

#[tokio::test]
async fn an_impersonation_token_cannot_approve() {
    let env = env("app-approver-impersonation", delegated()).await;
    let (_, challenge) = pkce();
    let handle = handle_from_authorize(&env, &challenge).await;
    let forged = forged_impersonation(&browser_token(&env, REPO).await);
    // The forgery is a valid token to the engine; only the approval refuses it.
    assert!(env.auth.validate_user_token(&forged).is_ok());
    let (s, out) = post_json(
        &env,
        &decision_uri(),
        Some(&forged),
        decision(&handle, "approve"),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{out}");
    assert_eq!(out["error"], "approver_not_allowed");
}

#[tokio::test]
async fn a_token_without_a_repository_cannot_approve() {
    let env = env("app-approver-repoless", delegated()).await;
    let (_, challenge) = pkce();
    let handle = handle_from_authorize(&env, &challenge).await;
    let (_, login) = post_json(
        &env,
        "/auth/login",
        None,
        json!({ "email": ADA, "password": PASSWORD }),
    )
    .await;
    let tok = login["access_token"].as_str().expect("a repo-less login");
    let (s, out) = post_json(
        &env,
        &decision_uri(),
        Some(tok),
        decision(&handle, "approve"),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{out}");
}

// ---------------------------------------------------------------------------
// Delisting ends the sessions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn delisting_an_app_ends_its_session_at_the_next_refresh() {
    let env = env("app-delist-refresh", delegated()).await;
    let page = browser_token(&env, REPO).await;
    let app = app_session_via_page(&env, &page).await;
    let refresh = app["refresh_token"].as_str().unwrap().to_string();
    let uri = format!("/auth/{REPO}/refresh");

    // Listed: the refresh works.
    let (s, ok) = post_json(&env, &uri, None, json!({ "refresh_token": refresh })).await;
    assert_eq!(s, StatusCode::OK, "{ok}");
    let rotated = ok["refresh_token"].as_str().unwrap().to_string();

    set_app_clients(&env, false).await;
    let (s, out) = post_json(&env, &uri, None, json!({ "refresh_token": rotated })).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{out}");
    // And the session is gone for good, even if the app is listed again.
    set_app_clients(&env, true).await;
    let (s, _) = post_json(&env, &uri, None, json!({ "refresh_token": rotated })).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // A browser session of the same person is untouched.
    let (s, _) = post_json(
        &env,
        &uri,
        None,
        json!({ "refresh_token": page_refresh(&env).await }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}

async fn page_refresh(env: &Env) -> String {
    let (_, login) = post_json(
        env,
        &format!("/auth/{REPO}/login"),
        None,
        json!({ "email": ADA, "password": PASSWORD }),
    )
    .await;
    login["refresh_token"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn delisting_between_authorize_and_decision_refuses_the_decision() {
    let env = env("app-delist-decision", delegated()).await;
    let (_, challenge) = pkce();
    let handle = handle_from_authorize(&env, &challenge).await;
    set_app_clients(&env, false).await;
    let tok = browser_token(&env, REPO).await;
    let (s, out) = post_json(
        &env,
        &decision_uri(),
        Some(&tok),
        decision(&handle, "approve"),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{out}");
    assert_eq!(out["error"], "unauthorized_client");
}

#[tokio::test]
async fn delisting_between_decision_and_token_refuses_the_code() {
    let env = env("app-delist-token", delegated()).await;
    let (verifier, challenge) = pkce();
    let handle = handle_from_authorize(&env, &challenge).await;
    let tok = browser_token(&env, REPO).await;
    let (s, out) = post_json(
        &env,
        &decision_uri(),
        Some(&tok),
        decision(&handle, "approve"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{out}");
    let code = query_of(out["redirect_to"].as_str().unwrap(), "code").unwrap();

    set_app_clients(&env, false).await;
    let (s, body) = token(&env, &code, Some(&verifier), REDIRECT).await;
    assert_ne!(s, StatusCode::OK, "{body}");
    assert!(body.get("access_token").is_none());
}

#[tokio::test]
async fn an_operator_can_end_every_session_of_an_app_at_once() {
    let env = env("app-revoke-client", delegated()).await;
    let page = browser_token(&env, REPO).await;
    let one = app_session_via_page(&env, &page).await;
    let two = app_session_via_page(&env, &page).await;
    let uri = format!("/auth/{REPO}/oauth/clients/{CLIENT}/revoke-sessions");

    // An identity user (the app itself, or the page) may not.
    let app_tok = one["access_token"].as_str().unwrap();
    for who in [app_tok, page.as_str()] {
        let (s, _) = post_json(&env, &uri, Some(who), json!({})).await;
        assert!(
            s == StatusCode::FORBIDDEN || s == StatusCode::UNAUTHORIZED,
            "{s}"
        );
    }

    // The operator may; the listing in the config is not needed.
    let (s, out) = post_json(&env, &uri, Some(crate::support::ADMIN_TOKEN), json!({})).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    assert_eq!(out["revoked"], 2);
    for session in [&one, &two] {
        let (s, _) = post_json(
            &env,
            &format!("/auth/{REPO}/refresh"),
            None,
            json!({ "refresh_token": session["refresh_token"] }),
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }
    // The browser session survives.
    let (s, _) = post_json(
        &env,
        &format!("/auth/{REPO}/refresh"),
        None,
        json!({ "refresh_token": page_refresh(&env).await }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}

// ---------------------------------------------------------------------------
// Pages, headers, the built-in form, the handle
// ---------------------------------------------------------------------------

fn assert_page_headers(resp: &axum::response::Response) {
    let h = resp.headers();
    assert_eq!(h["content-security-policy"], "frame-ancestors 'none'");
    assert_eq!(h["x-frame-options"], "DENY");
    assert_eq!(h["cache-control"], "no-store");
    assert_eq!(h["referrer-policy"], "no-referrer");
}

#[tokio::test]
async fn the_consent_page_and_the_redirect_to_the_page_are_not_framable_or_cached() {
    let env = env("app-headers-form", app_only()).await;
    let (_, challenge) = pkce();
    let resp = get(
        &env,
        &authorize_uri(CLIENT, REDIRECT, Some(&challenge), RESOURCE),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_page_headers(&resp);

    let env = env_delegated_headers().await;
    let resp = get(
        &env,
        &authorize_uri(CLIENT, REDIRECT, Some(&challenge), RESOURCE),
    )
    .await;
    assert!(resp.status().is_redirection());
    assert_page_headers(&resp);
}

async fn env_delegated_headers() -> Env {
    env("app-headers-delegate", delegated()).await
}

#[tokio::test]
async fn a_plain_http_login_page_is_refused_unless_it_is_on_loopback() {
    for (label, url, origin, works) in [
        (
            "app-http-remote",
            "http://studio.example.test/consent",
            "http://studio.example.test",
            false,
        ),
        (
            "app-ftp",
            "ftp://studio.example.test/consent",
            "ftp://studio.example.test",
            false,
        ),
        (
            "app-http-loopback",
            "http://localhost:5180/consent",
            "http://localhost:5180",
            true,
        ),
        (
            "app-http-loopback-ip",
            "http://127.0.0.1:5180/consent",
            "http://127.0.0.1:5180",
            true,
        ),
    ] {
        let env = env(
            label,
            Config {
                app_client: true,
                login_url: Some(url),
                origins: vec![origin],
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
        assert_eq!(
            resp.status().is_redirection(),
            works,
            "{url}: {}",
            resp.status()
        );
        if !works {
            assert!(!resp.headers().contains_key("location"), "{url}");
        }
    }
}

#[tokio::test]
async fn the_form_locks_out_by_the_tenant_policy_and_unknown_emails_cost_the_same() {
    let env = env("app-form-lockout", app_only()).await;
    let (_, challenge) = pkce();
    let form = |email: &str, password: &str| {
        format!(
            "response_type=code&client_id={CLIENT}&redirect_uri={}&state=s&resource={}\
             &code_challenge={challenge}&code_challenge_method=S256&repo={REPO}\
             &email={}&password={}",
            urlencoding::encode(REDIRECT),
            urlencoding::encode(RESOURCE),
            urlencoding::encode(email),
            urlencoding::encode(password),
        )
    };
    // The unknown email is the same refusal as a wrong password, and slow like it.
    let t = std::time::Instant::now();
    let unknown = post_form(&env, "/authorize", form("nobody@example.com", "x")).await;
    let unknown_took = t.elapsed();
    let t = std::time::Instant::now();
    let wrong = post_form(&env, "/authorize", form(ADA, "wrong")).await;
    let wrong_took = t.elapsed();
    assert_eq!(unknown.status(), wrong.status());
    assert_eq!(body_text(unknown).await, body_text(wrong).await);
    assert!(
        unknown_took * 4 > wrong_took,
        "unknown {unknown_took:?} vs wrong {wrong_took:?}"
    );

    // No tenant policy is stored here, so the default threshold (5) applies:
    // the right password is refused once locked.
    for _ in 0..5 {
        let _ = post_form(&env, "/authorize", form(ADA, "wrong")).await;
    }
    let locked = post_form(&env, "/authorize", form(ADA, PASSWORD)).await;
    assert!(!locked.status().is_redirection(), "{}", locked.status());
}

#[tokio::test]
async fn an_expired_handle_is_refused_over_http() {
    let env = env("app-expired-handle", delegated()).await;
    let handle = env
        .state
        .seal_expired_app_request_for_tests(TENANT, REPO, CLIENT, REDIRECT);
    let tok = browser_token(&env, REPO).await;

    let (s, out) = post_json(
        &env,
        &decision_uri(),
        Some(&tok),
        decision(&handle, "approve"),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{out}");
    let resp = get(
        &env,
        &format!(
            "/auth/{REPO}/oauth/request?request={}",
            urlencoding::encode(&handle)
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_wrong_verifier_does_not_burn_the_code() {
    let env = env("app-verifier-no-burn", app_only()).await;
    let (verifier, challenge) = pkce();
    let code = code_through_the_form(&env, &challenge).await;
    let (s, _) = token(&env, &code, Some(&"v".repeat(43)), REDIRECT).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = token(&env, &code, None, REDIRECT).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = token(&env, &code, Some(&verifier), "mstudio://other").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // The legitimate app still redeems it, once.
    let (s, body) = token(&env, &code, Some(&verifier), REDIRECT).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let (s, _) = token(&env, &code, Some(&verifier), REDIRECT).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_unreadable_config_does_not_end_app_sessions() {
    let env = env("app-config-unreadable", delegated()).await;
    let page = browser_token(&env, REPO).await;
    let app = app_session_via_page(&env, &page).await;
    let uri = format!("/auth/{REPO}/refresh");
    let refresh = app["refresh_token"].as_str().unwrap().to_string();

    let node = remove_config(&env).await;
    let (s, out) = post_json(&env, &uri, None, json!({ "refresh_token": refresh })).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{out}");

    // The session was not revoked: once the config reads again it refreshes.
    restore_config(&env, node).await;
    let (s, out) = post_json(&env, &uri, None, json!({ "refresh_token": refresh })).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    let rotated = out["refresh_token"].as_str().unwrap().to_string();

    // A successful read that lacks the client does revoke.
    set_app_clients(&env, false).await;
    let (s, _) = post_json(&env, &uri, None, json!({ "refresh_token": rotated })).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

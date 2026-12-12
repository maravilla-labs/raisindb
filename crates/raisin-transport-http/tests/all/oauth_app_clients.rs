#![cfg(all(feature = "storage-rocksdb", not(feature = "s3")))]

//! OAuth app clients: the sign-in flows (built-in form, delegated page), code, PKCE and refresh.

use crate::oauth_app_support::*;
use crate::support::send;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::json;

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

/// Reuse of a refresh token more than one rotation back is token theft, and it
/// ends an APP session exactly as it ends a browser one: the session is revoked,
/// so even the newest refresh token stops working and the session list is empty.
#[tokio::test]
async fn refresh_token_reuse_revokes_an_app_session() {
    let env = env("app-refresh-reuse", app_only()).await;
    let (verifier, challenge) = pkce();
    let code = code_through_the_form(&env, &challenge).await;
    let (_, body) = token(&env, &code, Some(&verifier), REDIRECT).await;
    let first = body["refresh_token"].as_str().unwrap().to_string();
    let access = body["access_token"].as_str().unwrap().to_string();
    let uri = format!("/auth/{REPO}/refresh");

    let (s, second) = post_json(&env, &uri, None, json!({ "refresh_token": first })).await;
    assert_eq!(s, StatusCode::OK, "{second}");
    let (s, third) = post_json(
        &env,
        &uri,
        None,
        json!({ "refresh_token": second["refresh_token"] }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{third}");

    // The first token is now two generations behind: outside the grace rule.
    let (s, out) = post_json(&env, &uri, None, json!({ "refresh_token": first })).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{out}");
    assert_eq!(out["code"], "TOKEN_REUSE_DETECTED", "{out}");

    // The legitimate holder of the newest token is signed out too.
    let (s, _) = post_json(
        &env,
        &uri,
        None,
        json!({ "refresh_token": third["refresh_token"] }),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let fresh = browser_token(&env, REPO).await;
    let (s, list) = authed_get(&env, "/auth/sessions", &fresh).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        list["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|x| x["auth_strategy"] != "oauth_app"),
        "{list}"
    );
    let _ = access;
}

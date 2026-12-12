#![cfg(all(feature = "storage-rocksdb", not(feature = "s3")))]

//! OAuth app clients: RFC 8252 section 7.3 loopback redirects.

use crate::oauth_app_support::*;
use axum::http::StatusCode;

/// GET /authorize with `redirect`; `Some(code)` when the built-in form issues one.
async fn code_for(env: &Env, redirect: &str, challenge: &str) -> Option<String> {
    let resp = get(
        env,
        &authorize_uri(CLIENT, redirect, Some(challenge), RESOURCE),
    )
    .await;
    if resp.status() != StatusCode::OK {
        return None;
    }
    let form = format!(
        "response_type=code&client_id={CLIENT}&redirect_uri={}&state=s&resource={}\
         &code_challenge={challenge}&code_challenge_method=S256&repo={REPO}\
         &email={}&password={}",
        urlencoding::encode(redirect),
        urlencoding::encode(RESOURCE),
        urlencoding::encode(ADA),
        urlencoding::encode(PASSWORD),
    );
    let resp = post_form(env, "/authorize", form).await;
    if !resp.status().is_redirection() {
        return None;
    }
    let to = location(&resp);
    assert!(to.starts_with(redirect), "{to}");
    query_of(&to, "code")
}

#[tokio::test]
async fn a_registered_loopback_literal_matches_any_port() {
    let env = env("app-loopback", app_only()).await;
    set_app_redirects(
        &env,
        &["http://127.0.0.1/callback", "http://[::1]/callback"],
    )
    .await;
    for redirect in [
        "http://127.0.0.1:53682/callback",
        "http://127.0.0.1:9/callback",
        "http://[::1]:40000/callback",
    ] {
        let (verifier, challenge) = pkce();
        let code = code_for(&env, redirect, &challenge)
            .await
            .unwrap_or_else(|| panic!("{redirect} should be accepted"));
        // The redemption must present the same redirect, port included.
        let (s, body) = token(&env, &code, Some(&verifier), redirect).await;
        assert_eq!(s, StatusCode::OK, "{redirect}: {body}");
        let (_, challenge) = pkce();
        let code = code_for(&env, redirect, &challenge).await.unwrap();
        let other = redirect.replace(":", ":1");
        let (s, _) = token(&env, &code, Some("v".repeat(43).as_str()), &other).await;
        assert_ne!(s, StatusCode::OK);
    }
}

#[tokio::test]
async fn only_the_port_may_differ() {
    let env = env("app-loopback-refusals", app_only()).await;
    set_app_redirects(&env, &["http://127.0.0.1/callback", "http://localhost/cb"]).await;
    let (_, challenge) = pkce();
    for bad in [
        "http://127.0.0.1:53682/other",
        "http://127.0.0.1:53682/callback/x",
        "https://127.0.0.1:53682/callback",
        "http://127.0.0.2:53682/callback",
        "http://[::1]:53682/callback",
        "http://evil.example:53682/callback",
        // localhost is a name, not a loopback literal: exact match only.
        "http://localhost:53682/cb",
    ] {
        assert!(code_for(&env, bad, &challenge).await.is_none(), "{bad}");
    }
    // The exact registered localhost URI still works.
    assert!(code_for(&env, "http://localhost/cb", &challenge)
        .await
        .is_some());
}

#[tokio::test]
async fn a_non_loopback_http_redirect_is_never_loosened() {
    let env = env("app-loopback-nonloop", app_only()).await;
    set_app_redirects(&env, &["http://example.com/callback"]).await;
    let (_, challenge) = pkce();
    assert!(code_for(&env, "http://example.com:81/callback", &challenge)
        .await
        .is_none());
    assert!(code_for(&env, "http://example.com/callback", &challenge)
        .await
        .is_some());
}

#[tokio::test]
async fn a_loopback_redirect_works_through_a_delegated_page_too() {
    let env = env("app-loopback-delegated", delegated()).await;
    set_app_redirects(&env, &["http://127.0.0.1/callback"]).await;
    let (verifier, challenge) = pkce();
    let redirect = "http://127.0.0.1:61234/callback";
    let resp = get(
        &env,
        &authorize_uri(CLIENT, redirect, Some(&challenge), RESOURCE),
    )
    .await;
    assert!(resp.status().is_redirection());
    let handle = query_of(&location(&resp), "request").unwrap();
    let page = browser_token(&env, REPO).await;
    let (s, out) = post_json(
        &env,
        &format!("/auth/{REPO}/oauth/decision"),
        Some(&page),
        decision(&handle, "approve"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{out}");
    let to = out["redirect_to"].as_str().unwrap();
    assert!(to.starts_with(redirect), "{to}");
    let code = query_of(to, "code").unwrap();
    let (s, body) = token(&env, &code, Some(&verifier), redirect).await;
    assert_eq!(s, StatusCode::OK, "{body}");
}

//! Authorization-server behaviour for app clients (resource `{issuer}/auth/{repo}`):
//! PKCE, single use, exact redirect match, no refresh grant, and the sealed
//! pending-request handle.

use std::sync::Arc;

use super::*;
use crate::strategies::OidcStrategy;

const TENANT: &str = "tenant-a";
const REDIRECT: &str = "mstudio://oauth/callback";
const RESOURCE: &str = "https://db.example.com/auth/studio";

fn server() -> AuthorizationServer<InMemoryAuthServerStore> {
    AuthorizationServer::new(
        Arc::new(InMemoryAuthServerStore::new()),
        Arc::new(SealedCodeCodec::new(&[42u8; 32])),
        Arc::new(raisin_locks::InProcessLockManager::new()),
    )
}

fn client() -> OAuthClient {
    app_client(TENANT, "studio-desktop", "Studio", &[REDIRECT.to_string()])
}

fn request(challenge: Option<&str>, redirect: &str) -> AuthorizationRequest {
    AuthorizationRequest {
        response_type: "code".to_string(),
        client_id: "studio-desktop".to_string(),
        redirect_uri: Some(redirect.to_string()),
        state: Some("st-1".to_string()),
        code_challenge: challenge.map(str::to_string),
        code_challenge_method: Some("S256".to_string()),
        scope: None,
        resource: Some(RESOURCE.to_string()),
    }
}

fn owner() -> ResourceOwner {
    ResourceOwner {
        identity_id: "id-1".to_string(),
        email: "ada@example.com".to_string(),
        repository: "studio".to_string(),
        branch: "main".to_string(),
        granted_scopes: Vec::new(),
    }
}

fn pkce() -> (String, String) {
    let verifier = OidcStrategy::generate_code_verifier();
    let challenge = OidcStrategy::generate_code_challenge(&verifier);
    (verifier, challenge)
}

fn token_request(
    code: &str,
    verifier: Option<&str>,
    redirect: &str,
) -> AuthorizationCodeTokenRequest {
    AuthorizationCodeTokenRequest {
        grant_type: "authorization_code".to_string(),
        code: code.to_string(),
        redirect_uri: Some(redirect.to_string()),
        client_id: "studio-desktop".to_string(),
        client_secret: None,
        code_verifier: verifier.map(str::to_string),
    }
}

async fn issue(server: &AuthorizationServer<InMemoryAuthServerStore>, challenge: &str) -> String {
    let validated = server
        .begin_authorization_for_client(&client(), &request(Some(challenge), REDIRECT))
        .unwrap();
    server
        .complete_app_authorization(TENANT, &validated, &owner(), Some("Ada's Mac".to_string()))
        .await
        .unwrap()
}

#[test]
fn pkce_is_required_for_an_app_request() {
    let err = server()
        .begin_authorization_for_client(&client(), &request(None, REDIRECT))
        .unwrap_err();
    assert_eq!(err.code(), "invalid_request");
}

#[test]
fn the_redirect_uri_must_match_exactly() {
    let (_, challenge) = pkce();
    for wrong in [
        "mstudio://oauth/callback/",
        "mstudio://oauth/other",
        "https://evil.example/cb",
        "mstudio://oauth/callback?x=1",
    ] {
        let err = server()
            .begin_authorization_for_client(&client(), &request(Some(&challenge), wrong))
            .unwrap_err();
        assert_eq!(err.code(), "invalid_request", "{wrong}");
    }
}

#[test]
fn a_different_client_id_is_refused() {
    let (_, challenge) = pkce();
    let mut req = request(Some(&challenge), REDIRECT);
    req.client_id = "someone-else".to_string();
    let err = server()
        .begin_authorization_for_client(&client(), &req)
        .unwrap_err();
    assert_eq!(err.code(), "invalid_client");
}

#[tokio::test]
async fn an_app_code_redeems_once_with_the_right_verifier_and_has_no_refresh_token() {
    let server = server();
    let (verifier, challenge) = pkce();
    let code = issue(&server, &challenge).await;

    let opened = server.open_code(&code).unwrap();
    assert_eq!(opened.resource, RESOURCE);
    assert_eq!(opened.device_name.as_deref(), Some("Ada's Mac"));

    let req = token_request(&code, Some(&verifier), REDIRECT);
    let issued = server
        .redeem_authorization_code_for(TENANT, &client(), &req, false)
        .await
        .unwrap();
    assert_eq!(issued.grant.identity_id, "id-1");
    assert_eq!(issued.grant.audience, RESOURCE);
    assert!(issued.refresh_token.is_none());

    let replay = server
        .redeem_authorization_code_for(TENANT, &client(), &req, false)
        .await
        .unwrap_err();
    assert_eq!(replay.code(), "invalid_grant");
}

#[tokio::test]
async fn a_wrong_or_missing_verifier_and_a_wrong_redirect_are_refused() {
    let server = server();
    let (_, challenge) = pkce();

    let code = issue(&server, &challenge).await;
    let bad = token_request(
        &code,
        Some(&OidcStrategy::generate_code_verifier()),
        REDIRECT,
    );
    let err = server
        .redeem_authorization_code_for(TENANT, &client(), &bad, false)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "invalid_grant");

    let code = issue(&server, &challenge).await;
    let none = token_request(&code, None, REDIRECT);
    assert!(server
        .redeem_authorization_code_for(TENANT, &client(), &none, false)
        .await
        .is_err());

    let (verifier, challenge) = pkce();
    let code = issue(&server, &challenge).await;
    let moved = token_request(&code, Some(&verifier), "mstudio://oauth/elsewhere");
    let err = server
        .redeem_authorization_code_for(TENANT, &client(), &moved, false)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "invalid_grant");
}

#[tokio::test]
async fn an_expired_code_and_another_tenants_code_are_refused() {
    let server = server();
    let (verifier, challenge) = pkce();
    let validated = server
        .begin_authorization_for_client(&client(), &request(Some(&challenge), REDIRECT))
        .unwrap();

    // Sealed with an expiry in the past.
    let mut code = issue_authorization_code(&validated, &owner(), TENANT, 0);
    code.device_name = None;
    let sealed = SealedCodeCodec::new(&[42u8; 32]).seal(&code).unwrap();
    let req = token_request(&sealed, Some(&verifier), REDIRECT);
    let err = server
        .redeem_authorization_code_for(TENANT, &client(), &req, false)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "invalid_grant");

    // A code for tenant-a is not redeemable as tenant-b.
    let code = issue(&server, &challenge).await;
    let req = token_request(&code, Some(&verifier), REDIRECT);
    let other = app_client(
        "tenant-b",
        "studio-desktop",
        "Studio",
        &[REDIRECT.to_string()],
    );
    let err = server
        .redeem_authorization_code_for("tenant-b", &other, &req, false)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "invalid_grant");
}

fn pending(now: i64) -> PendingAuthorization {
    PendingAuthorization {
        kind: PENDING_KIND.to_string(),
        id: "p-1".to_string(),
        tenant_id: TENANT.to_string(),
        repository: "studio".to_string(),
        client_id: "studio-desktop".to_string(),
        redirect_uri: REDIRECT.to_string(),
        state: Some("st-1".to_string()),
        code_challenge: pkce().1,
        code_challenge_method: CodeChallengeMethod::S256,
        resource: RESOURCE.to_string(),
        client_name: "Studio".to_string(),
        device_name: None,
        expires_at: now + PENDING_AUTHORIZATION_TTL_SECONDS,
    }
}

#[tokio::test]
async fn a_pending_request_opens_once_decided_and_expires() {
    let server = server();
    let now = chrono::Utc::now().timestamp();

    let handle = server.seal_pending(&pending(now)).unwrap();
    let opened = server.open_pending(&handle).unwrap();
    assert!(server.claim_pending(&opened).await, "first decision wins");
    assert!(!server.claim_pending(&opened).await, "second is refused");

    let stale = server
        .seal_pending(&pending(now - 2 * PENDING_AUTHORIZATION_TTL_SECONDS))
        .unwrap();
    assert_eq!(
        server.open_pending(&stale).unwrap_err().code(),
        "invalid_request"
    );

    // An authorization code is not a request handle.
    let (_, challenge) = pkce();
    let code = issue(&server, &challenge).await;
    assert!(server.open_pending(&code).is_err());
}

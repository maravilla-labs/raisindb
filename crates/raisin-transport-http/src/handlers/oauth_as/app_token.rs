// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! `POST /token` for an **app** authorization code (resource
//! `{issuer}/auth/{repo}`): the answer is a normal identity session.
//!
//! This is what `POST /auth/{repo}/login` would have given the person: a session
//! (strategy `oauth_app`, labelled with the app's device name, listed at
//! `GET /auth/sessions`, revocable at `DELETE /auth/sessions/{id}`) and tokens
//! **without** an `aud`, so `validate_user_token`, the WebSocket handshake and
//! the identity HTTP routes accept them. They refresh at
//! `POST /auth/{repo}/refresh`, exactly like a browser login's; this server
//! issues no OAuth refresh token for them, so there is one refresh path.

use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::Json;

use raisin_auth::authserver::{AuthServerError, AuthorizationCodeTokenRequest};
use raisin_models::auth::ClientInfo;

use super::app::find_client;
use super::helpers::oauth_error_response;
use crate::handlers::identity_auth::helpers::{
    build_auth_response, create_session_with_client, extract_repos, generate_tokens_with_policy,
};
use crate::handlers::identity_auth::policy::load_auth_policy;
use crate::handlers::identity_auth::repo_auth_config::{resolve_app_oauth, resolve_repo_auth};
use crate::handlers::identity_auth::user_node::ensure_user_node;
use crate::state::AppState;

const ACTOR: &str = "system:oauth-app";

fn server_error(what: &str, e: impl std::fmt::Display) -> Response {
    tracing::error!(error = %e, "app token exchange failed: {what}");
    oauth_error_response(&AuthServerError::ServerError(format!("could not {what}")))
}

/// Redeem an app code for an identity session.
pub(super) async fn redeem(
    state: &AppState,
    tenant_id: &str,
    repo: &str,
    req: &AuthorizationCodeTokenRequest,
) -> Response {
    // The client must still be on the repo's list (removing it revokes the
    // ability to finish a sign-in already started), and it is public: PKCE is
    // its only credential.
    let settings = resolve_app_oauth(state, tenant_id, repo).await;
    let entry = match find_client(&settings, &req.client_id) {
        Ok(e) => e.clone(),
        Err(err) => return oauth_error_response(&err),
    };
    let client = raisin_auth::authserver::app_client(
        tenant_id,
        &entry.client_id,
        &entry.client_name,
        &raisin_auth::authserver::app_redirect_uris(
            &entry.redirect_uris,
            req.redirect_uri.as_deref(),
        ),
    );

    // Single use, PKCE, exact redirect, expiry, tenant: all in the server.
    let issued = match state
        .oauth_server
        .redeem_authorization_code_for(tenant_id, &client, req, false)
        .await
    {
        Ok(issued) => issued,
        Err(err) => return oauth_error_response(&err),
    };
    let grant = issued.grant;
    // The code names its own repository; it must be the one the resource names.
    if grant.repository != repo {
        return oauth_error_response(&AuthServerError::InvalidGrant(
            "authorization code was issued for a different repository".to_string(),
        ));
    }
    let device_name = state
        .oauth_server
        .open_code(&req.code)
        .ok()
        .and_then(|c| c.device_name);

    let repos = match extract_repos(state) {
        Ok(r) => r,
        Err(e) => return server_error("reach storage", e.message.clone()),
    };
    let identity = match repos.identity.get(tenant_id, &grant.identity_id).await {
        Ok(Some(i)) if i.is_active => i,
        Ok(_) => {
            return oauth_error_response(&AuthServerError::InvalidGrant(
                "the account is not available".to_string(),
            ))
        }
        Err(e) => return server_error("load the identity", e),
    };

    let policy = load_auth_policy(state, tenant_id).await;
    let client_info = ClientInfo {
        device_name,
        client_id: Some(client.client_id.clone()),
        app_repository: Some(repo.to_string()),
        ..Default::default()
    };
    // A long-lived session: an app is signed in until the person ends it.
    let (session, _expires_at) = match create_session_with_client(
        &repos.session,
        tenant_id,
        &identity.identity_id,
        "oauth_app",
        policy.session_seconds(true),
        ACTOR,
        client_info,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => return server_error("create the session", e.message.clone()),
    };

    // The repo's `raisin:User` node, with the repo's default roles, as at login.
    let repo_auth = resolve_repo_auth(state, tenant_id, repo).await;
    let home = ensure_user_node(
        &repos.storage,
        tenant_id,
        repo,
        &identity.identity_id,
        &identity.email,
        identity.display_name.as_deref(),
        &repo_auth.default_roles,
    )
    .await
    .ok();

    let tokens = match generate_tokens_with_policy(
        state,
        &identity,
        &session,
        Some(repo),
        home.as_deref(),
        &policy,
    ) {
        Ok(t) => t,
        Err(e) => return server_error("mint the tokens", e.message.clone()),
    };
    let expires_in = tokens.expires_in;
    let _ = repos
        .identity
        .record_successful_login(tenant_id, &identity.identity_id, ACTOR)
        .await;

    tracing::info!(
        identity_id = %identity.identity_id,
        repo,
        client_id = %req.client_id,
        "App signed in through the OAuth authorization server"
    );

    // The identity login answer, plus the OAuth fields a generic client reads.
    let mut body = serde_json::to_value(build_auth_response(&identity, tokens, home))
        .unwrap_or_else(|_| serde_json::json!({}));
    if let Some(obj) = body.as_object_mut() {
        obj.insert("expires_in".to_string(), expires_in.into());
        obj.insert("scope".to_string(), "".into());
    }
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
        ],
        Json(body),
    )
        .into_response()
}

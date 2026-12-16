// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! The delegated half of an app sign-in.
//!
//! When a repo names a `login_url`, `/authorize` sends the browser there with
//! an opaque sealed `request` handle. That page (where the person is already
//! signed in by any method) shows what is being asked and then calls:
//!
//! - `GET  /auth/{repo}/oauth/request?request=...`: what the handle is for
//!   (app name, device label, expiry), so the page can render the consent.
//! - `POST /auth/{repo}/oauth/decision` with the person's **own identity
//!   bearer token**: approve or deny. The answer carries the URL to send the
//!   browser to, with the code (or `access_denied`) and the client's `state`.
//!
//! Both live under `/auth/{repo}/`. A browser page on another origin can only
//! read the answers when the repo's `cors_allowed_origins` lists it; that is a
//! browser rule, not an access check, so the decision also demands a bearer
//! token of its own (below). The page supplies only the handle and the decision;
//! the client, redirect URI and PKCE challenge come out of the sealed handle, so
//! a page (or a script injected into it) cannot redirect a code elsewhere.

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};

use raisin_auth::authserver::{
    AuthServerError, PendingAuthorization, ResourceOwner, ValidatedAuthorizationRequest,
};

use super::app::find_client;
use super::helpers::oauth_error_response;
use crate::handlers::identity_auth::helpers::{extract_repos, get_auth_service};
use crate::handlers::identity_auth::repo_auth_config::resolve_app_oauth;
use crate::middleware::TenantInfo;
use crate::state::AppState;

/// Query of `GET /auth/{repo}/oauth/request`.
#[derive(Debug, Deserialize)]
pub struct RequestQuery {
    /// The sealed handle from the redirect to the sign-in page.
    pub request: String,
}

/// What the sign-in page may show about a pending request.
#[derive(Debug, Serialize)]
pub struct RequestInfo {
    /// Name of the app asking ("Maravilla Studio").
    pub client_name: String,
    /// The session label ("Maravilla Studio on Ada's Mac").
    pub device_name: Option<String>,
    /// The repository whose session the app would receive.
    pub repository: String,
    /// Handle expiry (Unix seconds).
    pub expires_at: i64,
}

/// Body of `POST /auth/{repo}/oauth/decision`.
#[derive(Debug, Deserialize)]
pub struct DecisionBody {
    /// The sealed handle from the redirect to the sign-in page.
    pub request: String,
    /// `approve` or `deny`.
    pub decision: String,
}

/// The answer to a decision: where to send the browser next.
#[derive(Debug, Serialize)]
pub struct DecisionResponse {
    /// The client's redirect URI with `code` (approve) or `error=access_denied`
    /// (deny), plus the client's `state`.
    pub redirect_to: String,
}

/// An error as the JSON OAuth body, with the status the spec prescribes.
fn refuse(status: StatusCode, err: AuthServerError) -> Response {
    let mut resp = oauth_error_response(&err);
    *resp.status_mut() = status;
    resp
}

/// Open the handle and check it belongs to this tenant and repository.
fn open_pending(
    state: &AppState,
    tenant_id: &str,
    repo: &str,
    handle: &str,
) -> Result<PendingAuthorization, Response> {
    let pending = state
        .oauth_server
        .open_pending(handle)
        .map_err(|e| refuse(StatusCode::BAD_REQUEST, e))?;
    if pending.tenant_id != tenant_id || pending.repository != repo {
        return Err(refuse(
            StatusCode::BAD_REQUEST,
            AuthServerError::InvalidRequest("authorization request is not valid".to_string()),
        ));
    }
    Ok(pending)
}

/// `GET /auth/{repo}/oauth/request?request=...`
/// Only a sign-in whose mailbox was proven by the person (not one a function vouched for) may approve an app.
fn may_approve_app(strategy_id: &str) -> bool {
    strategy_id != raisin_models::auth::FUNCTION_SIGN_IN_STRATEGY && strategy_id != "oauth_app"
}

#[cfg(test)]
mod approver_tests {
    use super::may_approve_app;

    #[test]
    fn a_function_vouched_session_cannot_approve_an_app() {
        assert!(!may_approve_app("function_sign_in"));
        assert!(!may_approve_app("oauth_app"));
        assert!(may_approve_app("magic_link"));
        assert!(may_approve_app("local"));
    }
}

pub async fn request_info(
    State(state): State<AppState>,
    Extension(tenant_info): Extension<TenantInfo>,
    Path(repo): Path<String>,
    Query(q): Query<RequestQuery>,
) -> Response {
    let pending = match open_pending(&state, &tenant_info.tenant_id, &repo, &q.request) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    no_store(Json(RequestInfo {
        client_name: pending.client_name,
        device_name: pending.device_name,
        repository: pending.repository,
        expires_at: pending.expires_at,
    }))
}

fn no_store(body: impl IntoResponse) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], body).into_response()
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({
            "error": "invalid_token",
            "error_description": "a valid identity access token for this repository is required",
        })),
    )
        .into_response()
}

fn approver_not_allowed(why: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "error": "approver_not_allowed",
            "error_description": why,
        })),
    )
        .into_response()
}

/// `POST /auth/{repo}/oauth/decision`
pub async fn decide(
    State(state): State<AppState>,
    Extension(tenant_info): Extension<TenantInfo>,
    Path(repo): Path<String>,
    headers: HeaderMap,
    Json(body): Json<DecisionBody>,
) -> Response {
    let tenant_id = tenant_info.tenant_id;
    let approve = match body.decision.as_str() {
        "approve" => true,
        "deny" => false,
        _ => {
            return refuse(
                StatusCode::BAD_REQUEST,
                AuthServerError::InvalidRequest("decision must be approve or deny".to_string()),
            )
        }
    };

    // The caller must be a signed-in person of THIS repository: an identity
    // access token (never an MCP or API-key token) minted for `repo`, from a
    // session that is still live.
    let Some(token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
    else {
        return unauthorized();
    };
    let Ok(auth) = get_auth_service(&state) else {
        return unauthorized();
    };
    let Ok(claims) = auth.validate_user_token(token) else {
        return unauthorized();
    };
    if claims.tenant_id != tenant_id || claims.repository.as_deref() != Some(repo.as_str()) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "access_denied",
                "error_description": "this token was not issued for this repository",
            })),
        )
            .into_response();
    }
    let Ok(repos) = extract_repos(&state) else {
        return unauthorized();
    };
    // Approving mints a persistent session, so the approver must have SIGNED IN
    // recently: a stolen access token (or one kept alive by refreshing) must
    // not be enough. The session's creation is the sign-in; a refresh renews
    // the token, never the session.
    if claims.token_type.is_impersonation() {
        return approver_not_allowed("an impersonation token cannot approve an app sign-in");
    }
    let session = match repos.session.get(&tenant_id, &claims.sid).await {
        Ok(Some(s)) if s.is_valid() && s.identity_id == claims.sub => s,
        _ => return unauthorized(),
    };
    if session.strategy_id == "oauth_app" {
        return approver_not_allowed("an app session cannot approve another app sign-in");
    }
    // A sign-in a function vouched for (the mailbox was never proven) must not mint a persistent app session.
    if !may_approve_app(&session.strategy_id) {
        return approver_not_allowed("verify your email address with a mailed sign-in link first");
    }
    let settings = resolve_app_oauth(&state, &tenant_id, &repo).await;
    let age = chrono::Utc::now().timestamp() - session.created_at.as_datetime().timestamp();
    // A session "from the future" (clock skew between nodes) counts as brand
    // new only within a small allowance; further out it is not trusted.
    const CLOCK_SKEW_SECONDS: i64 = 60;
    if age > settings.approval_max_auth_age || age < -CLOCK_SKEW_SECONDS {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({
                "error": "reauth_required",
                "error_description": "sign in again to approve this app",
                "max_auth_age_seconds": settings.approval_max_auth_age,
            })),
        )
            .into_response();
    }
    let identity = match repos.identity.get(&tenant_id, &claims.sub).await {
        Ok(Some(i)) if i.is_active => i,
        _ => return unauthorized(),
    };

    let pending = match open_pending(&state, &tenant_id, &repo, &body.request) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    // The app must still be on the repo's list: removing it from the config
    // ends pending sign-ins too.
    let still_allowed = find_client(&settings, &pending.client_id)
        .map(|c| {
            c.redirect_uris
                .iter()
                .any(|r| raisin_auth::authserver::redirect_allowed(r, &pending.redirect_uri))
        })
        .unwrap_or(false);
    if !still_allowed {
        return refuse(
            StatusCode::FORBIDDEN,
            AuthServerError::UnauthorizedClient(
                "this client is no longer allowed to sign people in".to_string(),
            ),
        );
    }

    // One request, one decision.
    if !state.oauth_server.claim_pending(&pending).await {
        return refuse(
            StatusCode::BAD_REQUEST,
            AuthServerError::InvalidRequest("this request was already decided".to_string()),
        );
    }

    let mut redirect = match url::Url::parse(&pending.redirect_uri) {
        Ok(u) => u,
        Err(_) => {
            return oauth_error_response(&AuthServerError::ServerError(
                "redirect_uri is not a URL".to_string(),
            ))
        }
    };
    if approve {
        let validated = ValidatedAuthorizationRequest {
            client_id: pending.client_id.clone(),
            redirect_uri: pending.redirect_uri.clone(),
            state: pending.state.clone(),
            code_challenge: pending.code_challenge.clone(),
            code_challenge_method: pending.code_challenge_method,
            requested_scopes: Vec::new(),
            resource: pending.resource.clone(),
        };
        // The code is bound to the identity that approved, not to anything the
        // page sent.
        let owner = ResourceOwner {
            identity_id: identity.identity_id,
            email: identity.email,
            repository: repo,
            branch: "main".to_string(),
            granted_scopes: Vec::new(),
        };
        let code = match state
            .oauth_server
            .complete_app_authorization(&tenant_id, &validated, &owner, pending.device_name)
            .await
        {
            Ok(code) => code,
            Err(err) => return oauth_error_response(&err),
        };
        redirect.query_pairs_mut().append_pair("code", &code);
    } else {
        redirect
            .query_pairs_mut()
            .append_pair("error", "access_denied");
    }
    if let Some(state_val) = &pending.state {
        redirect.query_pairs_mut().append_pair("state", state_val);
    }
    no_store(Json(DecisionResponse {
        redirect_to: redirect.to_string(),
    }))
}

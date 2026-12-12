// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! Token refresh handler. Logout, listing and revocation live in `sessions.rs`.

use axum::{extract::State, http::StatusCode, Json};

use crate::error::ApiError;
use crate::state::AppState;

use super::helpers::{extract_repos, get_auth_service};
use super::types::{AuthTokensResponse, IdentityInfo, RefreshTokenRequest};

#[cfg(feature = "storage-rocksdb")]
/// How long after a rotation the previous refresh token is still answered (concurrent requests of
/// one browser carry the same cookie).
const REFRESH_GRACE_SECONDS: i64 = 30;

/// How many grace answers one rotation may produce (a page and its parallel fragment requests).
#[cfg(feature = "storage-rocksdb")]
const REFRESH_GRACE_MAX_ANSWERS: u32 = 5;

fn refresh_grace_open(session: &raisin_models::auth::Session) -> bool {
    let now = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(i64::MAX);
    let then = session.last_activity_at.timestamp_nanos();
    now >= then && now - then <= REFRESH_GRACE_SECONDS * 1_000_000_000
}

/// Refresh authentication tokens.
///
/// # Endpoint
/// POST /auth/refresh
///
/// # Security
/// This endpoint implements token rotation for security:
/// - Each refresh invalidates the old refresh token
/// - Generation counter tracks token versions
/// - Token reuse triggers session revocation (possible attack detection)
/// - All operations are replicated for cluster consistency
#[cfg(feature = "storage-rocksdb")]
pub async fn refresh_token(
    State(state): State<AppState>,
    Json(req): Json<RefreshTokenRequest>,
) -> Result<Json<AuthTokensResponse>, ApiError> {
    let repos = extract_repos(&state)?;
    let auth_service = get_auth_service(&state)?;

    // 1. Validate refresh token (signature, expiration)
    let refresh_claims = auth_service
        .validate_refresh_token(&req.refresh_token)
        .map_err(|e| {
            tracing::warn!("Invalid refresh token: {}", e);
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "INVALID_REFRESH_TOKEN",
                "Invalid or expired refresh token",
            )
        })?;

    let tenant_id = &refresh_claims.tenant_id;
    let session_id = &refresh_claims.sid;

    // 2. Get session from storage
    let session = repos
        .session
        .get(tenant_id, session_id)
        .await
        .map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "DATABASE_ERROR",
                format!("Failed to retrieve session: {}", e),
            )
        })?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "SESSION_NOT_FOUND",
                "Session not found or has been revoked",
            )
        })?;

    // 3. Verify session is still valid (not revoked, not expired)
    if session.revoked {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "SESSION_REVOKED",
            "Session has been revoked",
        ));
    }

    if session.is_expired() {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "SESSION_EXPIRED",
            "Session has expired",
        ));
    }

    // 4. Verify token family and generation (detect token reuse attacks)
    if session.token_family != refresh_claims.family {
        tracing::warn!(
            "Token family mismatch for session {} - possible attack",
            session_id
        );
        // Revoke the session as a security measure
        let _ = repos
            .session
            .revoke(tenant_id, session_id, "token_family_mismatch", "system")
            .await;
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "TOKEN_FAMILY_MISMATCH",
            "Token family mismatch - session has been revoked for security",
        ));
    }

    // A refresh token is single-use, but a browser session is not serial: a page and the fragments
    // it fetches carry the SAME cookie and can all find the access token expired at once. The first
    // refresh rotates; the others then present the previous generation. Within a short window after
    // the rotation, and a bounded number of times, that is a race and not a replay. Such a late
    // duplicate is answered with a NEW ACCESS TOKEN ONLY: the refresh token in the answer is the one
    // presented (`grace: true`), so a stolen old token used in the window yields an access token
    // (valid for its normal lifetime) and never a refresh credential. Outside the window, past the
    // bound, or more than one generation behind it is reuse and the session is revoked.
    let mut grace = false;
    if session.token_generation != refresh_claims.generation {
        grace = session.token_generation > 0
            && refresh_claims.generation + 1 == session.token_generation
            && refresh_grace_open(&session)
            && repos.session.try_consume_refresh_grace(
                tenant_id,
                session_id,
                session.token_generation,
                REFRESH_GRACE_MAX_ANSWERS,
            );
        if !grace {
            tracing::warn!(
                "Token generation mismatch for session {} (expected {}, got {}) - possible token reuse",
                session_id,
                session.token_generation,
                refresh_claims.generation
            );
            // Revoke the session - this is a potential token reuse attack
            let _ = repos
                .session
                .revoke(tenant_id, session_id, "token_reuse_detected", "system")
                .await;
            return Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "TOKEN_REUSE_DETECTED",
                "Token reuse detected - session has been revoked for security",
            ));
        }
    }

    // 4b. An app session lives only while its app is still on the repo's list.
    // Delisting an app ends the sessions it already holds, at their next refresh.
    // Only a SUCCESSFUL read that lacks the client revokes: a failed or briefly
    // missing config answers 503 and leaves the session alone.
    if let Some(client_id) = session.client_info.client_id.as_deref() {
        let repo = session.client_info.app_repository.as_deref().unwrap_or("");
        let settings =
            super::repo_auth_config::try_resolve_app_oauth(&state, tenant_id, repo).await;
        match settings {
            Err(_) => {
                return Err(ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "APP_CONFIG_UNAVAILABLE",
                    "The repository configuration cannot be read right now; try again",
                ));
            }
            Ok(settings) => {
                if !settings.clients.iter().any(|c| c.client_id == client_id) {
                    let _ = repos
                        .session
                        .revoke(tenant_id, session_id, "app_client_delisted", "system")
                        .await;
                    return Err(ApiError::new(
                        StatusCode::UNAUTHORIZED,
                        "APP_CLIENT_NOT_ALLOWED",
                        "This app is no longer allowed to sign in; the session has been ended",
                    ));
                }
            }
        }
    }

    // 5. Get identity
    let identity = repos
        .identity
        .get(tenant_id, &refresh_claims.sub)
        .await
        .map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "DATABASE_ERROR",
                format!("Failed to retrieve identity: {}", e),
            )
        })?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "IDENTITY_NOT_FOUND",
                "Identity not found",
            )
        })?;

    // Check if identity is still active
    if !identity.is_active {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "ACCOUNT_DISABLED",
            "This account has been disabled",
        ));
    }

    // 6. Generate new tokens with incremented generation (preserves home from refresh token).
    // In the grace case the service is shown the session one generation back; the refresh token it
    // mints is thrown away below (a grace answer carries the presented one).
    let mut service_session = session.clone();
    let mut service_claims = refresh_claims.clone();
    if grace {
        service_session.token_generation = refresh_claims.generation;
        service_claims.generation = refresh_claims.generation;
    }
    let policy = super::policy::load_auth_policy(&state, tenant_id).await;
    let (tokens, new_generation) = auth_service
        .refresh_user_tokens_with_lifetimes(
            &identity,
            &service_session,
            &service_claims,
            refresh_claims.home.clone(),
            policy.token_lifetimes(),
        )
        .map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "TOKEN_GENERATION_ERROR",
                format!("Failed to generate tokens: {}", e),
            )
        })?;

    // 7. Rotate refresh token in storage (with cluster replication) as a compare-and-swap on the
    // generation the caller presented: of two refreshes of the same token exactly one rotates; the
    // other is a late duplicate and is answered like a grace request (bounded, access token only).
    if !grace {
        let rotated = repos
            .session
            .rotate_refresh_token_if(
                tenant_id,
                session_id,
                refresh_claims.generation,
                new_generation,
                "system:token_refresh",
            )
            .await
            .map_err(|e| {
                tracing::error!("Failed to rotate refresh token: {}", e);
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "DATABASE_ERROR",
                    "Failed to update session",
                )
            })?;
        if !rotated {
            if !repos.session.try_consume_refresh_grace(
                tenant_id,
                session_id,
                refresh_claims.generation + 1,
                REFRESH_GRACE_MAX_ANSWERS,
            ) {
                return Err(ApiError::new(
                    StatusCode::UNAUTHORIZED,
                    "TOKEN_ROTATED",
                    "This refresh token was already used",
                ));
            }
            grace = true;
        }
    }

    tracing::info!(
        identity_id = %identity.identity_id,
        session_id = %session_id,
        new_generation = %new_generation,
        "Token refreshed successfully"
    );

    // 8. Return new tokens (home is preserved from original refresh token)
    let expires_at = super::helpers::access_token_expires_at(&tokens);
    Ok(Json(AuthTokensResponse {
        access_token: tokens.access_token,
        refresh_token: if grace {
            req.refresh_token.clone()
        } else {
            tokens.refresh_token
        },
        token_type: "Bearer".to_string(),
        expires_at,
        identity: IdentityInfo::from_identity(&identity, refresh_claims.home),
        grace,
    }))
}

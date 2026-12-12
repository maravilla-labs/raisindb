// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! Operator control over app sessions.
//!
//! Delisting an app (removing it from `app_clients`) already stops new
//! sign-ins and ends each existing session at its next refresh. This endpoint
//! ends them NOW:
//!
//! `POST /auth/{repo}/oauth/clients/{client_id}/revoke-sessions`
//!
//! It sits behind the admin-auth middleware: an operator or admin token, never
//! an identity user (an app session included).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};

use crate::handlers::identity_auth::helpers::extract_repos;
use crate::middleware::TenantInfo;
use crate::state::AppState;

/// End every live session the app `client_id` holds in `repo`.
pub async fn revoke_client_sessions(
    State(state): State<AppState>,
    Extension(tenant_info): Extension<TenantInfo>,
    Path((repo, client_id)): Path<(String, String)>,
) -> Response {
    let Ok(repos) = extract_repos(&state) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match repos
        .session
        .revoke_all_for_client(
            &tenant_info.tenant_id,
            &repo,
            &client_id,
            "app_client_revoked",
            "system:operator",
        )
        .await
    {
        Ok(revoked) => Json(serde_json::json!({ "revoked": revoked })).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "revoking app sessions failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! Local (email/password) authentication handlers.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};

use crate::error::ApiError;
use crate::state::AppState;

#[cfg(feature = "storage-rocksdb")]
use raisin_models::auth::{Identity, LocalCredentials, Session};
#[cfg(feature = "storage-rocksdb")]
use raisin_models::timestamp::StorageTimestamp;
#[cfg(feature = "storage-rocksdb")]
use raisin_rocksdb::repositories::IdentityRepository;

use super::helpers::{
    build_auth_response, create_session, extract_repos, generate_tokens_with_policy,
    validate_email, AuthRepositories,
};
use super::policy::{load_auth_policy, EffectiveAuthPolicy};
use super::repo_auth_config::resolve_repo_auth;
use super::types::{AuthTokensResponse, LocalLoginRequest, RegisterRequest};
use super::user_node::ensure_user_node;

// ============================================================================
// Core Registration Logic
// ============================================================================

/// Core registration logic - creates identity and session.
/// Shared by both `register()` and `register_for_repo()`.
#[cfg(feature = "storage-rocksdb")]
async fn create_identity_and_session(
    repos: &AuthRepositories,
    tenant_id: &str,
    req: &RegisterRequest,
    policy: &EffectiveAuthPolicy,
) -> Result<(Identity, Session, StorageTimestamp), ApiError> {
    use uuid::Uuid;

    // Validate inputs
    validate_email(&req.email)?;
    policy.validate_password(&req.password)?;

    // Check if email already exists
    if repos
        .identity
        .find_by_email(tenant_id, &req.email)
        .await
        .map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "DATABASE_ERROR",
                format!("Failed to check existing identity: {}", e),
            )
        })?
        .is_some()
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "EMAIL_EXISTS",
            "An account with this email already exists",
        ));
    }

    // Create new identity
    let identity_id = Uuid::new_v4().to_string();
    let mut identity = Identity::new(
        identity_id.clone(),
        tenant_id.to_string(),
        req.email.clone(),
    );
    identity.display_name = req.display_name.clone();

    // Hash password and set local credentials
    let password_hash = IdentityRepository::hash_password(&req.password)
        .await
        .map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "PASSWORD_HASH_ERROR",
                format!("Failed to hash password: {}", e),
            )
        })?;
    identity.local_credentials = Some(LocalCredentials::new(password_hash));

    // Save identity
    repos
        .identity
        .upsert(tenant_id, &identity, "system:registration")
        .await
        .map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "DATABASE_ERROR",
                format!("Failed to create identity: {}", e),
            )
        })?;

    // Create session
    let (session, expires_at) = create_session(
        &repos.session,
        tenant_id,
        &identity_id,
        "local",
        policy.session_seconds(false), // Default: no remember_me for registration
        "system:registration",
    )
    .await?;

    Ok((identity, session, expires_at))
}

// ============================================================================
// Core Login Logic
// ============================================================================

/// Core login logic - verifies credentials and creates session.
/// Shared by both `login()` and `login_for_repo()`.
#[cfg(feature = "storage-rocksdb")]
async fn verify_credentials_and_create_session(
    repos: &AuthRepositories,
    tenant_id: &str,
    email: &str,
    password: &str,
    remember_me: bool,
    policy: &EffectiveAuthPolicy,
) -> Result<(Identity, Session, StorageTimestamp), ApiError> {
    // Find identity by email
    let identity = repos
        .identity
        .find_by_email(tenant_id, email)
        .await
        .map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "DATABASE_ERROR",
                format!("Failed to query identity: {}", e),
            )
        })?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "INVALID_CREDENTIALS",
                "Invalid email or password",
            )
        })?;

    // Check if identity is active
    if !identity.is_active {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "ACCOUNT_DISABLED",
            "This account has been disabled",
        ));
    }

    // Verify local credentials exist
    let credentials = identity.local_credentials.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "INVALID_CREDENTIALS",
            "Invalid email or password",
        )
    })?;

    // Check if account is locked
    if credentials.is_locked() {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "ACCOUNT_LOCKED",
            "Account is temporarily locked due to too many failed login attempts",
        ));
    }

    // Verify password
    // bcrypt on the blocking pool: inline, each sign-in froze every request of the server for ~190 ms.
    if !raisin_auth::password::verify_password(password, &credentials.password_hash).await {
        // Record failed login attempt
        let _ = repos
            .identity
            .record_failed_login(
                tenant_id,
                &identity.identity_id,
                policy.lockout_threshold,
                policy.lockout_duration_minutes,
            )
            .await;

        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "INVALID_CREDENTIALS",
            "Invalid email or password",
        ));
    }

    // Record successful login
    repos
        .identity
        .record_successful_login(tenant_id, &identity.identity_id, "system:login")
        .await
        .map_err(|e| {
            tracing::warn!("Failed to record successful login: {}", e);
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "DATABASE_ERROR",
                "Login succeeded but failed to update records",
            )
        })?;

    // Create session
    let (session, expires_at) = create_session(
        &repos.session,
        tenant_id,
        &identity.identity_id,
        "local",
        policy.session_seconds(remember_me),
        "system:login",
    )
    .await?;

    Ok((identity, session, expires_at))
}

// ============================================================================
// Handlers
// ============================================================================

/// Register a new user identity (generic, no repo context).
///
/// # Endpoint
/// POST /auth/register
#[cfg(feature = "storage-rocksdb")]
pub async fn register(
    State(state): State<AppState>,
    Extension(tenant_info): Extension<crate::middleware::TenantInfo>,
    Json(req): Json<RegisterRequest>,
) -> Result<Json<AuthTokensResponse>, ApiError> {
    let repos = extract_repos(&state)?;
    let tenant_id = &tenant_info.tenant_id;

    // The repo-less endpoint has no `RepoAuthConfig` to consult, so it is gated
    // by the tenant-level policy and refused unless it explicitly opts in. See
    // `tenant_allows_open_registration`.
    if !tenant_allows_open_registration(&state, tenant_id).await {
        return Err(registration_disabled_error());
    }

    let policy = load_auth_policy(&state, tenant_id).await;
    let (identity, session, _expires_at) =
        create_identity_and_session(&repos, tenant_id, &req, &policy).await?;

    // Generate tokens (no repo context, no home)
    let tokens = generate_tokens_with_policy(&state, &identity, &session, None, None, &policy)?;

    Ok(Json(build_auth_response(&identity, tokens, None)))
}

/// The 403 both register endpoints return when registration is closed.
#[cfg(feature = "storage-rocksdb")]
fn registration_disabled_error() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "REGISTRATION_DISABLED",
        "Self-registration is not enabled",
    )
}

/// Whether the tenant permits open, repo-less self-registration.
///
/// Reads `AccessSettings.allow_registration` from the tenant's stored auth
/// config. A missing config or a read error means "not configured", which is
/// `false`: the repo-less endpoint stays closed until an admin opts in.
#[cfg(feature = "storage-rocksdb")]
async fn tenant_allows_open_registration(state: &AppState, tenant_id: &str) -> bool {
    match state
        .storage()
        .tenant_auth_config_repository()
        .get_config(tenant_id)
        .await
    {
        Ok(Some(config)) => config.access_settings.allow_registration,
        Ok(None) => false,
        Err(e) => {
            tracing::warn!(
                tenant_id = %tenant_id,
                error = %e,
                "Failed to load tenant auth config; refusing open registration"
            );
            false
        }
    }
}

/// Register a new user for a specific repository.
///
/// # Endpoint
/// POST /auth/{repo}/register
///
/// This creates a new identity and also creates a raisin:User node in the
/// repository's access_control workspace.
#[cfg(feature = "storage-rocksdb")]
pub async fn register_for_repo(
    State(state): State<AppState>,
    Extension(tenant_info): Extension<crate::middleware::TenantInfo>,
    Path(repo): Path<String>,
    Json(req): Json<RegisterRequest>,
) -> Result<Json<AuthTokensResponse>, ApiError> {
    let repos = extract_repos(&state)?;
    let tenant_id = &tenant_info.tenant_id;

    // Registration must be enabled for this repo, and the new user's roles come
    // from its `RepoAuthConfig.default_roles` (never `viewer`). Resolved before
    // the identity is created so a closed repo never leaves an orphan identity.
    let repo_auth = resolve_repo_auth(&state, tenant_id, &repo).await;
    if !repo_auth.allow_registration {
        return Err(registration_disabled_error());
    }

    let policy = load_auth_policy(&state, tenant_id).await;
    let (identity, session, _expires_at) =
        create_identity_and_session(&repos, tenant_id, &req, &policy).await?;

    // Create user node inline in the repository's access_control workspace
    let home = match ensure_user_node(
        &repos.storage,
        tenant_id,
        &repo,
        &identity.identity_id,
        &req.email,
        req.display_name.as_deref(),
        &repo_auth.default_roles,
    )
    .await
    {
        Ok(path) => {
            tracing::info!(
                identity_id = %identity.identity_id,
                home = %path,
                "User node created/found during registration"
            );
            Some(path)
        }
        Err(e) => {
            // Log but don't fail registration - user can still log in
            tracing::warn!(
                identity_id = %identity.identity_id,
                error = %e,
                "Failed to create user node during registration"
            );
            None
        }
    };

    // Generate tokens with repo context and home path
    let tokens = generate_tokens_with_policy(
        &state,
        &identity,
        &session,
        Some(&repo),
        home.as_deref(),
        &policy,
    )?;

    Ok(Json(build_auth_response(&identity, tokens, home)))
}

/// Authenticate with email and password (generic, no repo context).
///
/// # Endpoint
/// POST /auth/login
#[cfg(feature = "storage-rocksdb")]
pub async fn login(
    State(state): State<AppState>,
    Extension(tenant_info): Extension<crate::middleware::TenantInfo>,
    Json(req): Json<LocalLoginRequest>,
) -> Result<Json<AuthTokensResponse>, ApiError> {
    let repos = extract_repos(&state)?;
    let tenant_id = &tenant_info.tenant_id;

    let policy = load_auth_policy(&state, tenant_id).await;
    let (identity, session, _expires_at) = verify_credentials_and_create_session(
        &repos,
        tenant_id,
        &req.email,
        &req.password,
        req.remember_me,
        &policy,
    )
    .await?;

    // Generate tokens (no repo context, no home)
    let tokens = generate_tokens_with_policy(&state, &identity, &session, None, None, &policy)?;

    Ok(Json(build_auth_response(&identity, tokens, None)))
}

/// Login to a specific repository.
///
/// # Endpoint
/// POST /auth/{repo}/login
///
/// This authenticates an existing user and ensures a raisin:User node exists
/// (just-in-time provisioning).
#[cfg(feature = "storage-rocksdb")]
pub async fn login_for_repo(
    State(state): State<AppState>,
    Extension(tenant_info): Extension<crate::middleware::TenantInfo>,
    Path(repo): Path<String>,
    Json(req): Json<LocalLoginRequest>,
) -> Result<Json<AuthTokensResponse>, ApiError> {
    let repos = extract_repos(&state)?;
    let tenant_id = &tenant_info.tenant_id;

    let policy = load_auth_policy(&state, tenant_id).await;
    let (identity, session, _expires_at) = verify_credentials_and_create_session(
        &repos,
        tenant_id,
        &req.email,
        &req.password,
        req.remember_me,
        &policy,
    )
    .await?;

    // Just-in-time user provisioning: ensure user node exists in repository.
    // JIT default roles come from the repo config (never `viewer`), matching
    // registration. `union_roles` only ADDS these to an existing node, so this
    // never downgrades a user who already holds broader roles.
    let repo_auth = resolve_repo_auth(&state, tenant_id, &repo).await;
    let home = match ensure_user_node(
        &repos.storage,
        tenant_id,
        &repo,
        &identity.identity_id,
        &identity.email,
        identity.display_name.as_deref(),
        &repo_auth.default_roles,
    )
    .await
    {
        Ok(path) => {
            tracing::info!(
                identity_id = %identity.identity_id,
                home = %path,
                repo = %repo,
                "User node found/created during login"
            );
            Some(path)
        }
        Err(e) => {
            // Log but don't fail login - user can still access
            tracing::warn!(
                identity_id = %identity.identity_id,
                repo = %repo,
                error = %e,
                "Failed to ensure user node during login"
            );
            None
        }
    };

    // Generate tokens with repo context and home path
    let tokens = generate_tokens_with_policy(
        &state,
        &identity,
        &session,
        Some(&repo),
        home.as_deref(),
        &policy,
    )?;

    tracing::info!(
        identity_id = %identity.identity_id,
        repo = %repo,
        "User logged in via repo-scoped endpoint"
    );

    Ok(Json(build_auth_response(&identity, tokens, home)))
}

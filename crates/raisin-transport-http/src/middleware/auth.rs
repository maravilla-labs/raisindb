// SPDX-License-Identifier: BSL-1.1

//! Authentication middleware layers.
//!
//! Provides JWT-based authentication middleware supporting both admin and user
//! tokens, including impersonation and anonymous access resolution.

use axum::{
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    middleware::Next,
    response::Response,
};

use crate::state::AppState;

use super::path_helpers::extract_repo_from_path;
use super::types::{AuthPrincipal, TenantInfo};

/// Middleware that validates JWT tokens for authentication (dual JWT support).
///
/// Supports both admin and user JWT tokens:
///
/// **Admin tokens (AdminClaims):**
/// - Used by console/API admin users
/// - Can optionally impersonate users via X-Raisin-Impersonate header
/// - Without impersonation, operates as system context (bypasses RLS)
///
/// **User tokens (AuthClaims):**
/// - Used by identity-based authenticated users
/// - Permissions resolved via PermissionService
/// - Subject to workspace-level access control
///
/// Returns 401 Unauthorized if token is missing or invalid.
/// Returns 403 Forbidden if impersonation is denied.
#[cfg(feature = "storage-rocksdb")]
pub async fn require_auth_middleware(
    State(state): State<AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    use raisin_core::PermissionService;
    use raisin_models::auth::AuthContext;

    let auth_header = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?;

    if !auth_header.starts_with("Bearer ") {
        return Err(StatusCode::UNAUTHORIZED);
    }

    let token = &auth_header[7..];

    let auth_service = state
        .auth_service()
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;

    // Try admin token first, then user token
    let principal = match auth_service.validate_token(token) {
        Ok(admin_claims) => AuthPrincipal::Admin(admin_claims),
        Err(_) => match auth_service.validate_user_token(token) {
            Ok(user_claims) => AuthPrincipal::User(Box::new(user_claims)),
            Err(_) => return Err(StatusCode::UNAUTHORIZED),
        },
    };

    let impersonate_user_id = req
        .headers()
        .get("X-Raisin-Impersonate")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let auth_context = match &principal {
        AuthPrincipal::Admin(admin_claims) => {
            resolve_admin_auth_context(admin_claims, impersonate_user_id, req.uri().path(), &state)
                .await?
        }
        AuthPrincipal::User(user_claims) => {
            if impersonate_user_id.is_some() {
                tracing::warn!(
                    user = %user_claims.sub,
                    "User tokens cannot impersonate - ignoring impersonation header"
                );
            }
            resolve_user_auth_context(user_claims, req.uri().path(), &state).await?
        }
    };

    // Store principal and auth context in request extensions
    match &principal {
        AuthPrincipal::Admin(admin_claims) => {
            req.extensions_mut().insert(admin_claims.clone());
            // An admin-console login (not impersonating) is an operator.
            if auth_context.is_system {
                req.extensions_mut()
                    .insert(super::types::OperatorCredential);
            }
        }
        AuthPrincipal::User(user_claims) => {
            req.extensions_mut().insert(user_claims.as_ref().clone());
        }
    }
    req.extensions_mut().insert(principal);
    req.extensions_mut().insert(auth_context);

    Ok(next.run(req).await)
}

/// Install the [`AuthContext`] a request with no usable credential should carry.
///
/// Resolves the physical anonymous user's real permissions when anonymous access
/// is enabled for this tenant/repo, and [`AuthContext::deny_all`] when it is not.
///
/// Every path in [`optional_auth_middleware`] that gives up on a credential
/// funnels through here, so "no header", "a scheme we don't speak", and "a token
/// neither login validator accepts" all land on the same context. They used to
/// diverge: only the no-header path installed anything, so a request bearing an
/// unusable token reached the handler with the extension *absent* — which reads
/// downstream as an identity with no grants at all, weaker than anonymous, and
/// blocked even public resources.
#[cfg(feature = "storage-rocksdb")]
async fn insert_unauthenticated_context(state: &AppState, req: &mut Request<Body>) {
    use raisin_core::PermissionService;
    use raisin_models::auth::AuthContext;

    let tenant_id = req
        .extensions()
        .get::<TenantInfo>()
        .map(|t| t.tenant_id.clone())
        .unwrap_or_else(|| "default".to_string());
    let repo_id = extract_repo_from_path(req.uri().path()).unwrap_or_else(|| "default".to_string());

    let anonymous_enabled = is_anonymous_enabled_for_context(
        state.storage(),
        &tenant_id,
        &repo_id,
        state.anonymous_enabled,
    )
    .await;

    if anonymous_enabled {
        let permission_service = &state.permission_service;
        let resolved_permissions = permission_service
            .resolve_anonymous_user(&tenant_id, &repo_id, "main")
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(
                    error = %e,
                    "Failed to resolve anonymous user permissions, using empty permissions"
                );
                None
            })
            .unwrap_or_else(|| {
                tracing::warn!("Physical anonymous user not found, using empty permissions");
                raisin_models::permissions::ResolvedPermissions::anonymous(vec![])
            });

        let user_id = resolved_permissions.user_id.clone();
        // anonymous_user() keeps `is_anonymous` set, so the anonymous caller
        // gets the anonymous role's permissions without passing gates that
        // refuse anonymous callers (locks, ACL DDL, secret management).
        let auth_context =
            AuthContext::anonymous_user(&user_id).with_permissions(resolved_permissions);
        tracing::debug!(
            tenant_id = %tenant_id,
            repo_id = %repo_id,
            user_id = %user_id,
            "Auto-authenticating as physical anonymous user (HTTP) with resolved permissions"
        );
        req.extensions_mut().insert(auth_context);
    } else {
        tracing::debug!(
            tenant_id = %tenant_id,
            repo_id = %repo_id,
            "Anonymous access disabled - setting deny-all auth context (HTTP)"
        );
        req.extensions_mut().insert(AuthContext::deny_all());
    }
}

/// The `AuthContext` of a SCOPED key for a request to `path`.
///
/// 403 when the request names no repository or another one than the key's:
/// a key's roles are roles of ONE repository, and a route that names none
/// (tenant settings, management) is not something a role grants. 503 when the
/// roles cannot be read: fail closed, never fall through to anonymous or
/// system.
#[cfg(feature = "storage-rocksdb")]
pub(crate) async fn scoped_key_context(
    state: &AppState,
    api_key: &raisin_models::api_key::ApiKey,
    path: &str,
) -> Result<raisin_models::auth::AuthContext, StatusCode> {
    let Some(scope) = api_key.scope.as_ref() else {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    };
    if !scoped_key_admits_path(&scope.repo, path) {
        tracing::warn!(
            key = %api_key.key_prefix,
            key_repo = %scope.repo,
            path = %path,
            "scoped API key refused outside its repository"
        );
        return Err(StatusCode::FORBIDDEN);
    }
    // Roles live on `main` of raisin:access_control whatever the repository's
    // default branch is (the workspace pins its own branch).
    let service = raisin_core::PermissionService::new(state.storage().clone());
    match service.resolve_scoped_key(api_key, "main").await {
        Ok(Some(context)) => {
            tracing::debug!(
                key = %api_key.key_prefix,
                repo = %scope.repo,
                roles = ?context.roles,
                "Scoped API key authenticated (RLS context)"
            );
            Ok(context)
        }
        Ok(None) => Err(StatusCode::INTERNAL_SERVER_ERROR),
        Err(e) => {
            tracing::error!(key = %api_key.key_prefix, error = %e, "could not resolve a scoped API key's roles");
            Err(StatusCode::SERVICE_UNAVAILABLE)
        }
    }
}

/// Whether a scoped key for `repo` may be used on `path`: only when the path
/// names exactly that repository, or on the upload routes, which name it in
/// the body and compare it with [`AuthContext::scoped_repo`] themselves
/// (`handlers/uploads/authorize.rs`, `require_scope`).
///
/// [`AuthContext::scoped_repo`]: raisin_models::auth::AuthContext::scoped_repo
pub(crate) fn scoped_key_admits_path(repo: &str, path: &str) -> bool {
    // Management and admin surfaces carry a tenant or a resource name where a
    // repository usually sits (`/api/management/repositories/…`,
    // `/api/tenants/{t}/…`); they are never a role's business.
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if matches!(
        segs.as_slice(),
        ["api", "management", ..]
            | ["api", "admin", ..]
            | ["api", "tenants", ..]
            | ["api", "raisindb", ..]
            | ["api", "replication", ..]
            | ["management", ..]
    ) {
        return false;
    }
    if matches!(segs.as_slice(), ["api", "uploads", ..]) {
        return true;
    }
    extract_repo_from_path(path).as_deref() == Some(repo)
}

/// Optional auth middleware - extracts auth context if Bearer token present
/// but does not reject requests without auth.
///
/// **Key differences from `require_auth_middleware`:**
/// - If no auth header: resolves the anonymous (or deny-all) context
/// - If the token is not usable as a login credential: same anonymous fallback.
///   An OAuth 2.1 resource token lands here by design and is picked up at the
///   resource by [`crate::handlers::mcp::auth::resolve_mcp_auth`].
/// - If valid token: resolves permissions and stores auth context
#[cfg(feature = "storage-rocksdb")]
pub async fn optional_auth_middleware(
    State(state): State<AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    use raisin_models::auth::AuthContext;

    let auth_header = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());

    let Some(auth_header) = auth_header else {
        // No auth header - handle anonymous access
        insert_unauthenticated_context(&state, &mut req).await;
        return Ok(next.run(req).await);
    };

    if !auth_header.starts_with("Bearer ") {
        // A credential we don't speak (Basic, ...) is no credential at all.
        insert_unauthenticated_context(&state, &mut req).await;
        return Ok(next.run(req).await);
    }

    let token = &auth_header[7..];

    // Superadmin bearer token (`RAISIN_SUPERADMIN_TOKEN`, constant-time compare).
    // Grants the same system-context elevation on this surface that
    // `require_admin_auth_middleware` + `admin_system_auth_context` grant on the
    // management surface: a synthetic per-tenant `AdminClaims` plus an
    // RLS-bypassing `AuthContext::system()`. This keeps the two surfaces at
    // parity for the operator/superadmin principal while leaving all normal
    // user/admin JWTs to resolve their real, RLS-scoped context below.
    if let Ok(expected) = std::env::var("RAISIN_SUPERADMIN_TOKEN") {
        if !expected.is_empty() && token.len() == expected.len() {
            let mut diff: u8 = 0;
            for (a, b) in token.as_bytes().iter().zip(expected.as_bytes().iter()) {
                diff |= a ^ b;
            }
            if diff == 0 {
                let tenant_id = req
                    .extensions()
                    .get::<TenantInfo>()
                    .map(|t| t.tenant_id.clone())
                    .unwrap_or_else(|| "default".to_string());

                let now = chrono::Utc::now().timestamp();
                // ~10 years; this synthetic claim never leaves the request
                // extensions, so the expiry is purely defensive.
                let exp = now + 60 * 60 * 24 * 365 * 10;

                let admin_claims = raisin_rocksdb::AdminClaims {
                    sub: SUPERADMIN_SUB.to_string(),
                    username: "superadmin".to_string(),
                    tenant_id: tenant_id.clone(),
                    access_flags: raisin_models::admin_user::AdminAccessFlags {
                        console_login: true,
                        cli_access: true,
                        api_access: true,
                        pgwire_access: true,
                        can_impersonate: true,
                    },
                    must_change_password: false,
                    exp,
                    iat: now,
                };

                tracing::debug!(
                    tenant_id = %tenant_id,
                    "Superadmin bearer authenticated for API endpoint (system context)"
                );

                req.extensions_mut().insert(admin_claims);
                req.extensions_mut()
                    .insert(AuthContext::system().as_operator());
                req.extensions_mut()
                    .insert(super::types::OperatorCredential);
                return Ok(next.run(req).await);
            }
        }
    }

    let auth_service = match state.auth_service() {
        Some(svc) => svc,
        None => {
            insert_unauthenticated_context(&state, &mut req).await;
            return Ok(next.run(req).await);
        }
    };

    // API KEY (`raisin_*`). These were previously honoured only on the pgwire
    // surface — `validate_api_key` had no caller on HTTP — so a key presented
    // here matched none of the token shapes below and fell through to the
    // unauthenticated context. The visible effect was a key that looked valid
    // but behaved as an anonymous caller: reads returned zero rows with a 200,
    // and writes failed with "Permission denied: cannot create node of type
    // …". That made an API key unusable for the CLI and for SSR renderers,
    // which speak HTTP exclusively.
    //
    // A key today can only be minted by an admin, for themselves
    // (`POST /api/raisindb/me/api-keys` takes its owner from the caller's own
    // claims), so it is issued by a principal that already resolves to
    // `AuthContext::system()` on this surface. Granting the key the same
    // elevation therefore matches the authority its owner already has, and
    // brings HTTP to parity with pgwire.
    //
    // Per-key scoping is the next step: once a key can carry its own
    // permissions, this should resolve the OWNER's RLS-scoped context instead
    // of elevating unconditionally. Both wires should call one shared resolver
    // then, so a key cannot mean different things depending on how it arrived.
    if token.starts_with("raisin_") {
        if let Ok(Some(api_key)) = auth_service.validate_api_key(token) {
            // A SCOPED key: an RLS context for exactly its roles in its one
            // repository. Never system, no AdminClaims (so no admin gate and
            // no `me/api-keys` minting), refused outside its repository.
            if api_key.is_scoped() {
                // A key belongs to ONE tenant: the request may not name
                // another one (`x-tenant-id`), or a repository of the same
                // name there would be reachable with this key's roles.
                let request_tenant = req
                    .extensions()
                    .get::<TenantInfo>()
                    .map(|t| t.tenant_id.as_str())
                    .unwrap_or("default");
                if request_tenant != api_key.tenant_id {
                    tracing::warn!(
                        key = %api_key.key_prefix,
                        key_tenant = %api_key.tenant_id,
                        request_tenant = %request_tenant,
                        "scoped API key refused for another tenant"
                    );
                    return Err(StatusCode::FORBIDDEN);
                }
                let context = scoped_key_context(&state, &api_key, req.uri().path()).await?;
                req.extensions_mut().insert(context);
                return Ok(next.run(req).await);
            }

            let now = chrono::Utc::now().timestamp();
            let admin_claims = raisin_rocksdb::AdminClaims {
                sub: api_key.user_id.clone(),
                username: api_key.name.clone(),
                tenant_id: api_key.tenant_id.clone(),
                access_flags: raisin_models::admin_user::AdminAccessFlags {
                    console_login: false,
                    cli_access: true,
                    api_access: true,
                    pgwire_access: true,
                    can_impersonate: false,
                },
                must_change_password: false,
                // Never leaves the request extensions; the key's own
                // `is_active` flag is what actually governs revocation.
                exp: now + 60 * 60,
                iat: now,
            };

            tracing::debug!(
                user = %api_key.user_id,
                key = %api_key.key_prefix,
                "API key authenticated for HTTP endpoint (system context)"
            );

            req.extensions_mut().insert(admin_claims);
            req.extensions_mut().insert(AuthContext::system());
            return Ok(next.run(req).await);
        }

        tracing::debug!("Bearer token looked like an API key but did not validate");
    }

    // Try admin token first, then user token.
    //
    // These are `debug`, not `warn`: an OAuth 2.1 resource token fails *both* of
    // these validators by design (no `username` claim for the admin shape; the
    // login path deliberately refuses an `aud`-bearing token, RFC 8707), and is
    // then resolved at the resource by `handlers::mcp::auth::resolve_mcp_auth`.
    // Logging that expected sequence at `warn` made every healthy MCP request
    // look like an auth failure.
    let principal = match auth_service.validate_token(token) {
        Ok(admin_claims) => {
            tracing::debug!(
                admin_user = %admin_claims.sub,
                "Admin token validated successfully (optional auth)"
            );
            AuthPrincipal::Admin(admin_claims)
        }
        Err(admin_err) => {
            tracing::debug!(
                error = %admin_err,
                "Admin token validation failed, trying user token"
            );
            match auth_service.validate_user_token(token) {
                Ok(user_claims) => {
                    tracing::debug!(
                        user = %user_claims.sub,
                        "User token validated successfully (optional auth)"
                    );
                    AuthPrincipal::User(Box::new(user_claims))
                }
                Err(user_err) => {
                    tracing::debug!(
                        admin_error = %admin_err,
                        user_error = %user_err,
                        "Neither login validator accepted the bearer token; \
                         resolving anonymous access instead"
                    );
                    // Fall through to the same context a credential-less request
                    // gets. Previously this returned with *no* `AuthContext`
                    // extension at all, which is strictly less than anonymous:
                    // downstream consumers then saw a grant-less identity and
                    // could not even serve a public resource.
                    insert_unauthenticated_context(&state, &mut req).await;
                    return Ok(next.run(req).await);
                }
            }
        }
    };

    let impersonate_user_id = req
        .headers()
        .get("X-Raisin-Impersonate")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let auth_context = match &principal {
        AuthPrincipal::Admin(admin_claims) => {
            resolve_admin_auth_context(admin_claims, impersonate_user_id, req.uri().path(), &state)
                .await?
        }
        AuthPrincipal::User(user_claims) => {
            if impersonate_user_id.is_some() {
                tracing::warn!(
                    user = %user_claims.sub,
                    "User tokens cannot impersonate - ignoring impersonation header"
                );
            }
            resolve_user_auth_context(user_claims, req.uri().path(), &state).await?
        }
    };

    match &principal {
        AuthPrincipal::Admin(admin_claims) => {
            req.extensions_mut().insert(admin_claims.clone());
            // An admin-console login (not impersonating) is an operator.
            if auth_context.is_system {
                req.extensions_mut()
                    .insert(super::types::OperatorCredential);
            }
        }
        AuthPrincipal::User(user_claims) => {
            req.extensions_mut().insert(user_claims.as_ref().clone());
        }
    }
    req.extensions_mut().insert(principal);
    req.extensions_mut().insert(auth_context);

    Ok(next.run(req).await)
}

/// Middleware that validates JWT tokens for ADMIN-ONLY authentication.
///
/// Accepts either:
/// 1. The operator superadmin bearer token (`RAISIN_SUPERADMIN_TOKEN` env var,
///    constant-time compare). When matched, a synthetic `AdminClaims` is
///    constructed scoped to the request's `TenantInfo` (populated by
///    `ensure_tenant_middleware`, which layers outside this middleware) so the
///    same per-tenant management handlers work for the operator dashboard.
/// 2. Admin JWT tokens (`AdminClaims`) issued by `AuthService`. Rejects
///    identity user tokens with 403 Forbidden. Does NOT support impersonation.
#[cfg(feature = "storage-rocksdb")]
pub async fn require_admin_auth_middleware(
    State(state): State<AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let auth_header = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?;

    if !auth_header.starts_with("Bearer ") {
        return Err(StatusCode::UNAUTHORIZED);
    }

    let token = &auth_header[7..];

    // First, check for the operator superadmin bearer token. When it matches,
    // synthesize an AdminClaims scoped to the request's TenantInfo so per-tenant
    // management routes can be reached without provisioning a per-tenant admin
    // JWT. Same constant-time-compare primitive as
    // `require_superadmin_token_middleware`.
    if let Ok(expected) = std::env::var("RAISIN_SUPERADMIN_TOKEN") {
        if !expected.is_empty() && token.len() == expected.len() {
            let mut diff: u8 = 0;
            for (a, b) in token.as_bytes().iter().zip(expected.as_bytes().iter()) {
                diff |= a ^ b;
            }
            if diff == 0 {
                let tenant_id = req
                    .extensions()
                    .get::<TenantInfo>()
                    .map(|t| t.tenant_id.clone())
                    .unwrap_or_else(|| "default".to_string());

                let now = chrono::Utc::now().timestamp();
                // ~10 years; this synthetic claim never leaves the request
                // extensions, so the expiry is purely defensive.
                let exp = now + 60 * 60 * 24 * 365 * 10;

                let admin_claims = raisin_rocksdb::AdminClaims {
                    sub: SUPERADMIN_SUB.to_string(),
                    username: "superadmin".to_string(),
                    tenant_id: tenant_id.clone(),
                    access_flags: raisin_models::admin_user::AdminAccessFlags {
                        console_login: true,
                        cli_access: true,
                        api_access: true,
                        pgwire_access: true,
                        can_impersonate: true,
                    },
                    must_change_password: false,
                    exp,
                    iat: now,
                };

                tracing::debug!(
                    tenant_id = %tenant_id,
                    "Superadmin bearer authenticated for per-tenant management endpoint"
                );

                req.extensions_mut().insert(admin_claims);
                return Ok(next.run(req).await);
            }
        }
    }

    let auth_service = state
        .auth_service()
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;

    let admin_claims = match auth_service.validate_token(token) {
        Ok(claims) => claims,
        Err(_) => {
            if auth_service.validate_user_token(token).is_ok() {
                tracing::warn!("Identity user token used for admin-only endpoint");
                return Err(StatusCode::FORBIDDEN);
            }
            tracing::warn!("Invalid token for admin-only endpoint");
            return Err(StatusCode::UNAUTHORIZED);
        }
    };

    // An admin JWT is issued for ONE tenant. Without this check a tenant's
    // admin could name another tenant in `x-tenant-id` (and in a `{tenant}`
    // path, which `ScopedTenant` only compares to that header) and run that
    // tenant's management operations: integrity, rebuilds, cleanup, compaction.
    // The superadmin bearer above is scoped to the request's tenant by design.
    let request_tenant = req
        .extensions()
        .get::<TenantInfo>()
        .map(|t| t.tenant_id.as_str())
        .unwrap_or("default");
    if admin_claims.tenant_id != request_tenant {
        tracing::warn!(
            admin_user = %admin_claims.sub,
            token_tenant = %admin_claims.tenant_id,
            request_tenant = %request_tenant,
            "Admin token used for a different tenant"
        );
        return Err(StatusCode::FORBIDDEN);
    }

    tracing::debug!(
        admin_user = %admin_claims.sub,
        tenant_id = %admin_claims.tenant_id,
        "Admin authenticated for management endpoint"
    );

    req.extensions_mut().insert(admin_claims);

    Ok(next.run(req).await)
}

// ============================================================================
// Shared helpers
// ============================================================================

/// Resolve auth context for admin principal, handling impersonation.
#[cfg(feature = "storage-rocksdb")]
async fn resolve_admin_auth_context(
    admin_claims: &raisin_rocksdb::AdminClaims,
    impersonate_user_id: Option<String>,
    uri_path: &str,
    state: &AppState,
) -> Result<raisin_models::auth::AuthContext, StatusCode> {
    use raisin_core::PermissionService;
    use raisin_models::auth::AuthContext;

    if let Some(target_user_id) = impersonate_user_id {
        if !admin_claims.access_flags.can_impersonate {
            tracing::warn!(
                admin_user = %admin_claims.sub,
                target_user = %target_user_id,
                "Impersonation denied - admin lacks can_impersonate flag"
            );
            return Err(StatusCode::FORBIDDEN);
        }

        let repo_id = extract_repo_from_path(uri_path).unwrap_or_else(|| "default".to_string());

        tracing::info!(
            admin_user = %admin_claims.sub,
            target_user = %target_user_id,
            repo_id = %repo_id,
            "Admin impersonating user"
        );

        let permission_service = &state.permission_service;
        let permissions = permission_service
            .resolve_for_user_id(&admin_claims.tenant_id, &repo_id, "main", &target_user_id)
            .await
            .map_err(|e| {
                tracing::error!(
                    target_user = %target_user_id,
                    error = %e,
                    "Failed to resolve permissions for impersonated user"
                );
                StatusCode::INTERNAL_SERVER_ERROR
            })?;

        match permissions {
            Some(perms) => Ok(
                AuthContext::impersonated(&target_user_id, &admin_claims.sub)
                    .with_permissions(perms),
            ),
            None => {
                tracing::warn!(
                    target_user = %target_user_id,
                    "Impersonation target user not found"
                );
                Err(StatusCode::NOT_FOUND)
            }
        }
    } else {
        // An admin login is per tenant (AdminClaims.tenant_id), so it is system
        // for its own tenant but NOT the operator: only the platform's superadmin
        // bearer is (see `AuthContext::operator`).
        Ok(AuthContext::system())
    }
}

/// Resolve auth context for a regular user principal.
#[cfg(feature = "storage-rocksdb")]
async fn resolve_user_auth_context(
    user_claims: &raisin_models::auth::AuthClaims,
    uri_path: &str,
    state: &AppState,
) -> Result<raisin_models::auth::AuthContext, StatusCode> {
    use raisin_core::PermissionService;
    use raisin_models::auth::AuthContext;

    let repo_id = extract_repo_from_path(uri_path).unwrap_or_else(|| "default".to_string());

    let permission_service = &state.permission_service;
    let permissions = permission_service
        .resolve_for_identity_id(&user_claims.tenant_id, &repo_id, "main", &user_claims.sub)
        .await
        .map_err(|e| {
            tracing::error!(
                user = %user_claims.sub,
                error = %e,
                "Failed to resolve permissions for user"
            );
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    let mut ctx = match permissions {
        Some(perms) => AuthContext::for_user(&user_claims.sub)
            .with_email(&user_claims.email)
            .with_permissions(perms),
        None => {
            tracing::debug!(
                user = %user_claims.sub,
                repo = %repo_id,
                "User has no explicit permissions for repository"
            );
            AuthContext::for_user(&user_claims.sub).with_email(&user_claims.email)
        }
    };
    // The home is the user node resolved in THIS repository (set by
    // with_permissions). A token's home claim is only a fallback when no node
    // was resolved, and only for a token issued for exactly this repository.
    if ctx.resolved_home.is_none() {
        if let Some(ref home) = user_claims.home {
            if raisin_models::auth::home_claim_applies(user_claims.repository.as_deref(), &repo_id)
            {
                ctx = ctx.with_home(home);
            } else {
                tracing::debug!(
                    user = %user_claims.sub,
                    token_repo = ?user_claims.repository,
                    request_repo = %repo_id,
                    "Ignoring a home claim not issued for this repository"
                );
            }
        }
    }
    Ok(ctx)
}

/// Check if anonymous access is enabled for a specific tenant/repo context.
///
/// Priority (highest to lowest):
/// 1. Repo-level config (node in raisin:system workspace)
/// 2. Tenant-level config (TenantAuthConfig in RocksDB)
/// 3. Global config (state.anonymous_enabled from server config)
#[cfg(feature = "storage-rocksdb")]
pub(super) async fn is_anonymous_enabled_for_context(
    storage: &std::sync::Arc<raisin_rocksdb::RocksDBStorage>,
    tenant_id: &str,
    repo_id: &str,
    global_anonymous_enabled: bool,
) -> bool {
    use raisin_core::services::node_service::NodeService;
    use raisin_models::auth::AuthContext;

    let repo_config_path = format!("/config/repos/{}", repo_id);

    let node_service: NodeService<raisin_rocksdb::RocksDBStorage> = NodeService::new_with_context(
        storage.clone(),
        tenant_id.to_string(),
        repo_id.to_string(),
        "main".to_string(),
        "raisin:system".to_string(),
    )
    .with_auth(AuthContext::system());

    let repo_config_node = node_service
        .get_by_path(&repo_config_path)
        .await
        .ok()
        .flatten();

    if let Some(node) = repo_config_node {
        if node.node_type == "raisin:RepoAuthConfig" {
            if let Some(raisin_models::nodes::properties::PropertyValue::Boolean(enabled)) =
                node.properties.get("anonymous_enabled")
            {
                tracing::debug!(
                    tenant_id = %tenant_id,
                    repo_id = %repo_id,
                    anonymous_enabled = %enabled,
                    "Anonymous access from repo config"
                );
                return *enabled;
            }
        }
    }

    let tenant_config = storage
        .tenant_auth_config_repository()
        .get_config(tenant_id)
        .await
        .ok()
        .flatten();

    if let Some(config) = tenant_config {
        tracing::debug!(
            tenant_id = %tenant_id,
            repo_id = %repo_id,
            anonymous_enabled = %config.anonymous_enabled,
            "Anonymous access from tenant config"
        );
        return config.anonymous_enabled;
    }

    tracing::debug!(
        tenant_id = %tenant_id,
        repo_id = %repo_id,
        anonymous_enabled = %global_anonymous_enabled,
        "Anonymous access from global config (no tenant config found)"
    );
    global_anonymous_enabled
}

/// Middleware that validates a static bearer token against `RAISIN_SUPERADMIN_TOKEN`.
///
/// Constant-time byte compare. Routes using this middleware should be
/// conditionally mounted by the router (only when the env var is set), so
/// middleware mismatch returns 401 rather than exposing that the env var is
/// configured.
pub async fn require_superadmin_token_middleware(
    req: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let expected = match std::env::var("RAISIN_SUPERADMIN_TOKEN") {
        Ok(v) if !v.is_empty() => v,
        _ => return Err(StatusCode::UNAUTHORIZED),
    };
    let auth_header = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if !auth_header.starts_with("Bearer ") {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let provided = &auth_header[7..];
    if provided.len() != expected.len() {
        return Err(StatusCode::UNAUTHORIZED);
    }
    // Constant-time compare
    let mut diff: u8 = 0;
    for (a, b) in provided.as_bytes().iter().zip(expected.as_bytes().iter()) {
        diff |= a ^ b;
    }
    if diff != 0 {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(next.run(req).await)
}

/// Tenant scope for `/api/admin/management/database/{tenant}/{repo}/…` routes.
///
/// Runs AFTER [`require_admin_auth_middleware`] and refuses the request unless
/// the `{tenant}` in the URL is the tenant the caller authenticated for. Without
/// it a tenant's admin could name ANOTHER tenant in the path and verify, rebuild
/// or purge that tenant's indexes. The superadmin bearer is scoped the same way
/// — to the tenant its `x-tenant-id` names — so an operator tool (Groundcrew)
/// always states which tenant it is repairing.
pub async fn require_path_tenant_scope(
    req: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let path_tenant = req
        .uri()
        .path()
        .split_once("/management/database/")
        .and_then(|(_, rest)| rest.split('/').next())
        .map(str::to_string)
        .ok_or(StatusCode::BAD_REQUEST)?;
    let claims_tenant = req
        .extensions()
        .get::<raisin_rocksdb::AdminClaims>()
        .map(|c| c.tenant_id.clone())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if path_tenant != claims_tenant {
        tracing::warn!(
            path_tenant = %path_tenant,
            claims_tenant = %claims_tenant,
            "refused database management call for a tenant the caller is not scoped to"
        );
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(req).await)
}

#[cfg(test)]
mod scoped_key_path_tests {
    use super::scoped_key_admits_path;

    #[test]
    fn a_scoped_key_works_only_in_its_repository() {
        for ok in [
            "/api/repository/studio/main/head/stories/home",
            "/api/sql/studio",
            "/api/sql/studio/main",
            "/api/functions/studio/plan-entitlement/invoke",
            "/api/repos/studio/packages",
            // The repository is in the body; the handlers check it.
            "/api/uploads",
            "/api/uploads/tokens",
            "/api/uploads/abc123",
            "/api/uploads/abc123/complete",
        ] {
            assert!(scoped_key_admits_path("studio", ok), "{ok}");
        }
        for refused in [
            "/api/repository/other/main/head/stories/home",
            "/api/sql/other",
            "/api/management/repositories/acme/studio/system-updates",
            "/api/tenants/studio/ai/config",
            "/api/raisindb/me/api-keys",
            "/api/admin/management/database/acme/studio/fulltext/verify",
            "/management/packages/studio/upload",
            "/api/repositories",
            "/",
        ] {
            assert!(!scoped_key_admits_path("studio", refused), "{refused}");
        }
    }
}

/// The `sub` of the synthetic claims the superadmin bearer gets. Admin users' own
/// subs are generated ids, so no login can carry it.
pub(crate) const SUPERADMIN_SUB: &str = "superadmin-bearer";

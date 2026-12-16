// SPDX-License-Identifier: BSL-1.1

//! Routes for authentication, identity management, workspace access control,
//! admin user management, identity user management, and user profile/API keys.
//!
//! All routes in this module require the `storage-rocksdb` feature.

use axum::Router;

use crate::state::AppState;

/// Build authentication and identity routes (RocksDB only).
///
/// Includes: system auth, CLI auth, identity auth (local, magic-link, OIDC),
/// repository-scoped auth, workspace access control, admin users,
/// identity users, and user profile/API key management.
#[cfg(feature = "storage-rocksdb")]
pub(crate) fn auth_routes(state: &AppState) -> Router<AppState> {
    use crate::middleware::{optional_auth_middleware, require_auth_middleware};
    use axum::middleware::from_fn_with_state;
    use axum::routing::{get, post};

    Router::new()
        // ----------------------------------------------------------------
        // System authentication (tenant-scoped)
        // ----------------------------------------------------------------
        .route(
            "/api/raisindb/sys/{tenant_id}/auth",
            post(crate::handlers::auth::authenticate),
        )
        // CLI authentication (browser-based login flow)
        .route("/auth/cli", get(crate::handlers::auth::cli_auth_page))
        .route(
            "/auth/cli/login",
            post(crate::handlers::auth::cli_auth_login),
        )
        // Password change (requires auth)
        .route(
            "/api/raisindb/sys/{tenant_id}/auth/change-password",
            post(crate::handlers::auth::change_password)
                .layer(from_fn_with_state(state.clone(), require_auth_middleware)),
        )
        // ----------------------------------------------------------------
        // Identity Authentication (pluggable auth system)
        // ----------------------------------------------------------------
        .route(
            "/auth/providers",
            get(crate::handlers::identity_auth::get_providers),
        )
        .route(
            "/auth/register",
            post(crate::handlers::identity_auth::register),
        )
        .route("/auth/login", post(crate::handlers::identity_auth::login))
        // Magic link (passwordless)
        .route(
            "/auth/password-reset",
            post(crate::handlers::identity_auth::request_password_reset),
        )
        .route(
            "/auth/{repo}/password-reset",
            post(crate::handlers::identity_auth::request_password_reset_for_repo),
        )
        .route(
            "/auth/magic-link",
            post(crate::handlers::identity_auth::request_magic_link),
        )
        .route(
            "/auth/magic-link/verify",
            get(crate::handlers::identity_auth::verify_magic_link),
        )
        // OIDC (Google, Okta, Keycloak, Azure AD)
        .route(
            "/auth/oidc/{provider}",
            get(crate::handlers::identity_auth::oidc_authorize),
        )
        .route(
            "/auth/oidc/{provider}/callback",
            get(crate::handlers::identity_auth::oidc_callback),
        )
        // Token refresh
        .route(
            "/auth/refresh",
            post(crate::handlers::identity_auth::refresh_token),
        )
        // Self-service password change (requires an identity access token).
        // Separate from the admin-console change-password above, which acts on
        // the AdminUser store; this one clears `must_change_password` on the
        // identity's own LocalCredentials.
        .route(
            "/auth/change-password",
            post(crate::handlers::identity_auth::change_password)
                .layer(from_fn_with_state(state.clone(), require_auth_middleware)),
        )
        // Logout (requires auth)
        .route("/auth/logout", post(crate::handlers::identity_auth::logout))
        // Session management (requires auth)
        .route(
            "/auth/sessions",
            get(crate::handlers::identity_auth::list_sessions),
        )
        .route(
            "/auth/sessions/{session_id}",
            axum::routing::delete(crate::handlers::identity_auth::revoke_session),
        )
        // Current identity info. Uses OPTIONAL auth so the handler can populate
        // AuthContext (and thus real roles) for authenticated callers while still
        // returning an anonymous body for unauthenticated ones. Without this layer
        // the route sees no AuthContext and always reports anonymous/empty roles.
        .route(
            "/auth/me",
            get(crate::handlers::identity_auth::get_me)
                .layer(from_fn_with_state(state.clone(), optional_auth_middleware)),
        )
        // ----------------------------------------------------------------
        // Repository-Scoped Authentication
        // ----------------------------------------------------------------
        .route(
            "/auth/{repo}/register",
            post(crate::handlers::identity_auth::register_for_repo),
        )
        .route(
            "/auth/{repo}/login",
            post(crate::handlers::identity_auth::login_for_repo),
        )
        // Sign in with a token a trusted issuer signed (`trusted_token_issuers`
        // of the repo's `raisin:RepoAuthConfig`). Unauthenticated by design.
        .route(
            "/auth/{repo}/token-exchange",
            post(crate::handlers::identity_auth::token_exchange_for_repo),
        )
        // App sign-in through the OAuth authorization server, delegated to the
        // repo's own sign-in page (`login_url`): inspect, then decide with the
        // person's own identity token. Under /auth/{repo}/ so the repo's
        // cors_allowed_origins lets the sign-in page read the answers; access
        // is decided by the bearer token, never by CORS.
        .route(
            "/auth/{repo}/oauth/request",
            get(crate::handlers::oauth_as::app_decision::request_info),
        )
        .route(
            "/auth/{repo}/oauth/decision",
            post(crate::handlers::oauth_as::app_decision::decide),
        )
        .route(
            "/auth/{repo}/oauth/clients/{client_id}/revoke-sessions",
            post(crate::handlers::oauth_as::app_admin::revoke_client_sessions).layer(
                from_fn_with_state(
                    state.clone(),
                    crate::middleware::require_admin_auth_middleware,
                ),
            ),
        )
        .route(
            "/auth/{repo}/refresh",
            post(crate::handlers::identity_auth::refresh_token),
        )
        // Repo-scoped alias so apps that authenticate via /auth/{repo}/login
        // can stay on one base path. The repo segment is not used to resolve
        // the account — tenant and identity come from the token either way.
        .route(
            "/auth/{repo}/change-password",
            post(crate::handlers::identity_auth::change_password)
                .layer(from_fn_with_state(state.clone(), require_auth_middleware)),
        )
        .route(
            "/auth/{repo}/magic-link",
            post(crate::handlers::identity_auth::request_magic_link_for_repo),
        )
        // The route the emailed link actually points at. The token node lives
        // in this repo's raisin:system workspace, so the tenant-wide verify
        // route above has nothing to look it up in.
        .route(
            "/auth/{repo}/magic-link/verify",
            get(crate::handlers::identity_auth::verify_magic_link_for_repo),
        )
        // A sign-in token minted by a function with the typed grant (an invite). Not a magic link: see FUNCTION_SIGN_IN_PURPOSE.
        .route(
            "/auth/{repo}/function-sign-in/verify",
            get(crate::handlers::identity_auth::verify_function_sign_in_for_repo),
        )
        .route(
            "/auth/{repo}/providers",
            get(crate::handlers::identity_auth::get_providers_for_repo),
        )
        // Repo-scoped identity info. Same optional-auth layer as `/auth/me`:
        // required so `get_me_for_repo` receives an AuthContext and can return the
        // caller's resolved roles instead of always reporting anonymous.
        .route(
            "/auth/{repo}/me",
            get(crate::handlers::identity_auth::get_me_for_repo)
                .layer(from_fn_with_state(state.clone(), optional_auth_middleware)),
        )
        // ----------------------------------------------------------------
        // Workspace Access Control
        // ----------------------------------------------------------------
        .route(
            "/repos/{repo}/access/request",
            post(crate::handlers::workspace_access::request_access),
        )
        .route(
            "/repos/{repo}/access/requests",
            get(crate::handlers::workspace_access::list_requests),
        )
        .route(
            "/repos/{repo}/access/approve/{request_id}",
            post(crate::handlers::workspace_access::approve_request),
        )
        .route(
            "/repos/{repo}/access/deny/{request_id}",
            post(crate::handlers::workspace_access::deny_request),
        )
        .route(
            "/repos/{repo}/access/invite",
            post(crate::handlers::workspace_access::invite_user),
        )
        .route(
            "/repos/{repo}/access/revoke/{identity_id}",
            post(crate::handlers::workspace_access::revoke_access),
        )
        .route(
            "/repos/{repo}/access/members",
            get(crate::handlers::workspace_access::list_members),
        )
        // ----------------------------------------------------------------
        // Admin users management (requires auth)
        // ----------------------------------------------------------------
        .route(
            "/api/raisindb/sys/{tenant_id}/admin-users",
            get(crate::handlers::admin_users::list_admin_users)
                .post(crate::handlers::admin_users::create_admin_user)
                .layer(from_fn_with_state(state.clone(), require_auth_middleware)),
        )
        .route(
            "/api/raisindb/sys/{tenant_id}/admin-users/{username}",
            get(crate::handlers::admin_users::get_admin_user)
                .put(crate::handlers::admin_users::update_admin_user)
                .delete(crate::handlers::admin_users::delete_admin_user)
                .layer(from_fn_with_state(state.clone(), require_auth_middleware)),
        )
        // ----------------------------------------------------------------
        // Identity users management (requires auth)
        // ----------------------------------------------------------------
        .route(
            "/api/raisindb/sys/{tenant_id}/identity-users",
            get(crate::handlers::identity_users::list_identity_users)
                .post(crate::handlers::identity_users::create_identity_user)
                .layer(from_fn_with_state(state.clone(), require_auth_middleware)),
        )
        .route(
            "/api/raisindb/sys/{tenant_id}/identity-users/{identity_id}",
            get(crate::handlers::identity_users::get_identity_user)
                .patch(crate::handlers::identity_users::update_identity_user)
                .delete(crate::handlers::identity_users::delete_identity_user)
                .layer(from_fn_with_state(state.clone(), require_auth_middleware)),
        )
        // Retired user keys ledger (deleted persons): list, un-retire.
        .route(
            "/api/raisindb/sys/{tenant_id}/retired-user-keys",
            get(crate::handlers::retired_user_keys::list_retired_user_keys)
                .layer(from_fn_with_state(state.clone(), require_auth_middleware)),
        )
        .route(
            "/api/raisindb/sys/{tenant_id}/retired-user-keys/{user_key}",
            axum::routing::delete(crate::handlers::retired_user_keys::unretire_user_key)
                .layer(from_fn_with_state(state.clone(), require_auth_middleware)),
        )
        .route(
            "/api/raisindb/sys/{tenant_id}/identity-users/{identity_id}/link",
            post(crate::handlers::identity_users::link_identity_user)
                .layer(from_fn_with_state(state.clone(), require_auth_middleware)),
        )
        // ----------------------------------------------------------------
        // User profile and API key management (requires auth)
        // ----------------------------------------------------------------
        .route(
            "/api/raisindb/me",
            get(crate::handlers::profile::get_profile)
                .layer(from_fn_with_state(state.clone(), require_auth_middleware)),
        )
        .route(
            "/api/raisindb/me/api-keys",
            get(crate::handlers::profile::list_api_keys)
                .post(crate::handlers::profile::create_api_key)
                .layer(from_fn_with_state(state.clone(), require_auth_middleware)),
        )
        .route(
            "/api/raisindb/me/api-keys/{key_id}",
            axum::routing::delete(crate::handlers::profile::revoke_api_key)
                .layer(from_fn_with_state(state.clone(), require_auth_middleware)),
        )
        .route(
            "/api/raisindb/me/repositories",
            get(crate::handlers::profile::list_repositories)
                .layer(from_fn_with_state(state.clone(), require_auth_middleware)),
        )
        // ----------------------------------------------------------------
        // Tenant authentication configuration
        // ----------------------------------------------------------------
        // Admin-only, and authenticated at the ROUTE as well as in the handler.
        //
        // These two carried no auth layer at all while every neighbour above
        // does, and the handlers took no AuthContext either, so the belt and
        // the braces were both missing on the endpoint that sets default_roles,
        // anonymous_enabled and the CORS origins for a whole tenant.
        .route(
            "/api/tenants/{tenant_id}/auth/config",
            get(crate::handlers::identity_auth::get_auth_config)
                .put(crate::handlers::identity_auth::update_auth_config)
                .layer(from_fn_with_state(state.clone(), require_auth_middleware)),
        )
}

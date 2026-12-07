// SPDX-License-Identifier: BSL-1.1

//! Operator package-provisioning routes.
//!
//! Mounted by raisin-server under the per-tenant `/management/*` subtree,
//! which is layered with `ensure_tenant_middleware` +
//! `require_admin_auth_middleware`. That middleware accepts per-tenant admin
//! JWTs and — when `RAISIN_SUPERADMIN_TOKEN` is configured — the operator
//! superadmin bearer (synthesized into tenant-scoped admin claims), so a
//! hosting control plane can provision packages into a tenant without any
//! change to the customer-facing `/api` auth surface.
//!
//! Self-hosted deployments are unaffected: without the operator token these
//! routes still require a valid per-tenant admin JWT, exactly like the rest
//! of `/management/*`.

use axum::{
    body::Body,
    extract::DefaultBodyLimit,
    http::Request,
    middleware::{from_fn, Next},
    response::Response,
    routing::{any, get, patch, post},
    Router,
};

use crate::state::AppState;

use super::MAX_UPLOAD_SIZE;

/// Bridge `require_admin_auth_middleware` (which only inserts `AdminClaims`)
/// to the package handlers, which read an `AuthContext` extension for RLS.
/// An authenticated admin without impersonation operates as system context —
/// the same privilege `require_auth_middleware` resolves for admin
/// principals. Without claims, no context is inserted and RLS denies.
#[cfg(feature = "storage-rocksdb")]
async fn admin_system_auth_context(mut req: Request<Body>, next: Next) -> Response {
    use raisin_models::auth::AuthContext;
    if req.extensions().get::<AuthContext>().is_none()
        && req
            .extensions()
            .get::<raisin_rocksdb::AdminClaims>()
            .is_some()
    {
        // Only the platform's superadmin bearer is the operator: an admin
        // login belongs to one tenant (see `AuthContext::operator`).
        let is_superadmin = req
            .extensions()
            .get::<raisin_rocksdb::AdminClaims>()
            .is_some_and(|c| c.sub == crate::middleware::SUPERADMIN_SUB);
        let auth = if is_superadmin {
            AuthContext::system().as_operator()
        } else {
            AuthContext::system()
        };
        req.extensions_mut().insert(auth);
        // This door admits only admin JWTs and the superadmin bearer (never an
        // API key), so the request carries an operator credential.
        req.extensions_mut()
            .insert(crate::middleware::OperatorCredential);
    }
    next.run(req).await
}

/// Build the operator routes: packages, plus the integration credentials a control
/// plane must write.
///
/// - `POST /management/packages/{repo}/upload` — multipart `.rap` upload into
///   the tenant's `packages` workspace (same handler as the customer upload).
/// - `GET/POST /management/packages/{repo}/{branch}/head/{*path}` — unified
///   package command endpoint (`raisin:install?mode=sync`, `raisin:browse`,
///   `raisin:file`), mirroring `/api/packages/...`.
/// - `POST /management/integrations/{repo}/oauth/client-secret` — the operator
///   counterpart of `/api/integrations/{repo}/oauth/client-secret`, for connectors
///   whose OAuth client belongs to the platform rather than to the customer.
/// - `POST /management/integrations/{repo}/instances`, `.../oauth/start`,
///   `GET .../connections`, `PATCH .../connections/{account_id}` and
///   `POST .../mount-bundles` — connector setup without a console session.
#[cfg(feature = "storage-rocksdb")]
pub fn operator_package_routes(state: AppState) -> Router {
    #[allow(deprecated)]
    Router::new()
        .route(
            "/management/packages/{repo}/upload",
            post(crate::handlers::packages::upload_package)
                .layer(DefaultBodyLimit::max(MAX_UPLOAD_SIZE)),
        )
        .route(
            "/management/packages/{repo}/{branch}/head/{*path}",
            any(crate::handlers::packages::handle_package_command),
        )
        // Same handler as `/api/integrations/{repo}/oauth/client-secret`, reachable by the
        // OPERATOR rather than by a tenant admin.
        //
        // A managed connector — one whose OAuth client belongs to the platform rather than
        // to the customer — cannot be completed from the console by design: it declares an
        // empty OAuth surface precisely so an operator is never shown credentials they do
        // not own. The control plane has to write them instead, and it authenticates with
        // the superadmin token, which `require_auth_middleware` does not accept. So without
        // this route no principal could provision such a connector at all: the console has
        // no field, and the control plane got a 401.
        //
        // This adds a door, not a key. The handler is unchanged and still calls
        // `require_admin`; `admin_system_auth_context` below supplies the system
        // `AuthContext` that satisfies it, exactly as it already does for package installs.
        // `/api/integrations/*` is untouched.
        .route(
            "/management/integrations/{repo}/oauth/client-secret",
            post(crate::handlers::integrations::set_client_secret),
        )
        // A provider-push invalidation, relayed by the control plane.
        //
        // No `{repo}` on purpose: the caller does not know which repo, only which tenant
        // and which connected account. That is the whole reason this route exists —
        // providers like Stripe Connect give a platform ONE webhook for every connected
        // account, so there is no per-mount token to address and no repo in the event.
        // The handler resolves repo and mount from the account.
        //
        // Belongs here for the same reason as the route above: the caller is the control
        // plane holding the superadmin token, which `require_auth_middleware` does not
        // accept. Same door, same key, no new auth surface.
        .route(
            "/management/integrations/connect-event",
            post(crate::handlers::integrations::connect_event),
        )
        // SELF-SERVE CONNECTOR SETUP for the control plane, end to end, without a
        // console session: instance from template, consent URL, connection
        // config, mounts. Each is the SAME handler as its `/api/integrations/*`
        // twin and still calls `require_admin`; this adds doors, not keys, for the
        // reason given on the client-secret route above. Deliberately not the
        // whole `/api/integrations` surface: only what setting a connector up
        // needs.
        //
        // `oauth/start` answers `{ auth_url, state }`. The state lives in THIS
        // process for 10 minutes and is single-use, so a control plane mints the
        // URL at the moment the human clicks (redirect them to it), not ahead of
        // time, and on a multi-node deployment the callback must reach the node
        // that minted it.
        .route(
            "/management/integrations/{repo}/instances",
            post(crate::handlers::integrations::create_instance),
        )
        .route(
            "/management/integrations/{repo}/oauth/start",
            post(crate::handlers::integrations::start),
        )
        .route(
            "/management/integrations/{repo}/connections",
            get(crate::handlers::integrations::list_connections),
        )
        .route(
            "/management/integrations/{repo}/connections/{account_id}",
            patch(crate::handlers::integrations::update_connection),
        )
        .route(
            "/management/integrations/{repo}/mount-bundles",
            post(crate::handlers::integrations::instantiate_bundle),
        )
        .layer(from_fn(admin_system_auth_context))
        .with_state(state)
}

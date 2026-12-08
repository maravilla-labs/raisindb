// SPDX-License-Identifier: BSL-1.1

// TODO(v0.2): Update deprecated API usages and remove dead code
#![allow(deprecated)]
#![allow(dead_code)]
#![allow(unused_imports)]
#![allow(unused_variables)]

//! Minimal Axum HTTP transport for RaisinDB

pub mod error;
mod errors;
mod extractors;
pub mod middleware;
/// One answer to "what is my own public origin?" — see the module docs.
pub mod origin;
mod routes;
#[cfg(feature = "storage-rocksdb")]
pub use routes::operator_package_routes;
pub(crate) mod commit_actor;
pub mod state;
mod types;
pub mod upload_processors;
pub(crate) mod util;
/// Live upload-session count, for the server's memory diagnostics.
///
/// Re-exported at the crate root because `handlers` is private and this is the
/// one thing outside the HTTP layer that needs to look inside it.
pub use handlers::uploads::upload_session_count;

/// Install the allow-list of origins a connector OAuth `return_to` may point at
/// (`[integrations] oauth_return_origins`). Called once by the server at boot.
#[cfg(feature = "storage-rocksdb")]
pub use handlers::integrations::configure_oauth_return_origins;

mod handlers {
    pub mod admin;
    #[cfg(feature = "storage-rocksdb")]
    pub mod admin_users;
    #[cfg(feature = "storage-rocksdb")]
    pub mod agent_runs;
    #[cfg(feature = "storage-rocksdb")]
    pub mod agent_runs_children;
    #[cfg(feature = "storage-rocksdb")]
    pub mod agent_runs_client;
    #[cfg(feature = "storage-rocksdb")]
    pub mod agent_runs_stream;
    #[cfg(feature = "storage-rocksdb")]
    pub mod ai;
    pub mod archetypes;
    pub mod audit;
    #[cfg(feature = "storage-rocksdb")]
    pub mod auth;
    pub mod branches;
    pub mod commit;
    pub mod context;
    pub mod conversations;
    pub mod element_types;
    #[cfg(feature = "storage-rocksdb")]
    pub mod email_webhooks;
    #[cfg(feature = "storage-rocksdb")]
    pub mod embeddings;
    pub mod functions;
    pub mod history;
    #[cfg(feature = "storage-rocksdb")]
    pub mod hybrid_search;
    #[cfg(feature = "storage-rocksdb")]
    pub mod identity_auth;
    #[cfg(feature = "storage-rocksdb")]
    pub mod identity_users;
    pub mod inbox;
    #[cfg(feature = "storage-rocksdb")]
    pub mod integrations;
    pub mod locks;
    pub mod management;
    pub mod mcp;
    #[cfg(feature = "storage-rocksdb")]
    pub mod mcp_client;
    pub mod mixins;
    #[cfg(feature = "storage-rocksdb")]
    pub mod node_dev;
    pub mod node_types;
    #[cfg(feature = "storage-rocksdb")]
    pub mod oauth_as;
    pub mod packages;
    pub mod plugins;
    #[cfg(feature = "storage-rocksdb")]
    pub mod processing_rules;
    #[cfg(feature = "storage-rocksdb")]
    pub mod profile;
    pub mod query;
    pub mod registry;
    #[cfg(feature = "storage-rocksdb")]
    pub mod replication;
    pub mod repo;
    pub mod repositories;
    #[cfg(feature = "storage-rocksdb")]
    pub mod retired_user_keys;
    pub mod revisions;
    pub mod scheduler;
    #[cfg(feature = "storage-rocksdb")]
    pub mod secrets;
    #[cfg(feature = "storage-rocksdb")]
    pub mod sql;
    pub mod static_site;
    pub mod system_definitions;
    #[cfg(feature = "storage-rocksdb")]
    pub mod system_updates;
    pub mod tags;
    pub mod uploads;
    pub mod webhooks;
    #[cfg(feature = "storage-rocksdb")]
    pub mod workspace_access;
    pub mod workspaces;
}
/// Identity-provisioning primitives, re-exported for the operator surface.
///
/// `raisin-server` mounts superadmin-gated identity-user endpoints under
/// `/management/admin/*`. Those handlers need the same building blocks the
/// customer-facing `/api/.../identity-users` handlers use, so the pieces are
/// exposed here rather than duplicated. Nothing here is tenant- or
/// application-specific: callers supply the repositories and roles they want.
#[cfg(feature = "storage-rocksdb")]
pub mod identity_provisioning {
    pub use crate::handlers::identity_auth::helpers::{validate_email, validate_password};
    pub use crate::handlers::identity_auth::user_node::ensure_user_node;
    pub use crate::handlers::identity_users::IdentityUserResponse;
}

// Note: router() is only available when s3 feature is disabled (for tests)
// Production code uses router_with_bin_and_audit() directly
#[cfg(not(feature = "s3"))]
pub use state::router;
pub use state::router_with_bin_and_audit;
/// Await the process-wide shutdown signal, or never, when none is installed.
/// Long-lived responses use this with `StreamExt::take_until`.
pub use state::shutdown_or_never;

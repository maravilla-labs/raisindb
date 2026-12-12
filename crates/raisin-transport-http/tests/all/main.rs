//! All `raisin-transport-http` integration tests, compiled into ONE binary.
//!
//! Each former `tests/<name>.rs` is now `tests/all/<name>.rs` and appears below
//! as a module. Cargo links one test binary per target, and every binary
//! statically links the whole dependency graph — so N targets cost N link steps
//! and N copies in `target/`. One target costs one.
//!
//! Running a single test now names the module:
//!
//! ```bash
//! cargo test -p raisin-transport-http --test all <module>
//! cargo test -p raisin-transport-http --test all <module>::<test_name>
//! ```
//!
//! Adding a test file? Drop it in `tests/all/` and add a `mod` line here.

// Helpers are shared per-module, so unused ones in a given module are expected.
#![allow(dead_code)]

mod http_admin_gates;
mod http_artifact_download;
mod http_asset_grants;
mod http_asset_public;
mod http_audit_logs;
mod http_branches_tags;
mod http_collisions;
mod http_commit_actor;
mod http_comprehensive_e2e;
mod http_default_language;
mod http_edges;
mod http_email_webhooks;
mod http_embedding_config;
mod http_error_handling;
mod http_index_repairs;
mod http_localized_path;
mod http_node_creation;
mod http_package_browse;
mod http_package_export_auth;
mod http_pagination;
mod http_reorder_copy;
mod http_revision_queries;
mod http_revisions;
mod http_sanitization;
mod http_scoped_api_keys;
mod http_secrets;
mod http_smoke;
mod http_snapshot_branches;
mod http_token_exchange;
mod mcp_oauth_flow;
mod oauth_app_clients;
mod oauth_app_loopback;
mod oauth_app_refusals;
mod oauth_app_review;
mod oauth_app_support;
mod support;
mod translation_commands_parity;

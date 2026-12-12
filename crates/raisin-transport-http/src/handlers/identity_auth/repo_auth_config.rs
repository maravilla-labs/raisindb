// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! Repository authentication configuration, read at request time.
//!
//! Every identity entry point (password register/login, magic link, OAuth,
//! OIDC) needs the same two answers about a repository: may an unknown caller
//! self-register, and what roles does a freshly provisioned `raisin:User` node
//! get. Both live on the repo's `raisin:RepoAuthConfig` node at
//! `/config/repos/{repo}` in the `raisin:system` workspace.
//!
//! Before this module the answers were inconsistent: only magic link consulted
//! `allow_registration`, and the default roles were the hardcoded literal
//! `["viewer", "authenticated_user"]` at six call sites — never the configured
//! `default_roles`. `viewer` is `{ path: "**", operations: ["read"] }` with no
//! workspace, i.e. read on EVERY workspace, so every self-registered identity
//! silently held a blanket cross-workspace read until (on Studio) a trigger
//! stripped it ~250ms later, and permanently on any repo without that trigger.
//!
//! This module is the single reader, so the endpoints agree.

#[cfg(feature = "storage-rocksdb")]
use raisin_models::auth::AuthContext;
#[cfg(feature = "storage-rocksdb")]
use raisin_models::auth::{AppOAuthClient, RepoAuthConfig, TrustedTokenIssuer};
#[cfg(feature = "storage-rocksdb")]
use raisin_models::nodes::properties::PropertyValue;

#[cfg(feature = "storage-rocksdb")]
use crate::state::AppState;

/// The `raisin:RepoAuthConfig` node lives on the system workspace's main branch.
const CONFIG_WORKSPACE: &str = "raisin:system";
const CONFIG_BRANCH: &str = "main";

/// The two repo-level auth answers the identity endpoints need.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedRepoAuth {
    /// May an unknown caller create an account against this repo?
    pub allow_registration: bool,
    /// Roles a freshly provisioned `raisin:User` node is granted. Never
    /// contains `viewer` (see [`sanitize_default_roles`]).
    pub default_roles: Vec<String>,
}

/// Strip the blanket-read `viewer` role and guarantee a non-empty result.
///
/// `viewer` grants read on every workspace, so it must never be handed to a
/// user automatically at provisioning time — that is the whole vulnerability
/// this module closes. An operator who genuinely wants a self-registered user
/// to read everything grants a role for it explicitly after the fact; the
/// automatic default never does. If stripping empties the list we fall back to
/// `authenticated_user`, the baseline every real user needs and the role the
/// Studio profile/draft roles inherit.
pub fn sanitize_default_roles(mut roles: Vec<String>) -> Vec<String> {
    roles.retain(|r| r != "viewer");
    roles.dedup();
    if roles.is_empty() {
        roles.push("authenticated_user".to_string());
    }
    roles
}

/// Read a repo's `raisin:RepoAuthConfig`, falling back to the model defaults.
///
/// A missing node, a read error, or a wrong node type all yield the
/// [`RepoAuthConfig`] defaults, so a repo that never stored a config behaves
/// like the documented default rather than failing closed in a surprising way.
/// The resolved `default_roles` are always run through [`sanitize_default_roles`].
#[cfg(feature = "storage-rocksdb")]
pub async fn resolve_repo_auth(state: &AppState, tenant_id: &str, repo: &str) -> ResolvedRepoAuth {
    let defaults = RepoAuthConfig::default();

    let service = state.node_service_for_context(
        tenant_id,
        repo,
        CONFIG_BRANCH,
        CONFIG_WORKSPACE,
        Some(AuthContext::system()),
    );

    let node = service
        .get_by_path(&format!("/config/repos/{repo}"))
        .await
        .ok()
        .flatten()
        .filter(|n| n.node_type == "raisin:RepoAuthConfig");

    let Some(node) = node else {
        return ResolvedRepoAuth {
            allow_registration: defaults.allow_registration,
            default_roles: sanitize_default_roles(defaults.default_roles),
        };
    };

    let allow_registration = match node.properties.get("allow_registration") {
        Some(PropertyValue::Boolean(allowed)) => *allowed,
        _ => defaults.allow_registration,
    };

    let default_roles = match node.properties.get("default_roles") {
        Some(PropertyValue::Array(items)) => {
            let roles: Vec<String> = items
                .iter()
                .filter_map(|v| match v {
                    PropertyValue::String(s) => Some(s.clone()),
                    _ => None,
                })
                .collect();
            if roles.is_empty() {
                defaults.default_roles.clone()
            } else {
                roles
            }
        }
        _ => defaults.default_roles.clone(),
    };

    ResolvedRepoAuth {
        allow_registration,
        default_roles: sanitize_default_roles(default_roles),
    }
}

/// The `trusted_token_issuers` of a `raisin:RepoAuthConfig` node's properties.
///
/// Lenient per entry: one that is not an object, or lacks `issuer`, `jwks_uri`
/// or `audience`, is skipped (it can never match a token), so a malformed entry
/// cannot take the others down. Entries with empty fields are skipped too.
#[cfg(feature = "storage-rocksdb")]
pub fn trusted_issuers_from_properties(
    properties: &std::collections::HashMap<String, PropertyValue>,
) -> Vec<TrustedTokenIssuer> {
    let Some(PropertyValue::Array(items)) = properties.get("trusted_token_issuers") else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| serde_json::to_value(item).ok())
        .filter_map(|v| serde_json::from_value::<TrustedTokenIssuer>(v).ok())
        .filter(|e| !e.issuer.is_empty() && !e.jwks_uri.is_empty() && !e.audience.is_empty())
        .collect()
}

/// The issuers the repo trusts for `POST /auth/{repo}/token-exchange`.
///
/// Empty when the repo has no config node, the node is of another type, the
/// property is absent, or the read fails: the exchange is closed unless an
/// operator opened it, and an unreadable config must not open it.
#[cfg(feature = "storage-rocksdb")]
pub async fn resolve_trusted_issuers(
    state: &AppState,
    tenant_id: &str,
    repo: &str,
) -> Vec<TrustedTokenIssuer> {
    let service = state.node_service_for_context(
        tenant_id,
        repo,
        CONFIG_BRANCH,
        CONFIG_WORKSPACE,
        Some(AuthContext::system()),
    );
    match service.get_by_path(&format!("/config/repos/{repo}")).await {
        Ok(Some(node)) if node.node_type == "raisin:RepoAuthConfig" => {
            trusted_issuers_from_properties(&node.properties)
        }
        _ => Vec::new(),
    }
}

/// What a repo allows for app sign-ins through the OAuth authorization server.
#[cfg(feature = "storage-rocksdb")]
#[derive(Debug, Clone, PartialEq)]
pub struct AppOAuthSettings {
    /// Apps that may obtain a full identity session.
    pub clients: Vec<AppOAuthClient>,
    /// The sign-in and consent page, when the repo delegates it.
    pub login_url: Option<String>,
    /// The repo's `cors_allowed_origins`: `login_url` must be on one.
    pub allowed_origins: Vec<String>,
    /// How recent the approver's sign-in must be, in seconds.
    pub approval_max_auth_age: i64,
}

/// Default for [`AppOAuthSettings::approval_max_auth_age`].
pub const DEFAULT_APP_APPROVAL_MAX_AUTH_AGE_SECONDS: i64 = 600;

/// The app-client settings of a `raisin:RepoAuthConfig` node's properties.
///
/// Lenient per entry like [`trusted_issuers_from_properties`]: an entry that is
/// not an object, has an empty `client_id` or has no redirect URI can never
/// match a request and is skipped.
#[cfg(feature = "storage-rocksdb")]
pub fn app_oauth_from_properties(
    properties: &std::collections::HashMap<String, PropertyValue>,
) -> AppOAuthSettings {
    let clients = match properties.get("app_clients") {
        Some(PropertyValue::Array(items)) => items
            .iter()
            .filter_map(|item| serde_json::to_value(item).ok())
            .filter_map(|v| serde_json::from_value::<AppOAuthClient>(v).ok())
            .filter(|c| !c.client_id.is_empty() && !c.redirect_uris.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    let login_url = match properties.get("login_url") {
        Some(PropertyValue::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        _ => None,
    };
    let allowed_origins = match properties.get("cors_allowed_origins") {
        Some(PropertyValue::Array(items)) => items
            .iter()
            .filter_map(|v| match v {
                PropertyValue::String(s) => Some(s.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let approval_max_auth_age = match properties.get("app_approval_max_auth_age_seconds") {
        Some(PropertyValue::Integer(n)) if *n > 0 => *n,
        Some(PropertyValue::Float(f)) if *f >= 1.0 => *f as i64,
        _ => DEFAULT_APP_APPROVAL_MAX_AUTH_AGE_SECONDS,
    };
    AppOAuthSettings {
        clients,
        login_url,
        allowed_origins,
        approval_max_auth_age,
    }
}

#[cfg(feature = "storage-rocksdb")]
impl Default for AppOAuthSettings {
    fn default() -> Self {
        Self {
            clients: Vec::new(),
            login_url: None,
            allowed_origins: Vec::new(),
            approval_max_auth_age: DEFAULT_APP_APPROVAL_MAX_AUTH_AGE_SECONDS,
        }
    }
}

/// The config could not be read (a failed read, or the node is not there).
/// Distinct from "read fine, app not listed": only the latter may end a session.
#[cfg(feature = "storage-rocksdb")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppConfigUnavailable;

/// The app-client settings of `repo`, or [`AppConfigUnavailable`] when the
/// repo's config node cannot be read right now (read error, node missing or of
/// another type). Callers that END something because an app is not listed must
/// use this, never a default.
#[cfg(feature = "storage-rocksdb")]
pub async fn try_resolve_app_oauth(
    state: &AppState,
    tenant_id: &str,
    repo: &str,
) -> Result<AppOAuthSettings, AppConfigUnavailable> {
    let service = state.node_service_for_context(
        tenant_id,
        repo,
        CONFIG_BRANCH,
        CONFIG_WORKSPACE,
        Some(AuthContext::system()),
    );
    match service.get_by_path(&format!("/config/repos/{repo}")).await {
        Ok(Some(node)) if node.node_type == "raisin:RepoAuthConfig" => {
            Ok(app_oauth_from_properties(&node.properties))
        }
        _ => Err(AppConfigUnavailable),
    }
}

/// The app-client settings of `repo`. Empty (no app may sign in) when the repo
/// has no config node, the node is of another type or the read fails: an
/// unreadable config must not open the door.
#[cfg(feature = "storage-rocksdb")]
pub async fn resolve_app_oauth(state: &AppState, tenant_id: &str, repo: &str) -> AppOAuthSettings {
    try_resolve_app_oauth(state, tenant_id, repo)
        .await
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "storage-rocksdb")]
    #[test]
    fn app_clients_are_read_leniently() {
        let props: std::collections::HashMap<String, PropertyValue> =
            serde_json::from_value(serde_json::json!({
                "app_clients": [
                    { "client_id": "studio-desktop", "client_name": "Studio",
                      "redirect_uris": ["mstudio://oauth/callback"] },
                    "junk",
                    { "client_id": "", "client_name": "x", "redirect_uris": ["a://b"] },
                    { "client_id": "no-uris", "client_name": "x", "redirect_uris": [] }
                ],
                "login_url": " https://studio.example.test/oauth/consent ",
                "cors_allowed_origins": ["https://studio.example.test"]
            }))
            .unwrap();
        let got = app_oauth_from_properties(&props);
        assert_eq!(got.clients.len(), 1);
        assert_eq!(got.clients[0].client_id, "studio-desktop");
        assert_eq!(
            got.login_url.as_deref(),
            Some("https://studio.example.test/oauth/consent")
        );
        assert_eq!(got.allowed_origins, vec!["https://studio.example.test"]);
        assert_eq!(got.approval_max_auth_age, 600);
        let props: std::collections::HashMap<String, PropertyValue> =
            serde_json::from_value(serde_json::json!({
                "app_approval_max_auth_age_seconds": 90
            }))
            .unwrap();
        assert_eq!(app_oauth_from_properties(&props).approval_max_auth_age, 90);
        assert_eq!(
            app_oauth_from_properties(&Default::default()),
            AppOAuthSettings::default()
        );
    }

    #[test]
    fn sanitize_strips_viewer() {
        assert_eq!(
            sanitize_default_roles(vec!["viewer".to_string(), "authenticated_user".to_string()]),
            vec!["authenticated_user".to_string()]
        );
    }

    #[test]
    fn sanitize_falls_back_when_only_viewer() {
        assert_eq!(
            sanitize_default_roles(vec!["viewer".to_string()]),
            vec!["authenticated_user".to_string()]
        );
    }

    #[test]
    fn sanitize_falls_back_on_empty() {
        assert_eq!(
            sanitize_default_roles(vec![]),
            vec!["authenticated_user".to_string()]
        );
    }

    #[test]
    fn sanitize_keeps_explicit_roles() {
        assert_eq!(
            sanitize_default_roles(vec![
                "authenticated_user".to_string(),
                "studio_member".to_string()
            ]),
            vec![
                "authenticated_user".to_string(),
                "studio_member".to_string()
            ]
        );
    }

    #[cfg(feature = "storage-rocksdb")]
    #[test]
    fn trusted_issuers_are_read_leniently() {
        let props: std::collections::HashMap<String, PropertyValue> = serde_json::from_value(
            serde_json::json!({
                "trusted_token_issuers": [
                    {
                        "issuer": "https://app.example.test",
                        "jwks_uri": "https://app.example.test/jwks.json",
                        "audience": "studio:acme",
                        "allowed_roles": ["studio_admin", "studio_editor"]
                    },
                    "not an object",
                    { "issuer": "https://x.test" },
                    { "issuer": "", "jwks_uri": "https://x.test/j", "audience": "a" },
                    { "issuer": "https://y.test", "jwks_uri": "https://y.test/j", "audience": "studio:y" }
                ]
            }),
        )
        .unwrap();
        let got = trusted_issuers_from_properties(&props);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].audience, "studio:acme");
        assert_eq!(got[0].allowed_roles, vec!["studio_admin", "studio_editor"]);
        assert!(
            got[1].allowed_roles.is_empty(),
            "no roles listed grants none"
        );

        assert!(trusted_issuers_from_properties(&Default::default()).is_empty());
        let wrong: std::collections::HashMap<String, PropertyValue> = serde_json::from_value(
            serde_json::json!({ "trusted_token_issuers": "https://app.example.test" }),
        )
        .unwrap();
        assert!(trusted_issuers_from_properties(&wrong).is_empty());
    }
}

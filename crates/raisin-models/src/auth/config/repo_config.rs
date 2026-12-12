// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file at the root of this repository.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

//! Repository-level authentication configuration.

use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

fn default_roles() -> Vec<String> {
    // `authenticated_user`, never `viewer`. `viewer` is `{ path: "**",
    // operations: ["read"] }` with no workspace — read on EVERY workspace — so
    // handing it to every self-registered user by default gave anyone who
    // signed up a blanket cross-workspace read. `authenticated_user` grants
    // only self-scoped access (own user node, own profile/inbox/outbox), the
    // correct baseline for a brand-new account.
    vec!["authenticated_user".to_string()]
}

/// An external issuer whose signed sign-in tokens this repository accepts at
/// `POST /auth/{repo}/token-exchange` (e.g. the hosting control plane signing
/// its members into their Studio).
///
/// An entry is only ever written by an operator (management API) and is what
/// the exchange trusts: a token is redeemed only when its `iss` equals
/// [`issuer`](Self::issuer) and its `aud` equals [`audience`](Self::audience),
/// and its signature verifies against the keys published at
/// [`jwks_uri`](Self::jwks_uri).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustedTokenIssuer {
    /// Must equal the token's `iss`.
    pub issuer: String,
    /// Where the issuer publishes its Ed25519 public keys (a JWKS document).
    pub jwks_uri: String,
    /// Must equal the token's `aud`.
    pub audience: String,
    /// The only roles a token may grant; any other role it names is dropped.
    #[serde(default)]
    pub allowed_roles: Vec<String>,
}

/// A native or mobile app that may sign people in to this repository through
/// the OAuth 2.1 authorization server and receive a normal identity session
/// (resource `{issuer}/auth/{repo}`).
///
/// Only an operator writes these. A client registered through dynamic client
/// registration is never an app client: the entry here is what pins the
/// `client_id`, the display name the consent page shows and the exact redirect
/// URIs, so a random client cannot ask a person for a full session under a
/// name of its choosing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppOAuthClient {
    /// The fixed public `client_id` the app presents.
    pub client_id: String,
    /// Name the consent page shows ("Maravilla Studio").
    pub client_name: String,
    /// Exact redirect URIs (custom scheme such as `mstudio://oauth/callback`,
    /// or `http://127.0.0.1:<port>/callback` for loopback).
    pub redirect_uris: Vec<String>,
}

/// Repository-level authentication configuration.
///
/// Controls authentication behavior for a specific repository,
/// including whether registration is allowed and default roles for new users.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RepoAuthConfig {
    /// Repository ID
    pub repo_id: String,

    /// Whether self-registration is allowed for this repository.
    ///
    /// Defaults to `false`: a repo that never stored a `RepoAuthConfig` (or
    /// stored one without this property) does not accept sign-ups from
    /// unknown callers. Users are added by an admin or an invitation, and a
    /// repo that genuinely needs open sign-up (a storefront, a membership
    /// site) opts in explicitly with `allow_registration: true`. Governs the
    /// password endpoint `POST /auth/{repo}/register` and magic-link sign-in
    /// for unknown addresses alike.
    #[serde(default)]
    pub allow_registration: bool,

    /// Default roles to assign to new users (e.g., ["authenticated_user"]).
    /// If empty, falls back to ["authenticated_user"]. `viewer` is stripped
    /// before these are applied (see the identity endpoints' resolver).
    #[serde(default = "default_roles")]
    pub default_roles: Vec<String>,

    /// Whether to require email verification before granting access
    #[serde(default)]
    pub require_email_verification: bool,

    /// Whether to auto-approve access (true) or require admin approval (false)
    #[serde(default = "default_true")]
    pub auto_approve_access: bool,

    /// Custom welcome message for registration page
    #[serde(skip_serializing_if = "Option::is_none")]
    pub welcome_message: Option<String>,

    /// Whether anonymous (unauthenticated) access is enabled for this repository.
    /// - Some(true): Explicitly enable anonymous access
    /// - Some(false): Explicitly disable anonymous access
    /// - None: Inherit from tenant-level setting
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anonymous_enabled: Option<bool>,

    /// CORS allowed origins for authentication endpoints.
    /// These origins are allowed to make cross-origin requests to /auth/{repo}/* endpoints.
    /// Example: ["http://localhost:5173", "https://app.example.com"]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cors_allowed_origins: Vec<String>,

    /// Issuers whose sign-in tokens the repo accepts at
    /// `POST /auth/{repo}/token-exchange`. Empty (the default) means the
    /// exchange is closed for this repo.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_token_issuers: Vec<TrustedTokenIssuer>,

    /// Apps allowed to obtain full identity sessions through the OAuth
    /// authorization server (`resource={issuer}/auth/{repo}`). Empty (the
    /// default) means no app can: such a request is refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub app_clients: Vec<AppOAuthClient>,

    /// Sign-in and consent page the authorization endpoint sends people to for
    /// an app sign-in, instead of its built-in password form. Its origin must
    /// be one of [`cors_allowed_origins`](Self::cors_allowed_origins). The page
    /// approves with the person's own identity token at
    /// `POST /auth/{repo}/oauth/decision`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_url: Option<String>,

    /// How recently the approving person's session must have been created for
    /// `POST /auth/{repo}/oauth/decision` to accept it (seconds, default 600).
    /// An older session answers `reauth_required` and the page sends the person
    /// through a normal sign-in first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_approval_max_auth_age_seconds: Option<u64>,
}

impl Default for RepoAuthConfig {
    fn default() -> Self {
        Self {
            repo_id: String::new(),
            allow_registration: false,
            default_roles: default_roles(),
            require_email_verification: false,
            auto_approve_access: true,
            welcome_message: None,
            anonymous_enabled: None,
            cors_allowed_origins: Vec::new(),
            trusted_token_issuers: Vec::new(),
            app_clients: Vec::new(),
            login_url: None,
            app_approval_max_auth_age_seconds: None,
        }
    }
}

impl RepoAuthConfig {
    /// Create a new config for a repository with default settings
    pub fn new(repo_id: String) -> Self {
        Self {
            repo_id,
            ..Default::default()
        }
    }

    /// Get the effective default roles (never empty)
    pub fn effective_default_roles(&self) -> Vec<String> {
        if self.default_roles.is_empty() {
            default_roles()
        } else {
            self.default_roles.clone()
        }
    }

    /// Check if anonymous access is enabled for this repository.
    ///
    /// Returns the repository-level setting if explicitly configured,
    /// otherwise falls back to the tenant-level default.
    pub fn is_anonymous_enabled(&self, tenant_default: bool) -> bool {
        self.anonymous_enabled.unwrap_or(tenant_default)
    }
}

/// Whether the engine must not connect to `ip` on behalf of a configured URL:
/// loopback, unspecified, private (RFC 1918, CGNAT 100.64/10, ULA fc00::/7),
/// link-local (169.254/16 including the cloud metadata address, fe80::/10),
/// multicast, broadcast, documentation and reserved ranges, and IPv4 addresses
/// wrapped in IPv6 (mapped, compatible, 6to4 and NAT64 forms) judged as the
/// IPv4 address they carry.
pub fn is_blocked_ip(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_unspecified()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10
                || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24
                || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18.0.0/15
                || o[0] >= 240 // reserved
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return true;
            }
            if (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80 {
                return true; // ULA, link-local
            }
            if s[0] == 0x2001 && s[1] == 0x0db8 {
                return true; // documentation
            }
            // IPv4 inside IPv6: judge the embedded address.
            let embedded = if s[0..5] == [0, 0, 0, 0, 0] && (s[5] == 0xffff || s[5] == 0) {
                Some(((s[6] as u32) << 16) | s[7] as u32) // mapped / compatible
            } else if s[0] == 0x0064 && s[1] == 0xff9b {
                Some(((s[6] as u32) << 16) | s[7] as u32) // NAT64 64:ff9b::/96
            } else if s[0] == 0x2002 {
                Some(((s[1] as u32) << 16) | s[2] as u32) // 6to4
            } else {
                None
            };
            embedded.is_some_and(|v| is_blocked_ip(IpAddr::V4(std::net::Ipv4Addr::from(v))))
        }
    }
}

/// Why `uri` may not be the `jwks_uri` of a trusted token issuer, if it may
/// not: it must be an `https` URL with a host and no credentials, and a host
/// that is an address (or a name that only ever means this machine or its
/// network) must not be a blocked one. `allow_insecure` (the engine's dev
/// mode) also allows `http` and local hosts. Names are resolved, and every
/// address judged again, when the key set is fetched.
pub fn jwks_uri_problem(uri: &str, allow_insecure: bool) -> Option<String> {
    let Ok(url) = url::Url::parse(uri) else {
        return Some("jwks_uri is not a URL".into());
    };
    let scheme_ok = url.scheme() == "https" || (allow_insecure && url.scheme() == "http");
    if !scheme_ok {
        return Some("jwks_uri must be an https URL".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Some("jwks_uri must not carry credentials".into());
    }
    if allow_insecure {
        return None;
    }
    match url.host() {
        None => Some("jwks_uri has no host".into()),
        Some(url::Host::Ipv4(ip)) if is_blocked_ip(ip.into()) => {
            Some("jwks_uri points at a private or reserved address".into())
        }
        Some(url::Host::Ipv6(ip)) if is_blocked_ip(ip.into()) => {
            Some("jwks_uri points at a private or reserved address".into())
        }
        Some(url::Host::Domain(d)) => {
            let d = d.trim_end_matches('.').to_ascii_lowercase();
            if d == "localhost"
                || d.ends_with(".localhost")
                || d.ends_with(".internal")
                || d.ends_with(".local")
            {
                Some("jwks_uri points at a local host name".into())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Check the `trusted_token_issuers` of a `raisin:RepoAuthConfig`'s properties
/// as they are written. Absent or empty is fine; each entry needs a non-empty
/// `issuer`, `audience` and a `jwks_uri` that passes [`jwks_uri_problem`].
pub fn validate_trusted_issuers(
    properties: &std::collections::HashMap<String, crate::nodes::properties::PropertyValue>,
    allow_insecure: bool,
) -> Result<(), String> {
    use crate::nodes::properties::PropertyValue;
    let Some(value) = properties.get("trusted_token_issuers") else {
        return Ok(());
    };
    let items = match value {
        PropertyValue::Null => return Ok(()),
        PropertyValue::Array(items) => items,
        _ => return Err("trusted_token_issuers must be a list".into()),
    };
    for item in items {
        let json = serde_json::to_value(item).map_err(|e| e.to_string())?;
        let entry: TrustedTokenIssuer = serde_json::from_value(json).map_err(|_| {
            "trusted_token_issuers entries need issuer, jwks_uri and audience".to_string()
        })?;
        if entry.issuer.is_empty() || entry.audience.is_empty() {
            return Err("trusted_token_issuers entries need an issuer and an audience".into());
        }
        if let Some(problem) = jwks_uri_problem(&entry.jwks_uri, allow_insecure) {
            return Err(problem);
        }
    }
    Ok(())
}

/// The node type of the repo's auth configuration.
pub const REPO_AUTH_CONFIG_NODE_TYPE: &str = "raisin:RepoAuthConfig";

/// `true` when a write would add, change or remove `trusted_token_issuers`.
///
/// The list names the issuers whose signed tokens sign people in, so whoever
/// can change it can mint a session for any address: it is the operator's
/// (the system context), whatever else a caller may do to the config. `old` is
/// the stored properties (`None` for a create or a delete's new side), `new`
/// the properties after the write. Absent, null and an empty list are the same
/// value, so a write that leaves the list alone is never refused.
pub fn trusted_issuers_changed(
    old: Option<&std::collections::HashMap<String, crate::nodes::properties::PropertyValue>>,
    new: Option<&std::collections::HashMap<String, crate::nodes::properties::PropertyValue>>,
) -> bool {
    fn list(
        props: Option<&std::collections::HashMap<String, crate::nodes::properties::PropertyValue>>,
    ) -> serde_json::Value {
        match props
            .and_then(|p| p.get("trusted_token_issuers"))
            .map(serde_json::to_value)
        {
            Some(Ok(serde_json::Value::Array(items))) if !items.is_empty() => {
                serde_json::Value::Array(items)
            }
            Some(Ok(serde_json::Value::Null)) | None => serde_json::Value::Null,
            Some(Ok(serde_json::Value::Array(_))) => serde_json::Value::Null,
            Some(Ok(other)) => other,
            Some(Err(_)) => serde_json::Value::String("unreadable".into()),
        }
    }
    list(old) != list(new)
}

/// A write that deletes, moves or renames a whole subtree reaches the config
/// node through its ancestors (`/config`, `/config/repos`), where a per-node
/// check never looks. Refuse it for anyone but the operator when ANY node of
/// the subtree (the root included) carries issuers; a subtree without issuers
/// moves and deletes as before.
pub fn refuse_issuer_subtree<'a>(
    auth: &crate::auth::AuthContext,
    nodes: impl IntoIterator<Item = &'a crate::nodes::Node>,
) -> Result<(), String> {
    if auth.operator {
        return Ok(());
    }
    for node in nodes {
        if node.node_type == REPO_AUTH_CONFIG_NODE_TYPE
            && trusted_issuers_changed(Some(&node.properties), None)
        {
            return Err(format!(
                "'{}' carries trusted_token_issuers: only the operator can delete, move or rename it or a parent of it",
                node.path
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod issuer_tests {
    use super::*;

    #[test]
    fn blocked_addresses() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "192.0.0.5",
            "198.18.0.1",
            "240.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "fc00::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::7f00:1",
            "2002:7f00:1::",
            "2001:db8::1",
        ] {
            assert!(is_blocked_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "1.1.1.1",
            "93.184.216.34",
            "172.32.0.1",
            "100.128.0.1",
            "2606:4700::1111",
            "::ffff:1.1.1.1",
        ] {
            assert!(!is_blocked_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn jwks_uris() {
        assert!(
            jwks_uri_problem("https://app.maravilla.cloud/.well-known/k.json", false).is_none()
        );
        for bad in [
            "http://app.maravilla.cloud/k",
            "ftp://x/k",
            "file:///etc/passwd",
            "not a url",
            "https://user:pw@app.maravilla.cloud/k",
            "https://127.0.0.1/k",
            "https://[::1]/k",
            "https://169.254.169.254/latest/meta-data",
            "https://10.0.0.5/k",
            "https://localhost/k",
            "https://db.internal/k",
            "https://printer.local/k",
            "https://a.localhost/k",
        ] {
            assert!(jwks_uri_problem(bad, false).is_some(), "{bad}");
        }
        // Dev mode allows a local plain-http server, not other schemes.
        assert!(jwks_uri_problem("http://127.0.0.1:8080/k", true).is_none());
        assert!(jwks_uri_problem("file:///etc/passwd", true).is_some());
    }

    #[test]
    fn issuer_lists_are_checked_as_written() {
        let props = |v: serde_json::Value| serde_json::from_value(v).unwrap();
        let good = props(serde_json::json!({ "trusted_token_issuers": [
            { "issuer": "https://a", "jwks_uri": "https://a.example/k", "audience": "x", "allowed_roles": [] }
        ]}));
        assert!(validate_trusted_issuers(&good, false).is_ok());
        assert!(validate_trusted_issuers(&Default::default(), false).is_ok());
        let bad = props(serde_json::json!({ "trusted_token_issuers": [
            { "issuer": "https://a", "jwks_uri": "https://169.254.169.254/k", "audience": "x" }
        ]}));
        assert!(validate_trusted_issuers(&bad, false).is_err());
        assert!(validate_trusted_issuers(&bad, true).is_ok(), "dev mode");
        let incomplete =
            props(serde_json::json!({ "trusted_token_issuers": [{ "issuer": "https://a" }] }));
        assert!(validate_trusted_issuers(&incomplete, false).is_err());
        let wrong = props(serde_json::json!({ "trusted_token_issuers": "x" }));
        assert!(validate_trusted_issuers(&wrong, false).is_err());
    }

    #[test]
    fn a_write_that_leaves_the_issuers_alone_is_not_an_issuer_change() {
        use crate::nodes::properties::PropertyValue as V;
        use std::collections::HashMap;
        let entry = |iss: &str| {
            V::Array(vec![V::Object(HashMap::from([
                ("issuer".to_string(), V::String(iss.into())),
                ("audience".to_string(), V::String("a".into())),
            ]))])
        };
        let with = |v: Option<V>| {
            let mut m = HashMap::from([("allow_registration".to_string(), V::Boolean(true))]);
            if let Some(v) = v {
                m.insert("trusted_token_issuers".to_string(), v);
            }
            m
        };
        let a = with(Some(entry("https://a")));
        // same list, other fields: fine
        assert!(!trusted_issuers_changed(Some(&a), Some(&a.clone())));
        // absent, null and empty are one value
        assert!(!trusted_issuers_changed(
            Some(&with(None)),
            Some(&with(Some(V::Array(vec![]))))
        ));
        assert!(!trusted_issuers_changed(None, Some(&with(Some(V::Null)))));
        // add, change, remove
        assert!(trusted_issuers_changed(Some(&with(None)), Some(&a)));
        assert!(trusted_issuers_changed(
            Some(&a),
            Some(&with(Some(entry("https://b"))))
        ));
        assert!(trusted_issuers_changed(Some(&a), Some(&with(None))));
        assert!(trusted_issuers_changed(Some(&a), None));
    }

    #[test]
    fn subtrees_with_issuers_move_only_for_the_operator() {
        use crate::auth::AuthContext;
        use crate::nodes::properties::PropertyValue as V;
        use crate::nodes::Node;
        use std::collections::HashMap;
        let entry = V::Array(vec![V::Object(HashMap::from([(
            "issuer".to_string(),
            V::String("https://a".into()),
        )]))]);
        let config = Node {
            path: "/config/repos/r".into(),
            node_type: REPO_AUTH_CONFIG_NODE_TYPE.into(),
            properties: HashMap::from([("trusted_token_issuers".to_string(), entry)]),
            ..Default::default()
        };
        let plain = Node {
            path: "/config/repos".into(),
            node_type: "raisin:Folder".into(),
            ..Default::default()
        };
        let empty = Node {
            node_type: REPO_AUTH_CONFIG_NODE_TYPE.into(),
            ..Default::default()
        };
        let subtree = [&plain, &config];
        assert!(refuse_issuer_subtree(&AuthContext::system(), subtree).is_err());
        assert!(refuse_issuer_subtree(&AuthContext::system_as("function:x"), subtree).is_err());
        assert!(refuse_issuer_subtree(&AuthContext::system().as_operator(), subtree).is_ok());
        // no issuers in the subtree: nothing to protect
        assert!(refuse_issuer_subtree(&AuthContext::system(), [&plain, &empty]).is_ok());
    }
}

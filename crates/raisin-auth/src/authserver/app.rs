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

//! App clients: native and mobile apps that sign a person in through the
//! authorization server and receive a **normal identity session**.
//!
//! An MCP grant binds its token to an MCP endpoint (`aud` = the endpoint URL)
//! and every login path refuses such a token. An *app* grant names the
//! repository itself as the resource, `{issuer}/auth/{repo}`, and the token
//! endpoint answers it with the same session and tokens `POST /auth/{repo}/login`
//! gives: no `aud`, accepted by the WebSocket handshake and the identity HTTP
//! routes, refreshed at `POST /auth/{repo}/refresh`, listed and revoked at
//! `/auth/sessions`.
//!
//! This module holds the transport-agnostic pieces: recognising the resource,
//! turning an operator-configured app client into an [`OAuthClient`], cleaning
//! the device label, and the sealed *pending authorization* the authorization
//! endpoint hands to a delegated sign-in page.

use serde::{Deserialize, Serialize};

use super::error::{AuthServerError, AuthServerResult};
use super::model::{OAuthClient, TokenEndpointAuthMethod};
use super::pkce::CodeChallengeMethod;

/// Lifetime of a pending authorization (the time a person has to sign in and
/// press Approve on the delegated page), in seconds.
pub const PENDING_AUTHORIZATION_TTL_SECONDS: i64 = 600;

/// Longest accepted device label, in characters.
pub const MAX_DEVICE_NAME_CHARS: usize = 80;

/// The repository an app resource names, or `None` when `resource` is not of
/// the form `{origin}/auth/{repo}` (exactly two path segments, no query or
/// fragment). An MCP resource, which has an `/mcp/` marker, is never one.
pub fn parse_app_resource(resource: &str) -> Option<String> {
    let url = url::Url::parse(resource).ok()?;
    if url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.collect();
    // A trailing slash yields one empty last segment: tolerate it.
    let segments: Vec<&str> = match segments.as_slice() {
        [a, b, ""] => vec![*a, *b],
        other => other.to_vec(),
    };
    match segments.as_slice() {
        ["auth", repo] if !repo.is_empty() => Some((*repo).to_string()),
        _ => None,
    }
}

/// The canonical app resource URL for `repo` on `issuer` (no trailing slash).
pub fn app_resource_url(issuer: &str, repo: &str) -> String {
    format!("{}/auth/{repo}", issuer.trim_end_matches('/'))
}

/// Does the registered redirect URI `registered` allow `requested`
/// (RFC 8252 section 7.3)?
///
/// Exact string match, except for a registered `http` loopback IP literal
/// (`http://127.0.0.1/cb`, `http://[::1]/cb`) with NO port: it allows any port
/// on the request as long as scheme, host, path and query match exactly.
/// `localhost` is a name, not a loopback literal, and stays exact.
pub fn redirect_allowed(registered: &str, requested: &str) -> bool {
    if registered == requested {
        return true;
    }
    let (Ok(reg), Ok(req)) = (url::Url::parse(registered), url::Url::parse(requested)) else {
        return false;
    };
    let loopback_literal = match reg.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    reg.scheme() == "http"
        && loopback_literal
        && reg.port().is_none()
        && reg.username().is_empty()
        && reg.password().is_none()
        && req.scheme() == "http"
        && req.host() == reg.host()
        && req.username().is_empty()
        && req.password().is_none()
        && req.path() == reg.path()
        && req.query() == reg.query()
        && req.fragment().is_none()
}

/// The redirect URIs to register on the per-request app client: the listed
/// ones, plus `requested` itself when a listed loopback entry allows it.
pub fn app_redirect_uris(registered: &[String], requested: Option<&str>) -> Vec<String> {
    let mut out = registered.to_vec();
    if let Some(r) = requested {
        if registered.iter().any(|g| redirect_allowed(g, r)) && !out.iter().any(|o| o == r) {
            out.push(r.to_string());
        }
    }
    out
}

/// An operator-configured app client as a public [`OAuthClient`].
///
/// App clients are never stored: they are rebuilt from the repo's auth config
/// on every request, so removing one from the config revokes the ability to
/// sign in at the next request. They are public (PKCE is the only credential),
/// may use only the authorization-code grant, and get no refresh grant from
/// this server: the session they receive refreshes through the identity
/// refresh endpoint.
pub fn app_client(
    tenant_id: &str,
    client_id: &str,
    client_name: &str,
    redirect_uris: &[String],
) -> OAuthClient {
    OAuthClient {
        client_id: client_id.to_string(),
        client_secret_hash: None,
        tenant_id: tenant_id.to_string(),
        client_name: Some(client_name.to_string()),
        redirect_uris: redirect_uris.to_vec(),
        grant_types: vec!["authorization_code".to_string()],
        response_types: vec!["code".to_string()],
        scope: None,
        token_endpoint_auth_method: TokenEndpointAuthMethod::None,
        created_at: 0,
    }
}

/// Longest accepted device label in bytes (the character cap alone would let
/// four-byte characters quadruple it).
pub const MAX_DEVICE_NAME_BYTES: usize = 160;

/// Characters that do not belong in a one-line label a person reads: controls,
/// line and paragraph separators, and Unicode format characters (category Cf:
/// bidi overrides and isolates, zero-width spaces and joiners, the BOM, tag
/// characters), which can reorder or hide the text around them.
fn is_unsafe_label_char(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00AD}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}')
}

/// Trim a client-supplied device label, drop control and format characters,
/// and clamp it to [`MAX_DEVICE_NAME_CHARS`] characters and
/// [`MAX_DEVICE_NAME_BYTES`] bytes. `None` when nothing printable remains.
pub fn clean_device_name(raw: &str) -> Option<String> {
    let mut out = String::new();
    for c in raw.chars().filter(|c| !is_unsafe_label_char(*c)) {
        if out.chars().count() >= MAX_DEVICE_NAME_CHARS
            || out.len() + c.len_utf8() > MAX_DEVICE_NAME_BYTES
        {
            break;
        }
        out.push(c);
    }
    let out = out.trim().to_string();
    (!out.is_empty()).then_some(out)
}

/// A validated app authorization request that is waiting for a person to
/// approve it on the delegated sign-in page.
///
/// Sealed into the opaque `request` handle (see
/// [`AuthorizationCodeCodec::seal_pending`](super::AuthorizationCodeCodec::seal_pending)).
/// The page never sees or supplies any of these fields: it only passes the
/// handle back, so it cannot change the client, redirect URI or PKCE
/// challenge the approval applies to.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PendingAuthorization {
    /// Fixed discriminator, so a sealed authorization code can never be
    /// opened as a pending request or the other way round.
    pub kind: String,
    /// Random id, claimed once when the request is decided.
    pub id: String,
    /// Tenant the request was made against.
    pub tenant_id: String,
    /// Repository whose session the app will receive.
    pub repository: String,
    /// The app client.
    pub client_id: String,
    /// The validated redirect URI.
    pub redirect_uri: String,
    /// The client's opaque state, echoed on the redirect.
    pub state: Option<String>,
    /// PKCE challenge the code will be bound to.
    pub code_challenge: String,
    /// PKCE method.
    pub code_challenge_method: CodeChallengeMethod,
    /// Canonical app resource.
    pub resource: String,
    /// Name the consent page shows for the app.
    pub client_name: String,
    /// Label for the session ("Studio on Ada's Mac").
    pub device_name: Option<String>,
    /// Expiry (Unix seconds).
    pub expires_at: i64,
}

/// The `kind` value of a [`PendingAuthorization`].
pub const PENDING_KIND: &str = "app_authorization_request";

impl PendingAuthorization {
    /// Whether the request has passed its expiry instant.
    pub fn is_expired(&self, now: i64) -> bool {
        now >= self.expires_at
    }

    /// Reject a value that decoded but is not a pending authorization.
    pub(super) fn checked(self) -> AuthServerResult<Self> {
        if self.kind == PENDING_KIND {
            Ok(self)
        } else {
            Err(AuthServerError::InvalidRequest(
                "authorization request is not valid".to_string(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_resource_is_exactly_auth_slash_repo() {
        assert_eq!(
            parse_app_resource("https://db.example.com/auth/studio"),
            Some("studio".to_string())
        );
        assert_eq!(
            parse_app_resource("https://db.example.com/auth/studio/"),
            Some("studio".to_string())
        );
        for no in [
            "https://db.example.com/auth",
            "https://db.example.com/auth/studio/login",
            "https://db.example.com/auth/studio?x=1",
            "https://db.example.com/mcp/studio/main/a",
            "https://db.example.com/x/auth/studio",
            "not a url",
        ] {
            assert_eq!(parse_app_resource(no), None, "{no}");
        }
    }

    #[test]
    fn device_names_are_cleaned() {
        assert_eq!(clean_device_name("  Ada's Mac\n"), Some("Ada's Mac".into()));
        assert_eq!(clean_device_name("\u{7}\n "), None);
        assert_eq!(
            clean_device_name(&"x".repeat(500)).unwrap().chars().count(),
            80
        );
    }

    #[test]
    fn device_names_lose_format_characters_and_are_byte_capped() {
        // Bidi override, zero-width space, BOM, tag character, line separator.
        let raw = "Ada\u{202E}'s\u{200B} Mac\u{FEFF}\u{E0041}\u{2028}";
        assert_eq!(clean_device_name(raw), Some("Ada's Mac".into()));
        assert_eq!(clean_device_name("\u{200B}\u{202E}"), None);
        // 80 four-byte characters would be 320 bytes: the byte cap wins.
        let wide = "\u{1F600}".repeat(80);
        let got = clean_device_name(&wide).unwrap();
        assert!(got.len() <= MAX_DEVICE_NAME_BYTES, "{}", got.len());
        assert_eq!(got.chars().count(), 40);
    }

    #[test]
    fn app_clients_are_public_and_code_only() {
        let c = app_client(
            "t",
            "studio-desktop",
            "Studio",
            &["mstudio://cb".to_string()],
        );
        assert!(c.allows_grant_type("authorization_code"));
        assert!(!c.allows_grant_type("refresh_token"));
        assert!(!c.token_endpoint_auth_method.is_confidential());
        assert!(c.allows_redirect_uri("mstudio://cb"));
        assert!(!c.allows_redirect_uri("mstudio://cb/"));
    }

    #[test]
    fn loopback_literals_match_any_port_and_nothing_else_loosens() {
        let v4 = "http://127.0.0.1/callback";
        let v6 = "http://[::1]/callback";
        for ok in [
            "http://127.0.0.1:53682/callback",
            "http://127.0.0.1:1/callback",
            "http://127.0.0.1/callback",
        ] {
            assert!(redirect_allowed(v4, ok), "{ok}");
        }
        assert!(redirect_allowed(v6, "http://[::1]:4000/callback"));
        for bad in [
            "http://127.0.0.1:53682/other",
            "http://127.0.0.1:53682/callback/",
            "http://127.0.0.1:53682/callback?x=1",
            "https://127.0.0.1:53682/callback",
            "http://127.0.0.2:53682/callback",
            "http://localhost:53682/callback",
            "http://[::1]:53682/callback",
            "http://user@127.0.0.1:53682/callback",
            "http://evil.example/callback",
        ] {
            assert!(!redirect_allowed(v4, bad), "{bad}");
        }
        // localhost is not loopback by the RFC: exact only.
        assert!(!redirect_allowed(
            "http://localhost/callback",
            "http://localhost:53682/callback"
        ));
        // A registered port stays exact; custom schemes stay exact.
        assert!(!redirect_allowed(
            "http://127.0.0.1:53682/callback",
            "http://127.0.0.1:53683/callback"
        ));
        assert!(!redirect_allowed("mstudio://cb", "mstudio://cb?x=1"));
        // A non-loopback http redirect is never loosened.
        assert!(!redirect_allowed(
            "http://example.com/callback",
            "http://example.com:81/callback"
        ));
        let uris = app_redirect_uris(&[v4.to_string()], Some("http://127.0.0.1:9/callback"));
        assert_eq!(uris.len(), 2);
        assert_eq!(
            app_redirect_uris(&[v4.to_string()], Some("http://127.0.0.1:9/x")).len(),
            1
        );
    }
}

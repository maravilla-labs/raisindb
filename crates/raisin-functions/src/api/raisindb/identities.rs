// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! Tenant-identity operations for `RaisinFunctionApi` — and the policy gate.
//!
//! # The gate is here, and only here
//!
//! Both operations call [`RaisinFunctionApi::authorize_identities`] BEFORE
//! they touch a callback, mirroring `secrets.rs` and `email.rs`. The callbacks
//! themselves do no checking, so the one branch here is the whole gate.
//!
//! # What a function can never do: mark an address verified
//!
//! `email_verified` is not in the patch, and a caller that sends it is refused
//! rather than ignored. The flag means "the account holder has demonstrated
//! possession of this mailbox", and the ONLY thing that demonstrates it is the
//! magic-link verify step (a token that arrived in that mailbox came back).
//! A rename through this binding proves that somebody could type an address —
//! a buyer correcting a typo, an admin acting on a support ticket — and
//! carrying the old flag over to the new address would let an unverified
//! address inherit a verified one's trust. So an email change always goes out
//! with `email_verified: false`, and nothing here can flip it back.
//!
//! # Denials are loud
//!
//! A denied call is a `PermissionDenied` naming the block that would grant it
//! — never `None`, which would read exactly like "no such account".

use raisin_error::Result;
use serde_json::Value;

use super::RaisinFunctionApi;
use crate::api::callbacks::{IdentityCreateOpts, IdentityPatch};

/// Trim and lowercase an address. Mail addresses are matched
/// case-insensitively everywhere in the identity store (the email index is
/// keyed lowercased), so the binding normalises once, at the edge, and every
/// layer below sees one spelling.
pub(crate) fn normalise_email(raw: &str) -> String {
    raw.trim().to_lowercase()
}

/// Parse the JSON `patch` a function passed to `raisin.identities.update`.
///
/// Refuses — rather than ignores — keys the binding does not accept, so an
/// author who writes `email_verified: true` learns that it is not a thing this
/// API does instead of believing it silently worked.
pub(crate) fn parse_patch(patch: Value) -> Result<IdentityPatch> {
    let Value::Object(map) = patch else {
        return Err(raisin_error::Error::Validation(
            "[identities:invalid_patch] patch must be an object \
             { email?, password?, display_name? }"
                .to_string(),
        ));
    };

    let mut out = IdentityPatch::default();
    for (key, value) in map {
        match key.as_str() {
            "email" => {
                let email = normalise_email(expect_string(&key, &value)?);
                // The index is keyed by the part after '@'; an address without
                // one can never be found again, so refuse it here.
                if email.is_empty() || !email.contains('@') {
                    return Err(raisin_error::Error::Validation(format!(
                        "[identities:invalid_patch] email {email:?} is not an address"
                    )));
                }
                out.email = Some(email);
            }
            "password" => {
                let password = expect_string(&key, &value)?;
                if password.is_empty() {
                    return Err(raisin_error::Error::Validation(
                        "[identities:invalid_patch] password must not be empty".to_string(),
                    ));
                }
                out.password = Some(password.to_string());
            }
            "display_name" => {
                out.display_name = Some(expect_string(&key, &value)?.trim().to_string());
            }
            "email_verified" => {
                return Err(raisin_error::Error::Validation(
                    "[identities:invalid_patch] email_verified cannot be set by a function: \
                     a rename proves the address was typed, not that it is possessed. \
                     Only the magic-link verify step marks an address verified."
                        .to_string(),
                ));
            }
            other => {
                return Err(raisin_error::Error::Validation(format!(
                    "[identities:invalid_patch] unknown field {other:?}; \
                     accepted: email, password, display_name"
                )));
            }
        }
    }

    if out.is_empty() {
        return Err(raisin_error::Error::Validation(
            "[identities:invalid_patch] patch changes nothing".to_string(),
        ));
    }
    Ok(out)
}

/// `a***@example.com`. Audit lines carry neither the address nor a token.
fn mask_email(email: &str) -> String {
    match email.split_once('@') {
        Some((local, domain)) => {
            let first: String = local.chars().take(1).collect();
            format!("{first}***@{domain}")
        }
        None => "***".to_string(),
    }
}

fn expect_string<'a>(key: &str, value: &'a Value) -> Result<&'a str> {
    value.as_str().ok_or_else(|| {
        raisin_error::Error::Validation(format!(
            "[identities:invalid_patch] {key} must be a string"
        ))
    })
}

/// Parse the `opts` a function passed to `raisin.identities.create`.
///
/// Same stance as [`parse_patch`]: an unknown key is refused, not ignored, so
/// `email_verified: true` or `password: ...` cannot be believed to have worked.
pub(crate) fn parse_create_opts(opts: Value) -> Result<IdentityCreateOpts> {
    let map = match opts {
        Value::Null => serde_json::Map::new(),
        Value::Object(map) => map,
        _ => {
            return Err(raisin_error::Error::Validation(
                "[identities:invalid_opts] opts must be an object { display_name?, sign_in? }"
                    .to_string(),
            ))
        }
    };
    let mut out = IdentityCreateOpts::default();
    for (key, value) in map {
        match key.as_str() {
            "display_name" => {
                let name = expect_string(&key, &value)?.trim().to_string();
                out.display_name = if name.is_empty() { None } else { Some(name) };
            }
            "sign_in" => {
                out.sign_in = value.as_bool().ok_or_else(|| {
                    raisin_error::Error::Validation(
                        "[identities:invalid_opts] sign_in must be a boolean".to_string(),
                    )
                })?;
            }
            other => {
                return Err(raisin_error::Error::Validation(format!(
                    "[identities:invalid_opts] unknown option {other:?}; \
                     accepted: display_name, sign_in"
                )));
            }
        }
    }
    Ok(out)
}

/// At most this many creates per tenant+repo per window.
const CREATE_LIMIT: usize = 30;
const CREATE_WINDOW: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Sliding-window limiter state, per `identities-create:<tenant>:<repo>`.
/// In-process: it bounds a runaway or abused function on this node, which is
/// the defence in depth the design asks for; the real gate is the typed policy.
fn create_limiter() -> &'static std::sync::Mutex<
    std::collections::HashMap<String, std::collections::VecDeque<std::time::Instant>>,
> {
    static LIMITER: std::sync::OnceLock<
        std::sync::Mutex<
            std::collections::HashMap<String, std::collections::VecDeque<std::time::Instant>>,
        >,
    > = std::sync::OnceLock::new();
    LIMITER.get_or_init(Default::default)
}

/// Record one create for `key`; `false` when the window is already full.
pub(crate) fn create_rate_ok(key: &str, limit: usize, window: std::time::Duration) -> bool {
    let now = std::time::Instant::now();
    let mut map = create_limiter().lock().unwrap_or_else(|e| e.into_inner());
    let q = map.entry(key.to_string()).or_default();
    while q.front().is_some_and(|t| now.duration_since(*t) >= window) {
        q.pop_front();
    }
    if q.len() >= limit {
        return false;
    }
    q.push_back(now);
    true
}

fn not_configured(op: &str) -> raisin_error::Error {
    raisin_error::Error::Validation(format!(
        "Identity store not available on this execution path (cannot {op})"
    ))
}

impl RaisinFunctionApi {
    /// The policy gate for `raisin.identities.*`.
    fn authorize_identities(&self, op: &str) -> Result<()> {
        if self.identity_policy.enabled {
            return Ok(());
        }
        tracing::warn!(op, "raisin.identities denied by identity policy");
        Err(raisin_error::Error::PermissionDenied(format!(
            "[identities:policy_denied] cannot {op}: this function has no identity_policy \
             (identity access is denied by default). Grant it by adding \
             `identity_policy: {{ enabled: true }}` to the function's .node.yaml."
        )))
    }

    /// The gate for `raisin.identities.create`: needs `enabled` AND `create`,
    /// and `sign_in_on_create` when a sign-in token is requested. Each denial
    /// names the missing flag.
    fn authorize_identity_create(&self, sign_in: bool) -> Result<()> {
        let p = &self.identity_policy;
        let missing = if !p.enabled {
            Some("enabled: true")
        } else if !p.create {
            Some("create: true")
        } else if sign_in && !p.sign_in_on_create {
            Some("sign_in_on_create: true")
        } else {
            None
        };
        match missing {
            None => Ok(()),
            Some(flag) => {
                tracing::warn!(flag, "raisin.identities.create denied by identity policy");
                Err(raisin_error::Error::PermissionDenied(format!(
                    "[identities:policy_denied] cannot create: this function's identity_policy \
                     lacks `{flag}` (identity creation is denied by default). Grant it in the \
                     function's .node.yaml `identity_policy` block."
                )))
            }
        }
    }

    /// Back `raisin.identities.create(email, opts)`.
    pub(crate) async fn impl_identity_create(&self, email: &str, opts: Value) -> Result<Value> {
        // The policy gate runs first, before the opts are even looked at, so a
        // denied function learns nothing about what would have been accepted.
        // `sign_in` is read leniently here only to pick the flag to check; the
        // strict parse follows.
        let wants_sign_in = opts
            .get("sign_in")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.authorize_identity_create(wants_sign_in)?;
        let opts = parse_create_opts(opts)?;

        let email = normalise_email(email);
        let at = email.find('@');
        if email.is_empty() || at.is_none() || at == Some(0) || at == Some(email.len() - 1) {
            return Err(raisin_error::Error::Validation(format!(
                "[identities:invalid_email] {email:?} is not an address"
            )));
        }

        let cb = self
            .callbacks
            .identity_create
            .as_ref()
            .ok_or_else(|| not_configured("create"))?;

        let key = format!(
            "identities-create:{}:{}",
            self.context.tenant_id, self.context.repo_id
        );
        if !create_rate_ok(&key, CREATE_LIMIT, CREATE_WINDOW) {
            tracing::warn!(target: "audit", tenant = %self.context.tenant_id, repo = %self.context.repo_id, "identities.create rate limited");
            return Err(raisin_error::Error::Forbidden(format!(
                "[identities:rate_limited] more than {CREATE_LIMIT} identities created in this \
                 repository in the last 10 minutes; try again later"
            )));
        }

        let mut opts = opts;
        opts.issuer = self.bound_function_path.get().cloned().unwrap_or_default();
        let sign_in = opts.sign_in;
        let result = cb(email.clone(), opts).await?;
        let identity_id = result
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let function = self.bound_function_path.get().cloned().unwrap_or_default();
        let masked = mask_email(&email);

        tracing::info!(
            target: "audit",
            tenant = %self.context.tenant_id,
            repo = %self.context.repo_id,
            function = %function,
            actor = %self.context.actor,
            identity_id = %identity_id,
            email = %masked,
            sign_in,
            "identities.create"
        );
        Ok(result)
    }

    /// Back `raisin.identities.findByEmail(email)`.
    pub(crate) async fn impl_identity_find_by_email(&self, email: &str) -> Result<Option<Value>> {
        self.authorize_identities("findByEmail")?;
        let email = normalise_email(email);
        if email.is_empty() {
            return Err(raisin_error::Error::Validation(
                "[identities:invalid_email] email must not be empty".to_string(),
            ));
        }
        let cb = self
            .callbacks
            .identity_find_by_email
            .as_ref()
            .ok_or_else(|| not_configured("findByEmail"))?;
        cb(email).await
    }

    /// Back `raisin.identities.update(id, patch)`.
    pub(crate) async fn impl_identity_update(&self, id: &str, patch: Value) -> Result<Value> {
        self.authorize_identities("update")?;
        let id = id.trim();
        if id.is_empty() {
            return Err(raisin_error::Error::Validation(
                "[identities:invalid_id] identity id must not be empty".to_string(),
            ));
        }
        let patch = parse_patch(patch)?;
        let cb = self
            .callbacks
            .identity_update
            .as_ref()
            .ok_or_else(|| not_configured("update"))?;
        cb(id.to_string(), patch).await
    }
}

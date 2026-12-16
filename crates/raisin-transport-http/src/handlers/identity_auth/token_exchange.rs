// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! `POST /auth/{repo}/token-exchange`: sign in with a token a trusted issuer
//! signed (single sign-on from the hosting control plane into Studio).
//!
//! The body is `{ "token": "<compact JWS>" }`, the caller is unauthenticated.
//! The token is checked by [`super::sso_token::verify`] against the repo's
//! `trusted_token_issuers`; this module adds what needs storage:
//!
//! - **single use**: the token's `jti` is claimed once as a `raisin:OneTimeToken`
//!   node (`purpose: custom sso_jti`) that lives until `exp + 60 s` and is then
//!   pruned with every other one-time token;
//! - **identity**: found by (verified) email or created, never refused for
//!   `allow_registration` (the issuer vouches for the member), never for a
//!   disabled account either: a disabled identity is refused like any other
//!   failure;
//! - **access**: the `raisin:User` node of the repo is ensured and the token's
//!   `roles ∩ allowed_roles` are ADDED to it (roles granted in the repo are
//!   never removed);
//! - **answer**: exactly what `POST /auth/{repo}/login` answers.
//!
//! Every refusal of the token or its identity is the same 401 `INVALID_TOKEN`
//! with the same message; the reason goes to the log only. Faults of the
//! engine's own storage after the token was accepted are a 500.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use raisin_models::auth::{Identity, OneTimeToken, TokenPurpose, TrustedTokenIssuer};
use raisin_models::timestamp::StorageTimestamp;
use raisin_rocksdb::OneTimeTokenStore;

use super::helpers::{
    build_auth_response, create_session, extract_repos, generate_tokens_with_policy,
};
use super::policy::load_auth_policy;
use super::repo_auth_config::{resolve_repo_auth, resolve_trusted_issuers};
use super::sso_token::{self, JwksCache, VerifiedToken};
use super::types::AuthTokensResponse;
use super::user_node::{ensure_user_node, union_roles};
use crate::error::ApiError;
use crate::state::AppState;

/// How long a redeemed `jti` is remembered past the token's `exp`.
const JTI_GRACE_SECS: i64 = 60;
const ACTOR: &str = "system:token-exchange";
const JTI_PURPOSE: &str = "sso_jti";

#[derive(Debug, Deserialize)]
struct ExchangeRequest {
    token: String,
}

/// The one refusal every failed check answers with.
fn invalid_token() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "INVALID_TOKEN",
        "This sign-in link is invalid or has expired",
    )
}

fn server_fault(what: &str, e: impl std::fmt::Display) -> ApiError {
    tracing::error!(error = %e, "token exchange could not {what}");
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "TOKEN_EXCHANGE_FAILED",
        "Sign-in is temporarily unavailable",
    )
}

/// Identity of a redeemed token: stable per issuer and `jti`, a safe node name.
fn jti_token_id(issuer: &str, jti: &str) -> (String, String) {
    let hash = hex::encode(Sha256::digest(format!("{issuer}\n{jti}").as_bytes()));
    (format!("sso-{}", &hash[..32]), hash)
}

/// Metadata key holding `{ "<issuer>": "<sub>" }` for the identity.
const SUBJECTS_KEY: &str = "sso_subjects";

/// Record `(issuer, sub)` on `identity` the first time, refuse a different
/// `sub` from the same issuer afterwards.
fn bind_subject(identity: &mut Identity, verified: &VerifiedToken) -> Result<(), &'static str> {
    let entry = identity
        .metadata
        .entry(SUBJECTS_KEY.to_string())
        .or_insert_with(|| serde_json::json!({}));
    let Some(map) = entry.as_object_mut() else {
        // Someone wrote something else there: do not guess.
        return Err("subject binding unreadable");
    };
    match map.get(&verified.issuer).and_then(|v| v.as_str()) {
        Some(bound) if bound != verified.subject => Err("subject differs from the bound one"),
        Some(_) => Ok(()),
        None => {
            map.insert(
                verified.issuer.clone(),
                serde_json::Value::String(verified.subject.clone()),
            );
            Ok(())
        }
    }
}

/// Claim the token's `jti`. `false` when it was redeemed before.
async fn claim_jti(
    store: &OneTimeTokenStore,
    tenant_id: &str,
    verified: &VerifiedToken,
) -> Result<bool, ApiError> {
    let (token_id, hash) = jti_token_id(&verified.issuer, &verified.jti);
    let remembered_until = verified.expires_at.saturating_add(JTI_GRACE_SECS);
    let expires_at = StorageTimestamp::from_nanos(remembered_until.saturating_mul(1_000_000_000))
        .ok_or_else(|| server_fault("remember the token", "expiry out of range"))?;
    let record = OneTimeToken::new(
        token_id,
        tenant_id.to_string(),
        hash.clone(),
        hash[..8].to_string(),
        TokenPurpose::Custom {
            name: JTI_PURPOSE.to_string(),
        },
        verified.email.clone(),
        expires_at,
    );
    store
        .claim(&record)
        .await
        .map_err(|e| server_fault("remember the token", e))
}

/// ADD `roles` to the `roles` of the user node at `home`; nothing is removed.
async fn grant_roles(
    storage: &std::sync::Arc<raisin_rocksdb::RocksDBStorage>,
    tenant_id: &str,
    repo: &str,
    home: &str,
    roles: &[String],
) -> Result<(), String> {
    use raisin_core::services::node_service::NodeService;
    use raisin_models::auth::AuthContext;
    use raisin_models::nodes::properties::PropertyValue;

    if roles.is_empty() {
        return Ok(());
    }
    let service: NodeService<raisin_rocksdb::RocksDBStorage> = NodeService::new_with_context(
        storage.clone(),
        tenant_id.to_string(),
        repo.to_string(),
        // The ACL workspace's own branch (see `user_node::ACCESS_CONTROL_BRANCH`).
        "main".to_string(),
        "raisin:access_control".to_string(),
    )
    .with_auth(AuthContext::system());
    let node = service
        .get_by_path(home)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no user node at {home}"))?;
    let existing: Vec<PropertyValue> = match node.properties.get("roles") {
        Some(PropertyValue::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    if let Some(merged) = union_roles(&existing, roles) {
        service
            .update_property_by_path(home, "roles", PropertyValue::Array(merged))
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Everything after the HTTP envelope, so tests can drive it with a chosen
/// clock and key-set cache.
pub(super) async fn exchange(
    state: &AppState,
    tenant_id: &str,
    repo: &str,
    token: &str,
    issuers: &[TrustedTokenIssuer],
    cache: &JwksCache,
    now: i64,
) -> Result<AuthTokensResponse, ApiError> {
    let verified = match sso_token::verify(token, repo, issuers, cache, now).await {
        Ok(v) => v,
        Err(reason) => {
            tracing::info!(repo, ?reason, "token exchange refused");
            return Err(invalid_token());
        }
    };

    let repos = extract_repos(state)?;

    // Single use. Claimed before anything is issued, and a failure to record
    // it refuses the sign-in (fail closed, as the magic link does).
    let store = OneTimeTokenStore::new(repos.storage.clone(), tenant_id, repo);
    if !claim_jti(&store, tenant_id, &verified).await? {
        tracing::info!(repo, "token exchange refused: jti already redeemed");
        return Err(invalid_token());
    }

    // Identity by email; created verified when new.
    let existing = repos
        .identity
        .find_by_email(tenant_id, &verified.email)
        .await
        .map_err(|e| server_fault("look up the identity", e))?;
    let created = existing.is_none();
    let mut identity = match existing {
        Some(identity) => {
            if !identity.is_active {
                tracing::info!(repo, "token exchange refused: identity disabled");
                return Err(invalid_token());
            }
            identity
        }
        None => Identity::new(
            uuid::Uuid::new_v4().to_string(),
            tenant_id.to_string(),
            verified.email.clone(),
        ),
    };
    // Bind the identity to the issuer's subject. Linking an EXISTING identity by
    // email is the contract, but only the first subject an issuer ever used for
    // it may use it again: a later token of the same issuer carrying this
    // email with a different `sub` is refused like any other bad token.
    if let Err(reason) = bind_subject(&mut identity, &verified) {
        tracing::info!(repo, reason, "token exchange refused");
        return Err(invalid_token());
    }
    // The issuer vouches for the address (checked: `email_verified` was true).
    let was_verified = identity.email_verified;
    identity.email_verified = true;
    if identity.display_name.is_none() {
        identity.display_name = verified.name.clone();
    }
    super::helpers::on_mailbox_proven(
        &repos.session,
        Some(&raisin_rocksdb::OneTimeTokenStore::new(
            repos.storage.clone(),
            tenant_id,
            repo,
        )),
        tenant_id,
        &identity,
        was_verified,
    )
    .await?;

    repos
        .identity
        .upsert(tenant_id, &identity, ACTOR)
        .await
        .map_err(|e| server_fault("save the identity", e))?;
    if !created {
        repos
            .identity
            .record_successful_login(tenant_id, &identity.identity_id, ACTOR)
            .await
            .map_err(|e| server_fault("record the login", e))?;
    }

    let policy = load_auth_policy(state, tenant_id).await;
    let (session, _expires_at) = create_session(
        &repos.session,
        tenant_id,
        &identity.identity_id,
        "sso",
        policy.session_seconds(false),
        ACTOR,
    )
    .await?;

    // The repo's `raisin:User` node, with the token's roles ADDED to the
    // defaults. `ensure_user_node` only ever adds roles to an existing node,
    // so what was granted in the repo stays. Unlike a password login, a
    // failure here is fatal: the roles are the point of this sign-in.
    let repo_auth = resolve_repo_auth(state, tenant_id, repo).await;
    let mut roles = repo_auth.default_roles.clone();
    for role in &verified.roles {
        if !roles.contains(role) {
            roles.push(role.clone());
        }
    }
    let home = ensure_user_node(
        &repos.storage,
        tenant_id,
        repo,
        &identity.identity_id,
        &identity.email,
        identity.display_name.as_deref(),
        &roles,
    )
    .await
    .map_err(|e| server_fault("provision the user", e))?;

    // `ensure_user_node` leaves a node that is already active and bound to this
    // identity exactly as it is, so the roles are added here, to the node at
    // `home`, whether it was just made or found.
    grant_roles(&repos.storage, tenant_id, repo, &home, &verified.roles)
        .await
        .map_err(|e| server_fault("grant the roles", e))?;

    let tokens =
        generate_tokens_with_policy(state, &identity, &session, Some(repo), Some(&home), &policy)?;

    tracing::info!(
        identity_id = %identity.identity_id,
        repo,
        issuer = %verified.issuer,
        created,
        "User signed in through the token exchange"
    );
    Ok(build_auth_response(&identity, tokens, Some(home)))
}

/// Redeem a sign-in token for a session.
///
/// # Endpoint
/// POST /auth/{repo}/token-exchange   body: `{ "token": "<jws>" }`
pub async fn token_exchange_for_repo(
    State(state): State<AppState>,
    Extension(tenant_info): Extension<crate::middleware::TenantInfo>,
    Path(repo): Path<String>,
    body: Bytes,
) -> Result<Json<AuthTokensResponse>, ApiError> {
    // A body that is not `{ "token": "..." }` is the same refusal, not a 4xx
    // that tells a prober which part was wrong.
    let Ok(req) = serde_json::from_slice::<ExchangeRequest>(&body) else {
        return Err(invalid_token());
    };
    let tenant_id = &tenant_info.tenant_id;
    let issuers = resolve_trusted_issuers(&state, tenant_id, &repo).await;
    let response = exchange(
        &state,
        tenant_id,
        &repo,
        &req.token,
        &issuers,
        JwksCache::shared(),
        chrono::Utc::now().timestamp(),
    )
    .await?;
    Ok(Json(response))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verified(iss: &str, sub: &str) -> VerifiedToken {
        VerifiedToken {
            issuer: iss.into(),
            subject: sub.into(),
            email: "ada@example.com".into(),
            name: None,
            roles: vec![],
            jti: "j".into(),
            expires_at: 0,
        }
    }

    #[test]
    fn an_identity_is_bound_to_the_first_subject_of_an_issuer() {
        let mut id = Identity::new("i".into(), "t".into(), "ada@example.com".into());
        assert!(bind_subject(&mut id, &verified("https://a", "pw_1")).is_ok());
        assert!(bind_subject(&mut id, &verified("https://a", "pw_1")).is_ok());
        assert!(
            bind_subject(&mut id, &verified("https://a", "pw_2")).is_err(),
            "same email, other subject"
        );
        // Another issuer binds on its own.
        assert!(bind_subject(&mut id, &verified("https://b", "x")).is_ok());
        assert!(bind_subject(&mut id, &verified("https://b", "y")).is_err());
        // A malformed binding is refused, not overwritten.
        id.metadata
            .insert(SUBJECTS_KEY.into(), serde_json::json!("junk"));
        assert!(bind_subject(&mut id, &verified("https://a", "pw_1")).is_err());
    }

    #[test]
    fn the_jti_record_is_stable_per_issuer_and_jti() {
        let (id1, h1) = jti_token_id("https://a.test", "abc");
        let (id2, _) = jti_token_id("https://a.test", "abc");
        let (id3, _) = jti_token_id("https://b.test", "abc");
        let (id4, _) = jti_token_id("https://a.test", "abd");
        assert_eq!(id1, id2);
        assert_ne!(id1, id3, "another issuer's jti is another record");
        assert_ne!(id1, id4);
        assert!(
            id1.starts_with("sso-") && id1.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        );
        assert_eq!(h1.len(), 64);
    }
}

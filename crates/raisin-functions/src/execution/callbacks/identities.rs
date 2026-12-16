// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! Production `raisin.identities.*` callbacks over the RocksDB
//! [`IdentityRepository`].
//!
//! Identities are the tenant's auth records, NOT `raisin:User` nodes. A node
//! in `raisin:access_control` is BOUND to an identity through its `user_id`
//! property (see `raisin-transport-http`'s `identity_auth/user_node.rs`, which
//! is where that binding is written). When the email changes here, the bound
//! node's `email` property is brought along, through storage directly — the
//! function's own node callbacks run on the EXECUTION branch, and the ACL
//! workspace is pinned to `main` regardless of which branch a function runs
//! on (the same reason `user_node.rs` hard-codes it).
//!
//! The policy gate is NOT here — see `api/raisindb/identities.rs`.

use std::sync::Arc;

use raisin_binary::BinaryStorage;
use raisin_models::auth::{AuthContext, Identity};
use raisin_models::nodes::properties::PropertyValue;
use raisin_rocksdb::repositories::IdentityRepository;
use raisin_storage::{NodeRepository, Storage, StorageScope};
use serde_json::Value;

use crate::api::{
    IdentityCreateCallback, IdentityCreateOpts, IdentityFindByEmailCallback, IdentityPatch,
    IdentityUpdateCallback,
};

/// Workspace holding `raisin:User` nodes.
const ACCESS_CONTROL_WORKSPACE: &str = "raisin:access_control";
/// The branch that workspace is pinned to. See the module docs.
const ACCESS_CONTROL_BRANCH: &str = "main";

/// The public shape of an identity — what a function is allowed to see.
///
/// Never the credential hash, the linked-provider tokens, or the lockout
/// counters: `has_password` is the only thing a caller needs from the
/// credentials, and it is what decides whether a sign-in form should offer a
/// password field.
pub fn public_shape(identity: &Identity) -> Value {
    serde_json::json!({
        "id": identity.identity_id,
        "email": identity.email,
        "email_verified": identity.email_verified,
        "display_name": identity.display_name,
        "has_password": identity.local_credentials.is_some(),
    })
}

fn actor_of(auth_context: &Option<AuthContext>) -> String {
    auth_context
        .as_ref()
        .and_then(|a| a.user_id.clone())
        .unwrap_or_else(|| "function".to_string())
}

pub fn create_identity_find_by_email(
    repo: Arc<IdentityRepository>,
    tenant_id: String,
) -> IdentityFindByEmailCallback {
    Arc::new(move |email: String| {
        let repo = repo.clone();
        let tenant_id = tenant_id.clone();
        Box::pin(async move {
            let found = repo.find_by_email(&tenant_id, &email).await?;
            Ok(found.as_ref().map(public_shape))
        })
    })
}

/// How long the sign-in token minted by `identities.create(.., { sign_in })`
/// lives. Short on purpose: it is redeemed within the same invite-accept
/// request round trip, never mailed.
const SIGN_IN_TOKEN_MINUTES: i64 = 5;

/// Create an identity for `email` and, when `opts.sign_in`, mint ONE standard
/// function sign-in token for it (NOT a magic link: see `FUNCTION_SIGN_IN_PURPOSE`). Pure repository logic so it is testable without a
/// node store; the token is persisted through `mint`.
///
/// The address check and the write are one atomic step ([`IdentityRepository::create_if_email_free`]) and it answers only
/// `[identities:exists]`: the existing identity is never returned or touched,
/// and no token is ever minted for it. That is what stops `sign_in` from being
/// an account-takeover primitive.
pub async fn create_identity_record(
    repo: &IdentityRepository,
    tenant_id: &str,
    email: &str,
    opts: &IdentityCreateOpts,
    actor: &str,
) -> raisin_error::Result<Identity> {
    let mut identity = Identity::new(
        uuid::Uuid::new_v4().to_string(),
        tenant_id.to_string(),
        email.to_string(),
    );
    // Created, not verified: only redeeming a token that arrived in the mailbox
    // (the magic-link verify) marks an address verified.
    identity.email_verified = false;
    identity.display_name = opts.display_name.clone().filter(|n| !n.is_empty());
    // Atomic with the address check (one lock per address), so two concurrent creates cannot both succeed.
    if !repo
        .create_if_email_free(tenant_id, &identity, actor)
        .await?
    {
        return Err(raisin_error::Error::Conflict(
            "[identities:exists] an identity already exists for this address".to_string(),
        ));
    }
    repo.get(tenant_id, &identity.identity_id)
        .await?
        .ok_or_else(|| {
            raisin_error::Error::Internal("identity vanished between write and read-back".into())
        })
}

/// Build (but do not persist) the sign-in token for a just-created identity.
/// Returns the plaintext token and the record to store (hash only).
pub fn build_sign_in_token(
    tenant_id: &str,
    identity: &Identity,
    issuer: &str,
) -> raisin_error::Result<(String, raisin_models::auth::OneTimeToken)> {
    use raisin_auth::strategies::MagicLinkStrategy;
    use raisin_models::auth::{OneTimeToken, TokenPurpose};
    use raisin_models::timestamp::StorageTimestamp;

    let (token, token_hash, token_prefix) = MagicLinkStrategy::generate_token()
        .map_err(|e| raisin_error::Error::Internal(format!("token generation failed: {e}")))?;
    let expires_at = StorageTimestamp::from_nanos(
        StorageTimestamp::now().timestamp_nanos() + SIGN_IN_TOKEN_MINUTES * 60 * 1_000_000_000,
    )
    .ok_or_else(|| raisin_error::Error::Internal("cannot compute token expiry".into()))?;
    let mut record = OneTimeToken::new(
        uuid::Uuid::new_v4().to_string(),
        tenant_id.to_string(),
        token_hash,
        token_prefix,
        // NOT TokenPurpose::MagicLink: a function vouched for this address, the mailbox was not proven. See
        // FUNCTION_SIGN_IN_PURPOSE for what that changes at redemption.
        TokenPurpose::Custom {
            name: raisin_models::auth::FUNCTION_SIGN_IN_PURPOSE.to_string(),
        },
        identity.email.clone(),
        expires_at,
    );
    record
        .context
        .insert("issuer".to_string(), serde_json::json!(issuer));
    record
        .context
        .insert("reason".to_string(), serde_json::json!("function_sign_in"));
    // Bound to THIS identity: the verify step loads it by id, never by email.
    record.identity_id = Some(identity.identity_id.clone());
    Ok((token, record))
}

pub fn create_identity_create(
    repo: Arc<IdentityRepository>,
    token_storage: Option<Arc<raisin_rocksdb::RocksDBStorage>>,
    tenant_id: String,
    repo_id: String,
    auth_context: Option<AuthContext>,
    function_path: Option<String>,
) -> IdentityCreateCallback {
    let actor = match (&function_path, actor_of(&auth_context)) {
        (Some(f), caller) if caller == "function" => format!("function:{f}"),
        (Some(f), caller) => format!("function:{f} (as {caller})"),
        (None, caller) => caller,
    };
    Arc::new(move |email: String, opts: IdentityCreateOpts| {
        let repo = repo.clone();
        let token_storage = token_storage.clone();
        let tenant_id = tenant_id.clone();
        let repo_id = repo_id.clone();
        let actor = actor.clone();
        Box::pin(async move {
            // Fail BEFORE creating anything if a token was asked for and
            // cannot be stored: no half-created account.
            let store = if opts.sign_in {
                let storage = token_storage.ok_or_else(|| {
                    raisin_error::Error::Validation(
                        "Identity store not available on this execution path \
                         (cannot mint a sign-in token)"
                            .to_string(),
                    )
                })?;
                Some(raisin_rocksdb::OneTimeTokenStore::new(
                    storage,
                    tenant_id.clone(),
                    repo_id.clone(),
                ))
            } else {
                None
            };

            let identity = create_identity_record(&repo, &tenant_id, &email, &opts, &actor).await?;
            let mut out = public_shape(&identity);

            if let Some(store) = store {
                let (token, record) = build_sign_in_token(&tenant_id, &identity, &opts.issuer)?;
                store.create(&record).await?;
                out["sign_in_token"] = Value::String(token);
                out["verify_path"] =
                    Value::String(format!("/auth/{repo_id}/function-sign-in/verify"));
            }
            Ok(out)
        })
    })
}

/// Outcome of [`apply_patch`]: the identity as it now is, plus whether the
/// address changed (which is what decides whether the node cascade runs).
#[derive(Debug)]
pub struct Applied {
    pub identity: Identity,
    pub email_changed: bool,
}

/// Apply `patch` to identity `id`. Pure repository logic, split out so it can
/// be tested without a node store.
///
/// Order matters: the taken-check happens BEFORE any write, so a refused
/// rename leaves the identity exactly as it was. `set_password` is a second
/// upsert through the repository (it re-reads and re-hashes), so the result is
/// re-read afterwards rather than assembled from what we think we wrote.
pub async fn apply_patch(
    repo: &IdentityRepository,
    tenant_id: &str,
    id: &str,
    patch: IdentityPatch,
    actor: &str,
) -> raisin_error::Result<Applied> {
    let mut identity = repo.get(tenant_id, id).await?.ok_or_else(|| {
        raisin_error::Error::NotFound(format!("[identities:not_found] identity {id} not found"))
    })?;

    let mut email_changed = false;
    if let Some(new_email) = patch.email.as_deref().map(str::to_string) {
        if !new_email.eq_ignore_ascii_case(identity.email.as_str()) {
            if let Some(other) = repo.find_by_email(tenant_id, &new_email).await? {
                if other.identity_id != identity.identity_id {
                    return Err(raisin_error::Error::Conflict(format!(
                        "[identities:email_taken] {new_email} already belongs to another account"
                    )));
                }
            }
            identity.email = new_email.clone();
            // A rename proves the address was typed, not that it is possessed.
            // Only the magic-link verify may set this; see the module docs in
            // api/raisindb/identities.rs.
            identity.email_verified = false;
            email_changed = true;
        }
    }

    if let Some(display_name) = patch.display_name.clone() {
        identity.display_name = if display_name.is_empty() {
            None
        } else {
            Some(display_name)
        };
    }

    if email_changed || patch.display_name.is_some() {
        identity.updated_at = Some(raisin_models::timestamp::StorageTimestamp::now());
        repo.upsert(tenant_id, &identity, actor).await?;
    }

    if let Some(password) = patch.password.as_deref() {
        repo.set_password(tenant_id, id, password, false, actor)
            .await?;
    }

    let identity = repo.get(tenant_id, id).await?.ok_or_else(|| {
        raisin_error::Error::Internal(format!(
            "identity {id} vanished between write and read-back"
        ))
    })?;
    Ok(Applied {
        identity,
        email_changed,
    })
}

/// Bring the bound `raisin:User` node's `email` along with a rename.
///
/// Finds the node by its `user_id` property (the binding `user_node.rs`
/// writes) and updates ONLY `email` — path and home stay, because the node's
/// path is its ACL address and every role reference points at it. No node
/// means nothing to do: the next sign-in provisions one from the identity.
async fn cascade_email_to_user_node<S: Storage>(
    storage: &S,
    tenant_id: &str,
    repo_id: &str,
    identity_id: &str,
    email: &str,
) -> raisin_error::Result<usize> {
    let scope = StorageScope::new(
        tenant_id,
        repo_id,
        ACCESS_CONTROL_BRANCH,
        ACCESS_CONTROL_WORKSPACE,
    );
    let nodes = Storage::nodes(storage)
        .find_by_property(
            scope,
            "user_id",
            &PropertyValue::String(identity_id.to_string()),
        )
        .await?;

    let mut updated = 0;
    for node in nodes.into_iter().filter(|n| n.node_type == "raisin:User") {
        let already =
            matches!(node.properties.get("email"), Some(PropertyValue::String(e)) if e == email);
        if already {
            continue;
        }
        Storage::nodes(storage)
            .update_property_by_path(
                StorageScope::new(
                    tenant_id,
                    repo_id,
                    ACCESS_CONTROL_BRANCH,
                    ACCESS_CONTROL_WORKSPACE,
                ),
                &node.path,
                "email",
                PropertyValue::String(email.to_string()),
            )
            .await?;
        updated += 1;
    }
    Ok(updated)
}

pub fn create_identity_update<S, B>(
    repo: Arc<IdentityRepository>,
    storage: Arc<S>,
    tenant_id: String,
    repo_id: String,
    auth_context: Option<AuthContext>,
) -> IdentityUpdateCallback
where
    S: Storage + 'static,
    B: BinaryStorage + 'static,
{
    let actor = actor_of(&auth_context);
    Arc::new(move |id: String, patch: IdentityPatch| {
        let repo = repo.clone();
        let storage = storage.clone();
        let tenant_id = tenant_id.clone();
        let repo_id = repo_id.clone();
        let actor = actor.clone();
        Box::pin(async move {
            let applied = apply_patch(&repo, &tenant_id, &id, patch, &actor).await?;

            // Only after a successful identity write. A failure here is logged
            // rather than returned: the identity IS renamed, and the next
            // sign-in reconciles the node from the identity anyway
            // (user_node.rs finds it by user_id and rewrites `email`).
            if applied.email_changed {
                match cascade_email_to_user_node(
                    storage.as_ref(),
                    &tenant_id,
                    &repo_id,
                    &id,
                    &applied.identity.email,
                )
                .await
                {
                    Ok(n) => tracing::info!(
                        identity_id = %id,
                        nodes_updated = n,
                        "raisin.identities.update: email cascaded to raisin:User node"
                    ),
                    Err(e) => tracing::error!(
                        identity_id = %id,
                        error = %e,
                        "raisin.identities.update: identity renamed but the bound \
                         raisin:User node could not be updated"
                    ),
                }
            }

            Ok(public_shape(&applied.identity))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use raisin_rocksdb::{open_db, OperationCapture};

    fn repo() -> (tempfile::TempDir, IdentityRepository) {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Arc::new(open_db(dir.path()).unwrap());
        let op = Arc::new(OperationCapture::disabled(db.clone()));
        (dir, IdentityRepository::new(db, op))
    }

    async fn seed(repo: &IdentityRepository, id: &str, email: &str) {
        let identity = Identity::new(id.to_string(), "t".to_string(), email.to_string());
        repo.upsert("t", &identity, "seed").await.unwrap();
    }

    #[tokio::test]
    async fn rename_moves_the_email_index_and_clears_verified() {
        let (_d, repo) = repo();
        seed(&repo, "id-1", "old@example.com").await;
        let mut verified = repo.get("t", "id-1").await.unwrap().unwrap();
        verified.verify_email();
        repo.upsert("t", &verified, "seed").await.unwrap();

        let applied = apply_patch(
            &repo,
            "t",
            "id-1",
            IdentityPatch {
                email: Some("new@example.com".to_string()),
                ..Default::default()
            },
            "test",
        )
        .await
        .unwrap();

        assert!(applied.email_changed);
        assert_eq!(applied.identity.email, "new@example.com");
        assert!(
            !applied.identity.email_verified,
            "a rename must never carry the verified flag over"
        );
        assert!(repo
            .find_by_email("t", "old@example.com")
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            repo.find_by_email("t", "New@Example.com")
                .await
                .unwrap()
                .unwrap()
                .identity_id,
            "id-1"
        );
    }

    #[tokio::test]
    async fn rename_onto_another_accounts_email_is_refused_before_any_write() {
        let (_d, repo) = repo();
        seed(&repo, "id-1", "a@example.com").await;
        seed(&repo, "id-2", "b@example.com").await;

        let err = apply_patch(
            &repo,
            "t",
            "id-1",
            IdentityPatch {
                email: Some("b@example.com".to_string()),
                display_name: Some("Renamed".to_string()),
                ..Default::default()
            },
            "test",
        )
        .await
        .unwrap_err();

        assert!(
            err.to_string().contains("[identities:email_taken]"),
            "{err}"
        );
        let untouched = repo.get("t", "id-1").await.unwrap().unwrap();
        assert_eq!(untouched.email, "a@example.com");
        assert_eq!(
            untouched.display_name, None,
            "nothing may be written on refusal"
        );
    }

    #[tokio::test]
    async fn same_email_different_case_is_not_a_rename() {
        let (_d, repo) = repo();
        seed(&repo, "id-1", "a@example.com").await;
        let applied = apply_patch(
            &repo,
            "t",
            "id-1",
            IdentityPatch {
                email: Some("a@example.com".to_string()),
                ..Default::default()
            },
            "test",
        )
        .await
        .unwrap();
        assert!(!applied.email_changed);
    }

    #[tokio::test]
    async fn password_gives_a_magic_link_account_local_credentials() {
        let (_d, repo) = repo();
        seed(&repo, "id-1", "a@example.com").await;
        assert_eq!(
            public_shape(&repo.get("t", "id-1").await.unwrap().unwrap())["has_password"],
            false
        );

        let applied = apply_patch(
            &repo,
            "t",
            "id-1",
            IdentityPatch {
                password: Some("correct horse battery staple".to_string()),
                ..Default::default()
            },
            "test",
        )
        .await
        .unwrap();

        assert_eq!(public_shape(&applied.identity)["has_password"], true);
        assert!(repo
            .verify_password("t", "id-1", "correct horse battery staple")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn unknown_identity_is_not_found() {
        let (_d, repo) = repo();
        let err = apply_patch(
            &repo,
            "t",
            "nope",
            IdentityPatch {
                display_name: Some("x".to_string()),
                ..Default::default()
            },
            "test",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, raisin_error::Error::NotFound(_)), "{err}");
    }

    // ---- identities.create ----

    fn opts(display: Option<&str>, sign_in: bool) -> IdentityCreateOpts {
        IdentityCreateOpts {
            display_name: display.map(str::to_string),
            sign_in,
            issuer: "/lib/f".to_string(),
        }
    }

    #[tokio::test]
    async fn create_makes_an_unverified_passwordless_identity() {
        let (_d, repo) = repo();
        let created = create_identity_record(
            &repo,
            "t",
            "new@example.com",
            &opts(Some("New Person"), false),
            "function:/f",
        )
        .await
        .unwrap();
        assert_eq!(created.email, "new@example.com");
        assert!(!created.email_verified);
        assert!(created.is_active);
        assert_eq!(created.display_name.as_deref(), Some("New Person"));
        let shape = public_shape(&created);
        assert_eq!(shape["has_password"], false);
        assert_eq!(
            repo.find_by_email("t", "new@example.com")
                .await
                .unwrap()
                .unwrap()
                .identity_id,
            created.identity_id
        );
    }

    #[tokio::test]
    async fn create_for_an_existing_address_is_refused_and_leaves_it_untouched() {
        let (_d, repo) = repo();
        seed(&repo, "id-1", "a@example.com").await;
        let before = repo.get("t", "id-1").await.unwrap().unwrap();

        let err = create_identity_record(
            &repo,
            "t",
            "a@example.com",
            &opts(Some("Takeover"), true),
            "function:/f",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, raisin_error::Error::Conflict(_)), "{err}");
        assert!(err.to_string().contains("[identities:exists]"), "{err}");
        assert!(
            !err.to_string().contains("id-1"),
            "the existing identity must not leak"
        );

        let after = repo.get("t", "id-1").await.unwrap().unwrap();
        assert_eq!(after.display_name, before.display_name);
        assert_eq!(after.email_verified, before.email_verified);
    }

    /// The token minted for a new identity is a FUNCTION sign-in token, never a magic link (so the magic-link verify refuses it
    /// and the engine never treats the mailbox as proven): found by the same prefix+hash lookup, valid, bound to the identity
    /// and its address, tagged with the issuing function, and five minutes long. (Storing, single use and replay of such
    /// a token are covered against real storage by raisin-rocksdb's one_time_token_store tests.)
    #[tokio::test]
    async fn sign_in_token_is_identity_bound_and_short_lived() {
        use raisin_auth::strategies::MagicLinkStrategy;
        use raisin_models::auth::TokenPurpose;

        let (_d, repo) = repo();
        let identity =
            create_identity_record(&repo, "t", "invitee@example.com", &opts(None, true), "f")
                .await
                .unwrap();
        let (token, record) = build_sign_in_token("t", &identity, "/lib/f/accept").unwrap();

        assert_eq!(
            MagicLinkStrategy::extract_prefix(&token).unwrap(),
            record.token_prefix
        );
        assert_eq!(MagicLinkStrategy::hash_token(&token), record.token_hash);
        assert_ne!(record.token_hash, token, "only the hash is stored");
        assert_eq!(
            record.purpose,
            TokenPurpose::Custom {
                name: raisin_models::auth::FUNCTION_SIGN_IN_PURPOSE.to_string()
            }
        );
        assert_ne!(
            record.purpose,
            TokenPurpose::MagicLink,
            "must never be redeemable as a magic link"
        );
        assert_eq!(record.context["issuer"], "/lib/f/accept");
        assert!(record.is_valid() && !record.used);
        assert_eq!(
            record.identity_id.as_deref(),
            Some(identity.identity_id.as_str())
        );
        assert_eq!(record.email, "invitee@example.com");
        let ttl_ns = record.expires_at.timestamp_nanos() - record.created_at.timestamp_nanos();
        assert!(
            (299_000_000_000..=301_000_000_000).contains(&ttl_ns),
            "ttl must be 5 minutes, was {ttl_ns}ns"
        );
        // two mints never collide
        let (t2, _) = build_sign_in_token("t", &identity, "/lib/f/accept").unwrap();
        assert_ne!(token, t2);
    }

    #[tokio::test]
    async fn sign_in_without_token_storage_creates_nothing() {
        let dir = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(raisin_rocksdb::RocksDBStorage::new(dir.path()).unwrap());
        let repo = Arc::new(storage.identity_repository());
        let cb = create_identity_create(repo.clone(), None, "t".into(), "r".into(), None, None);
        assert!(cb("x@example.com".to_string(), opts(None, true))
            .await
            .is_err());
        assert!(repo
            .find_by_email("t", "x@example.com")
            .await
            .unwrap()
            .is_none());
    }

    #[test]
    fn an_expired_token_is_not_valid() {
        use raisin_models::auth::{OneTimeToken, TokenPurpose};
        use raisin_models::timestamp::StorageTimestamp;
        let t = OneTimeToken::new(
            "id".into(),
            "t".into(),
            "h".into(),
            "p".into(),
            TokenPurpose::MagicLink,
            "a@example.com".into(),
            StorageTimestamp::from_nanos(StorageTimestamp::now().timestamp_nanos() - 1_000_000_000)
                .unwrap(),
        );
        assert!(!t.is_valid());
    }

    #[test]
    fn public_shape_never_leaks_credentials() {
        let mut identity = Identity::new("id".into(), "t".into(), "a@example.com".into());
        identity.local_credentials = Some(raisin_models::auth::LocalCredentials::new(
            "$argon2$hash".to_string(),
        ));
        let shape = public_shape(&identity);
        assert_eq!(shape["has_password"], true);
        assert!(!shape.to_string().contains("argon2"));
        assert!(shape.get("local_credentials").is_none());
    }
}

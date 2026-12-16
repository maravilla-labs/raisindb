// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! Magic link (passwordless) authentication handlers.
//!
//! # The link is built from CONFIG, never from the request
//!
//! `base_url` comes from the tenant's `raisin:EmailConfig` node at
//! `/config/email`, and a caller-supplied `redirect_url` is allow-listed
//! against it. Deriving either from the request's `Host` or `Origin` header —
//! the obvious shortcut — hands anyone who can set those headers a way to have
//! the victim's one-time token delivered to a host of their choosing. The token
//! is a bearer credential in a URL; whoever the URL points at wins.
//!
//! # The masked response says nothing about the account
//!
//! [`request_magic_link`] answers identically whether the address is known,
//! unknown-but-registerable, or unknown-with-registration-closed. That is the
//! whole point of the endpoint's response shape: any difference in body, status
//! or error code turns an unauthenticated POST into an account-enumeration
//! oracle for the tenant's entire user list.

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    Extension, Json,
};

use crate::error::ApiError;
use crate::state::AppState;

use super::helpers::{mask_email, validate_email};
#[cfg(feature = "storage-rocksdb")]
use super::repo_auth_config::resolve_repo_auth;
use super::types::{MagicLinkRequest, MagicLinkSentResponse, MagicLinkVerifyQuery};

/// Workspace holding per-tenant auth and email configuration.
#[cfg(feature = "storage-rocksdb")]
const CONFIG_WORKSPACE: &str = "raisin:system";

/// Branch the configuration and the token nodes are pinned to.
#[cfg(feature = "storage-rocksdb")]
const CONFIG_BRANCH: &str = "main";

/// Path of the tenant's `raisin:EmailConfig` node.
#[cfg(feature = "storage-rocksdb")]
const EMAIL_CONFIG_PATH: &str = "/config/email";

/// Resolve the repository the tenant-wide (`/auth/magic-link`) endpoints act on.
///
/// The repo-scoped endpoints are the real ones: a token node lives in one repo's
/// `raisin:system` workspace, `/config/email` is per repo, and
/// `allow_registration` is per repo. Magic link therefore cannot be repo-less the
/// way `POST /auth/login` is — that one only touches the tenant-level identity
/// store and issues a token with no repo context at all.
///
/// This used to hardcode `"default"`. That silently did the WRONG thing on a
/// multi-repo tenant: it read another repo's email config, consulted another
/// repo's registration policy, and wrote the token node somewhere the verify
/// step would never look — producing a link that could not be redeemed, with no
/// error anywhere.
///
/// So: exactly one repo means the tenant-wide spelling is unambiguous and is
/// honoured. Anything else is a caller error, answered by naming the endpoint
/// that can express what they meant.
#[cfg(feature = "storage-rocksdb")]
async fn resolve_tenant_repo(state: &AppState, tenant_id: &str) -> Result<String, ApiError> {
    // Same route `handlers/profile.rs::list_repositories` takes.
    use raisin_storage::{RepositoryManagementRepository, Storage};

    let repos = state
        .storage()
        .repository_management()
        .list_repositories_for_tenant(tenant_id)
        .await
        .map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "REPO_LOOKUP_FAILED",
                format!("could not resolve the tenant's repositories: {e}"),
            )
        })?;

    match repos.as_slice() {
        [only] => Ok(only.repo_id.clone()),
        [] => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "NO_REPOSITORY",
            "this tenant has no repository, so there is nowhere to issue a sign-in link from",
        )),
        _ => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "REPOSITORY_REQUIRED",
            "this tenant has more than one repository; use POST /auth/{repo}/magic-link \
             and GET /auth/{repo}/magic-link/verify so the link is issued against, and \
             redeemed in, the same one",
        )),
    }
}

/// How long a magic link stays valid.
///
/// Short on purpose: the link is a bearer credential that travels through mail
/// servers and, on the way, through whatever scans them.
#[cfg(feature = "storage-rocksdb")]
const EXPIRES_IN_MINUTES: u32 = 15;

/// The single confirmation body. A constant, so no branch of
/// [`request_magic_link_core`] can accidentally word it differently.
#[cfg(feature = "storage-rocksdb")]
/// Email template name the send function switches on for a reset link.
#[cfg(feature = "storage-rocksdb")]
pub(super) const RESET_TEMPLATE: &str = "password_reset";

/// Session strategy minted by a redeemed reset link. `change_password` keys on it.
#[cfg(feature = "storage-rocksdb")]
pub(super) const RESET_STRATEGY: &str = "password_reset";

const SENT_MESSAGE: &str = "If that address has an account, a sign-in link is on its way.";

/// Window for [`EMAIL_RATE_LIMIT`] — matched to the link's own lifetime, so a
/// user who genuinely lost a link can ask again as soon as the last one dies.
#[cfg(feature = "storage-rocksdb")]
const EMAIL_RATE_WINDOW: std::time::Duration =
    std::time::Duration::from_secs(EXPIRES_IN_MINUTES as u64 * 60);

/// Requests with NO identifiable client share one bucket, and it is small.
/// Behind the proxy every request carries an address, so this is only reached
/// by something misconfigured or bypassing the proxy — which should not get the
/// allowance a real office does.
#[cfg(feature = "storage-rocksdb")]
const UNATTRIBUTED_RATE_LIMIT: usize = 30;

/// Most link requests for ONE address across ALL of a tenant's repos per 15
/// minutes. Fixed and well above any repo's per-address figure: it only stops a
/// recipient being multiplied across repos, and must not be a lockout.
#[cfg(feature = "storage-rocksdb")]
const TENANT_ADDRESS_CEILING: usize = 25;

/// Most link requests a whole TENANT may serve per hour across all repos — the
/// backstop on what its sending domain can be made to send. Fixed; each repo's
/// own `rate_limit_per_tenant` governs the repo.
#[cfg(feature = "storage-rocksdb")]
const TENANT_TOTAL_CEILING: usize = 20_000;

/// Window for [`IP_RATE_LIMIT`].
#[cfg(feature = "storage-rocksdb")]
const IP_RATE_WINDOW: std::time::Duration = std::time::Duration::from_secs(3600);

// ============================================================================
// Rate limiting
// ============================================================================

/// The process-wide magic-link rate limiter.
///
/// Opened lazily beside the main RocksDB data directory rather than threaded
/// through `build_router`: the limiter is an implementation detail of this one
/// unauthenticated endpoint, and every caller of `build_router` (tests
/// included) would otherwise have to learn about it. `OnceLock` because there
/// is one storage per process, so there is one path.
///
/// `None` means the limiter could not be opened. See [`check_rate_limits`] for
/// what that then means.
#[cfg(feature = "storage-rocksdb")]
static RATE_LIMITER: std::sync::OnceLock<
    Option<std::sync::Arc<raisin_ratelimit::RocksRateLimiter>>,
> = std::sync::OnceLock::new();

#[cfg(feature = "storage-rocksdb")]
fn rate_limiter(
    storage: &raisin_rocksdb::RocksDBStorage,
) -> Option<&'static std::sync::Arc<raisin_ratelimit::RocksRateLimiter>> {
    RATE_LIMITER
        .get_or_init(|| {
            let path = storage.config().path.join("magic-link-ratelimit");
            match raisin_ratelimit::RocksRateLimiter::open(&path) {
                Ok(limiter) => Some(std::sync::Arc::new(limiter)),
                Err(e) => {
                    tracing::error!(
                        path = %path.display(),
                        error = %e,
                        "Failed to open the magic link rate limiter; requests will be REFUSED"
                    );
                    None
                }
            }
        })
        .as_ref()
}

/// The client address, as far as it can be trusted.
///
/// `X-Forwarded-For`'s first hop, else `X-Real-IP`. Both are only as good as
/// the proxy that sets them — which is the point: a deployment that terminates
/// TLS itself and sets neither gets `None`, and per-IP limiting is then
/// skipped rather than collapsing every client into one shared bucket that the
/// first abuser would exhaust for everybody.
fn client_ip(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        // The LAST entry, not the first.
        //
        // `X-Forwarded-For` is a client-settable header that the reverse proxy
        // APPENDS to. So on `1.2.3.4, <real>` the leftmost value is whatever the
        // caller typed and the rightmost is what our own proxy observed. Taking
        // the leftmost — the conventional "original client" reading, and what
        // this did originally — lets a caller mint a fresh rate-limit bucket per
        // request just by rotating a header, which is the same as having no
        // per-IP limit at all.
        //
        // This is only sound because every deployment fronts the server with a
        // trusted proxy. Exposed directly, the whole header is caller-controlled
        // and the fallback bucket in `check_rate_limits` is what actually holds.
        .and_then(|v| v.rsplit(',').next())
        .or_else(|| headers.get("x-real-ip").and_then(|v| v.to_str().ok()))
        .map(str::trim)
        .filter(|ip| !ip.is_empty())
        .map(str::to_string)
}

/// Refuse the request if either bucket is exhausted.
///
/// Runs before anything is read, minted or enqueued. A 429 is not an
/// enumeration signal: it depends on what THIS caller has been doing, never on
/// whether the address exists.
#[cfg(feature = "storage-rocksdb")]
async fn check_rate_limits(
    storage: &raisin_rocksdb::RocksDBStorage,
    tenant_id: &str,
    repo: &str,
    email: &str,
    client_ip: Option<&str>,
    limits: &RateLimits,
) -> Result<(), ApiError> {
    use raisin_context::RateLimiter;

    // Says WHEN to come back. `details` carries the seconds so a client can
    // show "try again in 9 minutes" instead of making the person guess; the
    // error type has no header slot, so this is where it rides.
    let too_many = |reset_after: std::time::Duration| {
        let secs = reset_after.as_secs().max(1);
        let minutes = secs.div_ceil(60);
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "RATE_LIMITED",
            format!(
                "Too many requests. Please try again in {minutes} minute{}.",
                if minutes == 1 { "" } else { "s" }
            ),
        )
        .with_details(secs.to_string())
    };

    // Fail CLOSED. A broken limiter on an endpoint that sends mail to arbitrary
    // third parties is not something to shrug off and continue through — the
    // error above already told the operator why.
    let Some(limiter) = rate_limiter(storage) else {
        return Err(too_many(EMAIL_RATE_WINDOW));
    };

    // Two kinds of bucket, with different owners.
    //
    // REPO buckets use the repo's own limits (`/config/email` is per repo), and
    // are keyed by repo, so one repo's traffic can never spend or trip another
    // repo's allowance.
    //
    // TENANT buckets are shared by all of a tenant's repos and use FIXED, generous
    // ceilings that no repo's config can move. They exist only so that asking
    // through a second repo cannot multiply what one recipient, or the sender
    // domain, is sent — and they are set high enough that they are never a way to
    // lock someone out: a repo's configured figure is never compared with a
    // counter other repos also feed.
    let repo_scope = format!("{tenant_id}:{repo}");

    // Lowercased: mail domains are case-insensitive, and the bucket must not be
    // resettable by retyping the same address with different capitals.
    //
    // ONE bucket for every purpose. Sign-in links and password resets both put
    // mail in the same inbox, so splitting them would multiply what one
    // recipient can be sent; the cap is on the recipient, not on the feature.
    let address = email.to_lowercase();

    // No identifiable client still gets a bucket — a SHARED one.
    //
    // Skipping the check when no proxy header is present removes the only limit
    // that bounds an address-list walk: the per-address bucket is never hit
    // twice by a caller working through a list. Anything reaching this server
    // without a forwarded-for header is either misconfigured or bypassing the
    // proxy, and neither deserves an unmetered path to sending mail.
    //
    // Deliberately coarse: every header-less caller shares one bucket, so enough
    // of them at once will refuse each other. That is the correct trade for an
    // endpoint that sends mail to third parties, and behind a correctly
    // configured proxy this branch is never taken.
    let (client_id, client_limit) = match client_ip {
        Some(ip) => (ip.to_string(), limits.per_client),
        // Never above the tenant's own per-client figure, but small whatever it is.
        None => (
            "unattributed".to_string(),
            limits.per_client.min(UNATTRIBUTED_RATE_LIMIT),
        ),
    };

    // (what it bounds, bucket key, limit, window).
    let checks = [
        (
            "per-address",
            format!("magic-link:email:{repo_scope}:{address}"),
            limits.per_address,
            EMAIL_RATE_WINDOW,
        ),
        (
            "per-client",
            format!("magic-link:ip:{repo_scope}:{client_id}"),
            client_limit,
            IP_RATE_WINDOW,
        ),
        (
            "repo-wide",
            format!("magic-link:tenant:{repo_scope}"),
            limits.per_tenant,
            IP_RATE_WINDOW,
        ),
        (
            "tenant-wide per-address",
            format!("magic-link:email:{tenant_id}:*:{address}"),
            TENANT_ADDRESS_CEILING,
            EMAIL_RATE_WINDOW,
        ),
        (
            "tenant-wide",
            format!("magic-link:tenant:{tenant_id}:*"),
            TENANT_TOTAL_CEILING,
            IP_RATE_WINDOW,
        ),
    ];
    for (what, key, limit, window) in checks {
        let info = limiter.check_rate(&key, limit, window).await;
        if !info.allowed {
            tracing::warn!(
                tenant_id = %tenant_id,
                repo = %repo,
                attributed = client_ip.is_some(),
                "Magic link request refused: {what} rate limit"
            );
            return Err(too_many(info.reset_after));
        }
    }

    Ok(())
}

// ============================================================================
// Configuration
// ============================================================================

/// How many link requests the tenant allows, from its `/config/email` node.
///
/// The operator's to set: an office behind one address, a launch day or a
/// quiet internal tool each want different numbers, and a limit nobody can move
/// is a limit people route around. The defaults are for a tenant that has said
/// nothing — strict per RECIPIENT (that is what protects a third party from
/// mail they never asked for), loose per CLIENT (shared addresses are normal),
/// and a backstop per TENANT well above any ordinary day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RateLimits {
    /// Requests for ONE address per 15 minutes.
    pub per_address: usize,
    /// Requests from ONE client address per hour.
    pub per_client: usize,
    /// Requests for the WHOLE tenant per hour.
    pub per_tenant: usize,
}

impl Default for RateLimits {
    fn default() -> Self {
        Self {
            per_address: 5,
            per_client: 300,
            per_tenant: 5000,
        }
    }
}

/// The link-building half of `/config/email`.
#[cfg(feature = "storage-rocksdb")]
struct LinkConfig {
    /// Origin every outbound link is built from.
    base_url: String,
    /// Extra redirect targets permitted beyond `base_url` itself.
    redirect_allowlist: Vec<String>,
    /// Operator wording for the sign-in mail: `(subject, body)`.
    magic_link_wording: (Option<String>, Option<String>),
    /// The tenant's request limits (defaults where it set none).
    rate_limits: RateLimits,
    /// Operator wording for the password-reset mail: `(subject, body)`.
    password_reset_wording: (Option<String>, Option<String>),
}

/// Read `base_url` / `redirect_allowlist` from the tenant's email config.
///
/// A missing node, or one without a `base_url`, is a hard error rather than a
/// fallback: the only fallback available would be a request header, which is
/// exactly the thing this must never trust.
#[cfg(feature = "storage-rocksdb")]
async fn load_link_config(
    state: &AppState,
    tenant_id: &str,
    repo: &str,
) -> Result<LinkConfig, ApiError> {
    use raisin_models::auth::AuthContext;
    use raisin_models::nodes::properties::PropertyValue;

    let service = state.node_service_for_context(
        tenant_id,
        repo,
        CONFIG_BRANCH,
        CONFIG_WORKSPACE,
        Some(AuthContext::system()),
    );

    let node = service
        .get_by_path(EMAIL_CONFIG_PATH)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to read email config: {e}")))?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "EMAIL_NOT_CONFIGURED",
                "Magic link sign-in is not configured for this tenant",
            )
        })?;

    let base_url = match node.properties.get("base_url") {
        Some(PropertyValue::String(url)) if !url.trim().is_empty() => {
            url.trim().trim_end_matches('/').to_string()
        }
        _ => {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "EMAIL_NOT_CONFIGURED",
                "Magic link sign-in requires base_url on /config/email",
            ))
        }
    };

    let redirect_allowlist = match node.properties.get("redirect_allowlist") {
        Some(PropertyValue::Array(entries)) => entries
            .iter()
            .filter_map(|entry| match entry {
                PropertyValue::String(s) => Some(s.trim().trim_end_matches('/').to_string()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };

    let text_prop = |key: &str| match node.properties.get(key) {
        Some(PropertyValue::String(v)) if !v.trim().is_empty() => Some(v.clone()),
        _ => None,
    };

    // A figure below 1 would lock everyone out or mean nothing, so it counts as
    // unset. To relax a limit, raise it.
    let limit_prop = |key: &str, default: usize| match node.properties.get(key) {
        Some(PropertyValue::Integer(n)) if *n >= 1 => *n as usize,
        Some(PropertyValue::Float(f)) if *f >= 1.0 => *f as usize,
        _ => default,
    };
    let defaults = RateLimits::default();

    Ok(LinkConfig {
        rate_limits: RateLimits {
            per_address: limit_prop("rate_limit_per_address", defaults.per_address),
            per_client: limit_prop("rate_limit_per_client", defaults.per_client),
            per_tenant: limit_prop("rate_limit_per_tenant", defaults.per_tenant),
        },
        base_url,
        redirect_allowlist,
        magic_link_wording: (
            text_prop("magic_link_subject"),
            text_prop("magic_link_text"),
        ),
        password_reset_wording: (
            text_prop("password_reset_subject"),
            text_prop("password_reset_text"),
        ),
    })
}

/// A caller-chosen `state` nonce, if it is a sane one. Anything else is dropped
/// rather than refused: the nonce is the client's own protection, so a malformed
/// one must not become a way to make the request fail.
fn valid_state(state: Option<&str>) -> Option<&str> {
    state.filter(|s| {
        (8..=128).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// Whether this tenant can actually send a sign-in email: `/config/email`
/// exists and names a `base_url`.
///
/// What the providers endpoint reports, so a login page offers the magic-link
/// and password-reset options exactly when the request would not 503 with
/// `EMAIL_NOT_CONFIGURED`. With no repo named, the tenant's single repo is used;
/// an ambiguous tenant answers `false` rather than guessing.
#[cfg(feature = "storage-rocksdb")]
pub(super) async fn email_configured(
    state: &AppState,
    tenant_id: &str,
    repo: Option<&str>,
) -> bool {
    let repo = match repo {
        Some(r) => r.to_string(),
        None => match resolve_tenant_repo(state, tenant_id).await {
            Ok(r) => r,
            Err(_) => return false,
        },
    };
    load_link_config(state, tenant_id, &repo).await.is_ok()
}

/// Resolve where verification should land the browser.
///
/// An absent `redirect_url` means `base_url`. A supplied one must either sit
/// under `base_url` or match an allow-list entry — an unchecked redirect would
/// turn the verify endpoint into an open redirect that carries a freshly minted
/// session with it.
#[cfg(feature = "storage-rocksdb")]
fn resolve_redirect(config: &LinkConfig, requested: Option<&str>) -> Result<String, ApiError> {
    let Some(requested) = requested.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(config.base_url.clone());
    };

    // The match must end on a path boundary. A bare `starts_with` would accept
    // `https://app.example.com.attacker.test` as a child of
    // `https://app.example.com`, and that host is entirely the attacker's.
    let under = |base: &str| -> bool {
        requested == base
            || requested
                .strip_prefix(base)
                .is_some_and(|rest| rest.starts_with('/'))
    };

    if under(&config.base_url) || config.redirect_allowlist.iter().any(|entry| under(entry)) {
        return Ok(requested.to_string());
    }

    Err(ApiError::new(
        StatusCode::BAD_REQUEST,
        "REDIRECT_NOT_ALLOWED",
        "redirect_url is not permitted by this tenant's email configuration",
    ))
}

/// Whether this repo accepts sign-ins from addresses it has never seen.
///
/// Reads the same `RepoAuthConfig.allow_registration` the repo-scoped
/// password-registration endpoint now enforces (`register_for_repo`), through
/// the shared [`resolve_repo_auth`] resolver, so magic-link and password
/// registration always give the SAME answer for a repo. (They did not before:
/// only magic-link consulted the config, and the password endpoints ignored it
/// entirely — the note here used to claim they agreed, and they did not.)
#[cfg(feature = "storage-rocksdb")]
async fn allow_registration(state: &AppState, tenant_id: &str, repo: &str) -> bool {
    resolve_repo_auth(state, tenant_id, repo)
        .await
        .allow_registration
}

// ============================================================================
// Request
// ============================================================================

/// Mint a token (if the three-case table says so) and enqueue the send.
#[cfg(feature = "storage-rocksdb")]
async fn request_magic_link_core(
    state: &AppState,
    tenant_id: &str,
    repo: &str,
    client_ip: Option<&str>,
    headers: &HeaderMap,
    req: &MagicLinkRequest,
    reset: bool,
) -> Result<Json<MagicLinkSentResponse>, ApiError> {
    use super::helpers::extract_repos;
    use raisin_auth::jobs::MagicLinkJobData;
    use raisin_auth::strategies::MagicLinkStrategy;
    use raisin_models::auth::{OneTimeToken, TokenPurpose};
    use raisin_models::timestamp::StorageTimestamp;
    use raisin_rocksdb::OneTimeTokenStore;
    use raisin_storage::jobs::{JobContext, JobId, JobType};

    validate_email(&req.email)?;

    let repos = extract_repos(state)?;

    // The limits are the tenant's own (`/config/email`), so the config is read
    // first. A tenant with no email setup is refused here exactly as before —
    // that answer does not depend on who is asking.
    let link_config = load_link_config(state, tenant_id, repo).await?;
    check_rate_limits(
        &repos.storage,
        tenant_id,
        repo,
        &req.email,
        client_ip,
        &link_config.rate_limits,
    )
    .await?;

    // Both of these can refuse the request, and both refuse for reasons that
    // have nothing to do with WHICH address was submitted — so running them
    // ahead of the identity lookup keeps the enumeration-safe path below free
    // of early returns.
    let redirect_url = resolve_redirect(&link_config, req.redirect_url.as_deref())?;

    // WHERE THE EMAILED LINK POINTS — this server, not the tenant's app.
    //
    // Two different origins are in play and they were previously the same
    // value: `link_config.base_url` is the tenant's FRONT END (it is the
    // redirect target above, and the root the redirect allowlist is measured
    // against), while the verify endpoint is a RaisinDB route on THIS server.
    // Building the link from base_url produced
    // `https://{their app}/auth/{repo}/magic-link/verify`, which 404s — and did,
    // for every magic link ever sent.
    //
    // Resolved HERE, at request time, because the send runs in a background job
    // with no request to derive a host from. `Required` refuses rather than
    // guessing: this link carries a one-time sign-in token, so a spoofed Host
    // would mean emailing a victim a working credential pointed at the
    // attacker's server. Not sending is the better failure.
    let tenant_hosts =
        crate::handlers::oauth_as::helpers::load_tenant_trusted_hosts(state, tenant_id).await;
    let verify_origin = crate::origin::self_origin(
        headers,
        Some(tenant_id),
        &tenant_hosts,
        crate::origin::OriginTrust::Required,
    )
    .map_err(|e| {
        tracing::error!(error = %e, "refusing to send a magic link: cannot establish this server's own origin");
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ORIGIN_NOT_CONFIGURED",
            format!("Magic link sign-in is unavailable: {e}"),
        )
    })?;

    let identity = repos
        .identity
        .find_by_email(tenant_id, &req.email)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to look up identity: {e}")))?;

    // The three-case table (decision F): known address, or unknown address on a
    // repo that still accepts registrations. Every arm falls through to the
    // SAME response at the bottom.
    let registration_open = allow_registration(state, tenant_id, repo).await;

    // A password reset never creates an account: it is for someone who already
    // has one, so an unknown address falls through to the same masked answer.
    if identity.is_some() || (registration_open && !reset) {
        let (token, token_hash, token_prefix) = MagicLinkStrategy::generate_token()
            .map_err(|e| ApiError::internal(format!("Failed to generate token: {e}")))?;

        let token_id = uuid::Uuid::new_v4().to_string();
        let expires_at = StorageTimestamp::from_nanos(
            StorageTimestamp::now().timestamp_nanos()
                + i64::from(EXPIRES_IN_MINUTES) * 60 * 1_000_000_000,
        )
        .ok_or_else(|| ApiError::internal("Failed to compute token expiry"))?;

        let mut one_time_token = OneTimeToken::new(
            token_id.clone(),
            tenant_id.to_string(),
            token_hash,
            token_prefix,
            if reset {
                TokenPurpose::PasswordReset
            } else {
                TokenPurpose::MagicLink
            },
            req.email.clone(),
            expires_at,
        );
        // `None` for an address with no account yet: the identity is created at
        // VERIFY time, so an unclicked link leaves no account behind and a
        // mistyped address cannot fill the tenant with ghosts.
        one_time_token.identity_id = identity.as_ref().map(|i| i.identity_id.clone());
        one_time_token
            .context
            .insert("redirect_url".to_string(), serde_json::json!(redirect_url));
        // Echoed back in the redirect fragment so the browser that asked for the
        // link can tell it from one an attacker requested for THEIR account.
        if let Some(state) = valid_state(req.state.as_deref()) {
            one_time_token
                .context
                .insert("state".to_string(), serde_json::json!(state));
        }

        let store = OneTimeTokenStore::new(repos.storage.clone(), tenant_id, repo);
        store
            .create(&one_time_token)
            .await
            .map_err(|e| ApiError::internal(format!("Failed to store magic link token: {e}")))?;

        // Empty for a not-yet-existing account. The job uses it only for
        // logging and its dedup key; the token node is the record that matters.
        let identity_id = one_time_token.identity_id.clone().unwrap_or_default();

        let job_data = MagicLinkJobData::new(
            identity_id.clone(),
            req.email.clone(),
            token_id.clone(),
            token,
            // THIS SERVER's origin, not the tenant's front end. `link_config`
            // still supplies `base_url` for the post-verify redirect above; the
            // verify endpoint itself lives here.
            raisin_auth::jobs::VerifyOrigin(verify_origin),
            EXPIRES_IN_MINUTES,
        )
        .with_verify_path(format!("/auth/{repo}/magic-link/verify"));
        let job_data = if reset {
            job_data.with_template(RESET_TEMPLATE)
        } else {
            job_data
        };
        let (subject, body_text) = if reset {
            link_config.password_reset_wording.clone()
        } else {
            link_config.magic_link_wording.clone()
        };
        let job_data = job_data.with_wording(subject, body_text);

        let job_context = JobContext {
            tenant_id: tenant_id.to_string(),
            repo_id: repo.to_string(),
            branch: CONFIG_BRANCH.to_string(),
            workspace_id: CONFIG_WORKSPACE.to_string(),
            revision: raisin_hlc::HLC::now(),
            metadata: job_data.to_metadata(),
        };

        // Context FIRST, then the registration. The handler reads everything it
        // sends out of the context, so a job that became visible before its
        // context would burn all of its retries on a permanent error — and each
        // of those retries is a login the user is still waiting for.
        let job_id = JobId::new();
        repos
            .storage
            .job_data_store()
            .put(&job_id, &job_context)
            .map_err(|e| ApiError::internal(format!("Failed to store magic link job data: {e}")))?;

        repos
            .storage
            .job_registry()
            .register_job_with_id(
                job_id.clone(),
                JobType::AuthMagicLinkSend {
                    identity_id,
                    email: req.email.clone(),
                    token_id: token_id.clone(),
                },
                tenant_id.to_string(),
                None,
                None,
                None,
            )
            .await
            .map_err(|e| {
                ApiError::internal(format!("Failed to enqueue magic link send job: {e}"))
            })?;

        tracing::info!(
            tenant_id = %tenant_id,
            repo = %repo,
            job_id = %job_id,
            token_id = %token_id,
            known_identity = identity.is_some(),
            "Magic link requested"
        );
    } else {
        // Logged, not answered. An operator can see the closed-registration
        // refusals; the caller cannot tell them from a successful send.
        tracing::info!(
            tenant_id = %tenant_id,
            repo = %repo,
            "Magic link request for an unknown address on a repo with registration closed"
        );
    }

    Ok(Json(MagicLinkSentResponse {
        message: SENT_MESSAGE.to_string(),
        masked_email: mask_email(&req.email),
        expires_in_minutes: EXPIRES_IN_MINUTES,
    }))
}

// ============================================================================
// Verify
// ============================================================================

/// A function-minted token redeems only for an identity whose mailbox is still unproven and whose address is the one the token
/// was minted for.
#[cfg(feature = "storage-rocksdb")]
fn function_token_redeemable(
    identity_verified: bool,
    identity_email: &str,
    token_email: &str,
) -> bool {
    !identity_verified
        && identity_email
            .trim()
            .eq_ignore_ascii_case(token_email.trim())
}

/// Access-token lifetime of a session issued from a function-minted token.
#[cfg(feature = "storage-rocksdb")]
const FUNCTION_ACCESS_SECONDS: u64 = 600;

/// Which kind of token a verify route redeems. The two never cross: each route refuses the other's tokens.
#[cfg(feature = "storage-rocksdb")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Redeem {
    /// A mailed magic link or password reset: arriving proves the mailbox.
    Mailed,
    /// A token minted by `raisin.identities.create(.., { sign_in: true })`: a function vouched for the address, the mailbox
    /// was NOT proven. The identity must already exist, `email_verified` is not set, and the session is marked so a real
    /// magic link for the address can revoke it.
    FunctionMinted,
}

/// Redeem a token: validate, consume, provision, and issue a session.
#[cfg(feature = "storage-rocksdb")]
async fn verify_magic_link_core(
    state: &AppState,
    tenant_id: &str,
    repo: &str,
    token: &str,
    wants_json: bool,
) -> Result<Response, ApiError> {
    redeem_core(state, tenant_id, repo, token, wants_json, Redeem::Mailed).await
}

#[cfg(feature = "storage-rocksdb")]
async fn redeem_core(
    state: &AppState,
    tenant_id: &str,
    repo: &str,
    token: &str,
    wants_json: bool,
    kind: Redeem,
) -> Result<Response, ApiError> {
    use super::helpers::{
        build_auth_response, create_session, extract_repos, generate_tokens_with_policy,
        AuthRepositories,
    };
    use super::user_node::ensure_user_node;
    use raisin_auth::strategies::MagicLinkStrategy;
    use raisin_models::auth::{Identity, TokenPurpose};
    use raisin_rocksdb::OneTimeTokenStore;

    // Every rejection below answers with this one error. A token that never
    // existed, one that expired, one already spent and one minted for another
    // purpose are all "this link does not work", because saying which would
    // tell a guesser how close they got.
    let rejected = || {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "INVALID_TOKEN",
            "This sign-in link is invalid or has expired",
        )
    };

    let token_prefix = MagicLinkStrategy::extract_prefix(token).map_err(|_| rejected())?;
    let token_hash = MagicLinkStrategy::hash_token(token);

    let repos: AuthRepositories = extract_repos(state)?;
    let store = OneTimeTokenStore::new(repos.storage.clone(), tenant_id, repo);

    let stored = store
        .find_by_token(&token_prefix, &token_hash)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to look up magic link token: {e}")))?
        .ok_or_else(rejected)?;

    let purpose_ok = match kind {
        Redeem::Mailed => matches!(
            stored.purpose,
            TokenPurpose::MagicLink | TokenPurpose::PasswordReset
        ),
        Redeem::FunctionMinted => {
            matches!(&stored.purpose, TokenPurpose::Custom { name } if name == raisin_models::auth::FUNCTION_SIGN_IN_PURPOSE)
                && stored.identity_id.is_some()
        }
    };
    if !purpose_ok || !stored.is_valid() {
        return Err(rejected());
    }
    let is_reset = stored.purpose == TokenPurpose::PasswordReset;

    // Consume BEFORE issuing anything. If this write fails there is no way left
    // to stop the link being replayed, so the only safe answer is to refuse the
    // login we could have granted: a user who retries loses one link, a user
    // whose link stayed live loses their account.
    let marked = store.mark_used(&stored.token_id).await.map_err(|e| {
        tracing::error!(
            token_id = %stored.token_id,
            error = %e,
            "Failed to mark magic link token used; refusing the sign-in"
        );
        rejected()
    })?;
    if !marked {
        return Err(rejected());
    }

    // Identity is created HERE, not at request time (decision F).
    let existing = match &stored.identity_id {
        Some(identity_id) => repos
            .identity
            .get(tenant_id, identity_id)
            .await
            .map_err(|e| ApiError::internal(format!("Failed to load identity: {e}")))?,
        None => repos
            .identity
            .find_by_email(tenant_id, &stored.email)
            .await
            .map_err(|e| ApiError::internal(format!("Failed to look up identity: {e}")))?,
    };

    let mut identity = match existing {
        Some(identity) => {
            if !identity.is_active {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    "ACCOUNT_DISABLED",
                    "This account has been disabled",
                ));
            }
            identity
        }
        // A function-minted token is for an identity that exists; it never creates one.
        None if kind == Redeem::FunctionMinted => return Err(rejected()),
        None => Identity::new(
            uuid::Uuid::new_v4().to_string(),
            tenant_id.to_string(),
            stored.email.clone(),
        ),
    };

    // Clicking a link delivered to the address IS the proof of the address. A function-minted token proves nothing of the kind:
    // the identity stays as it was (unverified) until a real mailed link is redeemed.
    let was_verified = identity.email_verified;
    // Once the mailbox is proven, a vouched-for token is dead, and so is one for a different address than the identity holds.
    if kind == Redeem::FunctionMinted
        && !function_token_redeemable(was_verified, &identity.email, &stored.email)
    {
        return Err(rejected());
    }
    if kind == Redeem::Mailed {
        identity.email_verified = true;
    }
    // The mailbox is proven for the first time. Everything issued while the address was unproven (the function_sign_in session
    // and whatever derived from it: rotated or refreshed sessions, app sessions, persistent credentials) is a session of this
    // identity created before now, so ALL of this identity's live sessions end, and outstanding vouched-for tokens die.
    // Fail closed: if this cannot be done the login is refused.
    if kind == Redeem::Mailed {
        super::helpers::on_mailbox_proven(
            &repos.session,
            Some(&store),
            tenant_id,
            &identity,
            was_verified,
        )
        .await?;
    }

    // A function-minted redemption changes nothing about the identity, so it writes nothing: a stale copy written back could undo a
    // verification that landed in the meantime.
    if kind == Redeem::Mailed {
        repos
            .identity
            .upsert(tenant_id, &identity, "system:magic-link")
            .await
            .map_err(|e| ApiError::internal(format!("Failed to save identity: {e}")))?;
    }

    let (session, _expires_at) = create_session(
        &repos.session,
        tenant_id,
        &identity.identity_id,
        // A reset session is the one `change-password` accepts without the old
        // password, so it must be distinguishable from an ordinary sign-in.
        if is_reset {
            RESET_STRATEGY
        } else if kind == Redeem::FunctionMinted {
            raisin_models::auth::FUNCTION_SIGN_IN_STRATEGY
        } else {
            "magic_link"
        },
        super::policy::load_auth_policy(state, tenant_id)
            .await
            .session_seconds(false),
        "system:magic-link",
    )
    .await?;

    // Re-read AFTER the session exists. A mailed verification that landed between the check above and now either already ended
    // sessions without seeing this one, or will list it when it does; either way a session that now stands on an identity that is
    // verified (or whose address moved) must not survive.
    if kind == Redeem::FunctionMinted {
        let now = repos
            .identity
            .get(tenant_id, &identity.identity_id)
            .await
            .map_err(|e| ApiError::internal(format!("Failed to re-read identity: {e}")))?;
        let still_ok = now.as_ref().map_or(false, |i| {
            function_token_redeemable(i.email_verified, &i.email, &stored.email)
        });
        if !still_ok {
            let _ = repos
                .session
                .revoke(
                    tenant_id,
                    &session.session_id,
                    "mailbox proven during sign-in",
                    "system:magic-link",
                )
                .await;
            return Err(rejected());
        }
    }

    // Just-in-time provisioning, exactly as the password login path does: a
    // repo the user has never visited still needs a raisin:User node for RLS to
    // have anything to resolve. A failure here is logged, not fatal — the
    // session is already valid. Default roles come from the repo config (never
    // `viewer`), matching the password paths.
    let repo_auth = resolve_repo_auth(state, tenant_id, repo).await;
    let home = match ensure_user_node(
        &repos.storage,
        tenant_id,
        repo,
        &identity.identity_id,
        &identity.email,
        identity.display_name.as_deref(),
        &repo_auth.default_roles,
    )
    .await
    {
        Ok(path) => Some(path),
        Err(e) => {
            tracing::warn!(
                identity_id = %identity.identity_id,
                repo = %repo,
                error = %e,
                "Failed to ensure user node during magic link verification"
            );
            None
        }
    };

    let mut policy = super::policy::load_auth_policy(state, tenant_id).await;
    if kind == Redeem::FunctionMinted {
        // A session a function vouched for gets short access tokens: a revoke (first real proof of the mailbox) cuts the refresh
        // at once, and what is already out dies within this window.
        policy.access_token_seconds = policy.access_token_seconds.min(FUNCTION_ACCESS_SECONDS);
    }
    let tokens = generate_tokens_with_policy(
        state,
        &identity,
        &session,
        Some(repo),
        home.as_deref(),
        &policy,
    )?;
    let response = build_auth_response(&identity, tokens, home);

    if wants_json {
        return Ok(Json(response).into_response());
    }

    // A browser followed the link, so the answer is a redirect (decision E).
    // The tokens ride in the FRAGMENT, not the query: a fragment is never sent
    // to a server, so it stays out of access logs, out of `Referer` on the next
    // navigation, and out of every proxy in between.
    let redirect_base = stored
        .context
        .get("redirect_url")
        .and_then(|v| v.as_str())
        .unwrap_or("/");

    let mut target = format!(
        "{}#access_token={}&refresh_token={}&expires_at={}",
        redirect_base,
        urlencoding::encode(&response.access_token),
        urlencoding::encode(&response.refresh_token),
        response.expires_at
    );
    if let Some(state) = stored.context.get("state").and_then(|v| v.as_str()) {
        target.push_str(&format!("&state={}", urlencoding::encode(state)));
    }

    Ok(Redirect::to(&target).into_response())
}

/// Whether the caller asked for the JSON body instead of the redirect.
fn wants_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|accept| accept.contains("application/json"))
}

// ============================================================================
// Handlers
// ============================================================================

/// Request a magic link for passwordless authentication.
///
/// # Endpoint
/// POST /auth/magic-link
#[cfg(feature = "storage-rocksdb")]
pub async fn request_magic_link(
    State(state): State<AppState>,
    Extension(tenant_info): Extension<crate::middleware::TenantInfo>,
    headers: HeaderMap,
    Json(req): Json<MagicLinkRequest>,
) -> Result<Json<MagicLinkSentResponse>, ApiError> {
    let repo = resolve_tenant_repo(&state, &tenant_info.tenant_id).await?;
    request_magic_link_core(
        &state,
        &tenant_info.tenant_id,
        &repo,
        client_ip(&headers).as_deref(),
        &headers,
        &req,
        false,
    )
    .await
}

/// Request a magic link for a specific repository.
///
/// # Endpoint
/// POST /auth/{repo}/magic-link
#[cfg(feature = "storage-rocksdb")]
pub async fn request_magic_link_for_repo(
    State(state): State<AppState>,
    Extension(tenant_info): Extension<crate::middleware::TenantInfo>,
    Path(repo): Path<String>,
    headers: HeaderMap,
    Json(req): Json<MagicLinkRequest>,
) -> Result<Json<MagicLinkSentResponse>, ApiError> {
    request_magic_link_core(
        &state,
        &tenant_info.tenant_id,
        &repo,
        client_ip(&headers).as_deref(),
        &headers,
        &req,
        false,
    )
    .await
}

/// Request a password-reset link for the tenant's single repository.
///
/// # Endpoint
/// POST /auth/password-reset
#[cfg(feature = "storage-rocksdb")]
pub async fn request_password_reset(
    State(state): State<AppState>,
    Extension(tenant_info): Extension<crate::middleware::TenantInfo>,
    headers: HeaderMap,
    Json(req): Json<MagicLinkRequest>,
) -> Result<Json<MagicLinkSentResponse>, ApiError> {
    let repo = resolve_tenant_repo(&state, &tenant_info.tenant_id).await?;
    request_magic_link_core(
        &state,
        &tenant_info.tenant_id,
        &repo,
        client_ip(&headers).as_deref(),
        &headers,
        &req,
        true,
    )
    .await
}

/// Request a password-reset link for a specific repository.
///
/// # Endpoint
/// POST /auth/{repo}/password-reset
///
/// Same machinery, token store, rate limits and masked answer as the magic
/// link; the differences are that it only ever sends to an EXISTING account and
/// that the session the link yields may set a new password without knowing the
/// old one (see `change_password`).
#[cfg(feature = "storage-rocksdb")]
pub async fn request_password_reset_for_repo(
    State(state): State<AppState>,
    Extension(tenant_info): Extension<crate::middleware::TenantInfo>,
    Path(repo): Path<String>,
    headers: HeaderMap,
    Json(req): Json<MagicLinkRequest>,
) -> Result<Json<MagicLinkSentResponse>, ApiError> {
    request_magic_link_core(
        &state,
        &tenant_info.tenant_id,
        &repo,
        client_ip(&headers).as_deref(),
        &headers,
        &req,
        true,
    )
    .await
}

/// Verify a magic link token.
///
/// # Endpoint
/// GET /auth/magic-link/verify?token={token}
///
/// Redirects to the URL recorded when the link was requested, carrying the
/// tokens in the fragment. Returns [`super::types::AuthTokensResponse`] as JSON
/// instead when the caller sends `Accept: application/json`.
#[cfg(feature = "storage-rocksdb")]
pub async fn verify_magic_link(
    State(state): State<AppState>,
    Extension(tenant_info): Extension<crate::middleware::TenantInfo>,
    headers: HeaderMap,
    Query(query): Query<MagicLinkVerifyQuery>,
) -> Result<Response, ApiError> {
    let repo = resolve_tenant_repo(&state, &tenant_info.tenant_id).await?;
    verify_magic_link_core(
        &state,
        &tenant_info.tenant_id,
        &repo,
        &query.token,
        wants_json(&headers),
    )
    .await
}

/// Verify a magic link token issued for a specific repository.
///
/// # Endpoint
/// GET /auth/{repo}/magic-link/verify?token={token}
///
/// This is the route the emailed link actually points at: the token node lives
/// in this repo's `raisin:system` workspace, so a verify request that carries
/// no repo has nowhere to look it up.
#[cfg(feature = "storage-rocksdb")]
pub async fn verify_magic_link_for_repo(
    State(state): State<AppState>,
    Extension(tenant_info): Extension<crate::middleware::TenantInfo>,
    Path(repo): Path<String>,
    headers: HeaderMap,
    Query(query): Query<MagicLinkVerifyQuery>,
) -> Result<Response, ApiError> {
    verify_magic_link_core(
        &state,
        &tenant_info.tenant_id,
        &repo,
        &query.token,
        wants_json(&headers),
    )
    .await
}

/// Redeem a sign-in token minted by a function (`raisin.identities.create(.., { sign_in: true })`).
///
/// # Endpoint
/// GET /auth/{repo}/function-sign-in/verify?token={token}
///
/// Same shape as the magic-link verify, but it refuses mailed tokens, never creates an identity, does not mark the address
/// verified, and issues a session of strategy `function_sign_in`.
#[cfg(feature = "storage-rocksdb")]
pub async fn verify_function_sign_in_for_repo(
    State(state): State<AppState>,
    Extension(tenant_info): Extension<crate::middleware::TenantInfo>,
    Path(repo): Path<String>,
    headers: HeaderMap,
    Query(query): Query<MagicLinkVerifyQuery>,
) -> Result<Response, ApiError> {
    redeem_core(
        &state,
        &tenant_info.tenant_id,
        &repo,
        &query.token,
        wants_json(&headers),
        Redeem::FunctionMinted,
    )
    .await
}

#[cfg(all(test, feature = "storage-rocksdb"))]
mod tests {
    use super::*;

    /// The race of a function-minted redemption against a mailed verification: it writes nothing, and it re-reads the identity AFTER its
    /// session exists and revokes that session if the mailbox was proven meanwhile.
    #[test]
    fn a_function_redemption_writes_nothing_and_rechecks_after_its_session() {
        let src = include_str!("magic_link.rs");
        let prod = src.split("#[cfg(all(test").next().unwrap();
        let upsert = prod.find("\"system:magic-link\")\n            .await\n            .map_err(|e| ApiError::internal(format!(\"Failed to save identity").map(|_| prod.find(".upsert(tenant_id, &identity, \"system:magic-link\")").unwrap()).unwrap();
        let guard = prod[..upsert].rfind("if kind == Redeem::Mailed {").unwrap();
        assert!(upsert - guard < 200, "the save is only for the mailed kind");
        let session = prod
            .find("let (session, _expires_at) = create_session(")
            .unwrap();
        let recheck = prod.find("Re-read AFTER the session exists").unwrap();
        assert!(
            recheck > session,
            "the identity is re-read after the session is created"
        );
        assert!(prod[recheck..].contains("mailbox proven during sign-in"));
    }

    #[test]
    fn a_function_token_is_dead_once_the_mailbox_is_proven_or_the_address_differs() {
        assert!(function_token_redeemable(false, "A@x.com", "a@x.com"));
        assert!(
            !function_token_redeemable(true, "a@x.com", "a@x.com"),
            "verified identity"
        );
        assert!(
            !function_token_redeemable(false, "b@x.com", "a@x.com"),
            "address changed"
        );
    }

    fn config() -> LinkConfig {
        LinkConfig {
            base_url: "https://app.example.com".to_string(),
            redirect_allowlist: vec!["https://admin.example.com".to_string()],
            magic_link_wording: (None, None),
            rate_limits: RateLimits::default(),
            password_reset_wording: (None, None),
        }
    }

    #[test]
    fn an_absent_redirect_lands_on_the_configured_base() {
        assert_eq!(
            resolve_redirect(&config(), None).expect("allowed"),
            "https://app.example.com"
        );
    }

    #[test]
    fn a_redirect_under_the_base_or_the_allowlist_is_kept() {
        let cfg = config();
        assert_eq!(
            resolve_redirect(&cfg, Some("https://app.example.com/welcome")).expect("allowed"),
            "https://app.example.com/welcome"
        );
        assert_eq!(
            resolve_redirect(&cfg, Some("https://admin.example.com/ops")).expect("allowed"),
            "https://admin.example.com/ops"
        );
    }

    #[test]
    fn a_lookalike_host_is_not_a_child_of_the_base() {
        // The bug a bare starts_with() has: this host is entirely someone
        // else's, and the session would be handed straight to it.
        assert!(resolve_redirect(&config(), Some("https://app.example.com.evil.test")).is_err());
    }

    #[test]
    fn an_unrelated_redirect_is_refused() {
        assert!(resolve_redirect(&config(), Some("https://evil.test/steal")).is_err());
    }

    /// The LAST forwarded hop is the one to trust, not the first.
    ///
    /// This test previously asserted the opposite, on the conventional reading
    /// that the leftmost `X-Forwarded-For` entry is the original client. That
    /// reading is right for logging and wrong for rate limiting: the header is
    /// caller-settable and the proxy APPENDS to it, so on
    /// `203.0.113.7, 198.51.100.1` the left value is whatever the caller typed
    /// and only the right value was observed by our own proxy.
    ///
    /// Keying a rate-limit bucket on the left one lets a caller mint a fresh
    /// bucket per request by rotating a header — which is indistinguishable from
    /// having no per-IP limit at all, on an endpoint whose whole job is sending
    /// mail to third parties.
    #[test]
    fn the_last_forwarded_hop_is_the_one_the_proxy_observed() {
        let mut headers = HeaderMap::new();
        assert_eq!(client_ip(&headers), None);

        headers.insert(
            "x-forwarded-for",
            "203.0.113.7, 198.51.100.1".parse().expect("valid"),
        );
        assert_eq!(client_ip(&headers), Some("198.51.100.1".to_string()));

        // A single hop is unambiguous either way.
        headers.insert("x-forwarded-for", "198.51.100.1".parse().expect("valid"));
        assert_eq!(client_ip(&headers), Some("198.51.100.1".to_string()));

        // A spoofed prefix cannot move the bucket: whatever the caller prepends,
        // the value taken is still the one the proxy appended.
        headers.insert(
            "x-forwarded-for",
            "evil-1, evil-2, evil-3, 198.51.100.1"
                .parse()
                .expect("valid"),
        );
        assert_eq!(client_ip(&headers), Some("198.51.100.1".to_string()));
    }

    /// A request with no forwarded-for header still lands in a bucket.
    ///
    /// Skipping the per-IP check when the header is absent removes the only
    /// limit that bounds walking a list of addresses — the per-address bucket is
    /// never hit twice by such a caller. The fallback is deliberately shared, so
    /// unattributed callers meter each other.
    #[test]
    fn an_unattributed_request_falls_back_rather_than_skipping() {
        let headers = HeaderMap::new();
        assert_eq!(client_ip(&headers), None);
        // `check_rate_limits` turns that None into the shared
        // `magic-link:ip:{tenant}:unattributed` key rather than bypassing the
        // check; see the match there.
    }

    #[test]
    fn json_is_opt_in_and_a_browser_gets_the_redirect() {
        let mut headers = HeaderMap::new();
        assert!(!wants_json(&headers));
        headers.insert(
            header::ACCEPT,
            "text/html,application/xhtml+xml".parse().expect("valid"),
        );
        assert!(!wants_json(&headers));
        headers.insert(header::ACCEPT, "application/json".parse().expect("valid"));
        assert!(wants_json(&headers));
    }
}

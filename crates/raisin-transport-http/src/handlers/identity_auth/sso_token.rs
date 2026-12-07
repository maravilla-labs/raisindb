// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! Verification of externally issued sign-in tokens
//! (`POST /auth/{repo}/token-exchange`).
//!
//! An operator registers an issuer in the repo's `trusted_token_issuers`
//! (`{ issuer, jwks_uri, audience, allowed_roles }`). A token is a compact JWS:
//! header `{ "alg": "EdDSA", "kid", "typ": "maravilla-sso+jwt" }`, payload a JSON
//! object with `iss`, `aud`, `sub`, `email`, `email_verified`, `repo`, `roles`,
//! `iat`, `exp` and `jti`.
//!
//! [`verify`] accepts a token only when ALL of these hold, in this order (the
//! cheap and local checks first, so an unknown or malformed token never causes
//! a network fetch):
//!
//! 1. compact form of three segments, header `alg` = `EdDSA`, `typ` =
//!    `maravilla-sso+jwt`, a string `kid`, no `crit`;
//! 2. a trusted-issuer entry with `issuer == iss` and `audience == aud`;
//! 3. the Ed25519 signature verifies STRICTLY (`verify_strict`: no malleable
//!    signatures, no small-order keys) against the key `kid` of the entry's
//!    JWKS ([`JwksCache`]: cached at most 10 minutes, one refetch on an unknown
//!    `kid`);
//! 4. `repo` equals the repo of the request path;
//! 5. `exp - iat <= 120` and `iat - 30 <= now <= exp`;
//! 6. `email_verified` is the boolean `true` and `email` is a usable address.
//!
//! Single use (`jti`) is the caller's: it needs storage (see the handler).
//!
//! Every refusal is a [`Reject`]; the handler maps all of them to the same 401
//! `INVALID_TOKEN` so the response never says which check failed.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ed25519_dalek::{Signature, VerifyingKey};
use raisin_models::auth::{is_blocked_ip, jwks_uri_problem, TrustedTokenIssuer};
use serde_json::Value;

/// `typ` header of a sign-in token.
pub const TOKEN_TYPE: &str = "maravilla-sso+jwt";
/// Longest lifetime a token may claim.
pub const MAX_LIFETIME_SECS: i64 = 120;
/// Clock skew tolerated for a token issued "in the future".
pub const IAT_SKEW_SECS: i64 = 30;
/// How long the issuer's key set is trusted without a refetch.
pub const JWKS_TTL: Duration = Duration::from_secs(600);
/// An unknown `kid` refetches the key set, but not more often than this, so a
/// stream of forged `kid`s cannot turn this endpoint into a fetch amplifier.
pub const JWKS_MIN_REFETCH: Duration = Duration::from_secs(10);
/// Longest compact token considered at all.
const MAX_TOKEN_BYTES: usize = 8 * 1024;
/// Largest key set document read.
const MAX_JWKS_BYTES: usize = 64 * 1024;
const JWKS_FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_JTI_LEN: usize = 128;
const MAX_EMAIL_LEN: usize = 254;

/// Why a token was refused. Internal: never sent to the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reject {
    Malformed,
    WrongAlgorithm,
    WrongType,
    MissingKid,
    UntrustedIssuer,
    KeySetUnavailable,
    UnknownKey,
    BadSignature,
    WrongRepo,
    BadTimes,
    Expired,
    NotYetValid,
    EmailNotVerified,
    BadClaims,
}

/// A token that passed [`verify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedToken {
    pub issuer: String,
    pub subject: String,
    /// Lowercased.
    pub email: String,
    pub name: Option<String>,
    /// `roles ∩ allowed_roles`, in the token's order, without duplicates.
    pub roles: Vec<String>,
    pub jti: String,
    pub expires_at: i64,
}

#[derive(Clone)]
struct CachedKeys {
    keys: Vec<VerifyingKeyEntry>,
    fetched: Instant,
}

#[derive(Clone)]
struct VerifyingKeyEntry {
    kid: String,
    key: VerifyingKey,
}

/// Per-process cache of issuers' key sets, keyed by `jwks_uri`.
pub struct JwksCache {
    ttl: Duration,
    min_refetch: Duration,
    /// `Some(true)` allows plain http and local hosts (tests); `None` follows
    /// the engine's dev mode.
    relaxed: Option<bool>,
    sets: Mutex<HashMap<String, CachedKeys>>,
}

impl Default for JwksCache {
    fn default() -> Self {
        Self::new(JWKS_TTL, JWKS_MIN_REFETCH)
    }
}

impl JwksCache {
    pub fn new(ttl: Duration, min_refetch: Duration) -> Self {
        Self {
            ttl,
            min_refetch,
            relaxed: None,
            sets: Mutex::new(HashMap::new()),
        }
    }

    /// Fix the network policy instead of following the engine's dev mode.
    pub fn relaxed(mut self, relaxed: bool) -> Self {
        self.relaxed = Some(relaxed);
        self
    }

    /// The process-wide cache the HTTP handler uses.
    pub fn shared() -> &'static JwksCache {
        static SHARED: std::sync::OnceLock<JwksCache> = std::sync::OnceLock::new();
        SHARED.get_or_init(JwksCache::default)
    }

    fn lookup(&self, uri: &str, kid: &str) -> (Option<VerifyingKey>, Option<Instant>) {
        let sets = self.sets.lock().unwrap_or_else(|e| e.into_inner());
        match sets.get(uri) {
            Some(c) => (
                c.keys.iter().find(|k| k.kid == kid).map(|k| k.key),
                Some(c.fetched),
            ),
            None => (None, None),
        }
    }

    /// The verifying key `kid` of the set at `uri`.
    ///
    /// Served from the cache while the set is younger than the TTL. A `kid` the
    /// cached set does not have refetches once (rotation), at most every
    /// `min_refetch`; an expired set is refetched.
    async fn key(&self, uri: &str, kid: &str) -> Result<VerifyingKey, Reject> {
        let (found, fetched) = self.lookup(uri, kid);
        let now = Instant::now();
        match (found, fetched) {
            (Some(key), Some(at)) if now.duration_since(at) < self.ttl => return Ok(key),
            (None, Some(at))
                if now.duration_since(at) < self.ttl
                    && now.duration_since(at) < self.min_refetch =>
            {
                return Err(Reject::UnknownKey);
            }
            _ => {}
        }

        let keys = self.fetch(uri).await?;
        let key = keys.iter().find(|k| k.kid == kid).map(|k| k.key);
        self.sets.lock().unwrap_or_else(|e| e.into_inner()).insert(
            uri.to_string(),
            CachedKeys {
                keys,
                fetched: Instant::now(),
            },
        );
        key.ok_or(Reject::UnknownKey)
    }

    async fn fetch(&self, uri: &str) -> Result<Vec<VerifyingKeyEntry>, Reject> {
        let relaxed = self.relaxed.unwrap_or_else(raisin_crypto::dev_mode);
        let refuse = |why: &str| {
            tracing::warn!(uri, why, "token exchange: key set not fetched");
            Reject::KeySetUnavailable
        };
        // https only, no credentials, no local host names (dev mode relaxes
        // this for a local test issuer).
        if let Some(problem) = jwks_uri_problem(uri, relaxed) {
            return Err(refuse(&problem));
        }
        let parsed = url::Url::parse(uri).map_err(|_| refuse("not a URL"))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| refuse("no host"))?
            .to_string();
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| refuse("no port"))?;

        // Resolve here and judge EVERY address: a name that resolves anywhere
        // private is refused whole, and the connection is pinned to the
        // addresses just judged so a second lookup cannot answer differently.
        let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|_| refuse("host did not resolve"))?
            .collect();
        if addrs.is_empty() || (!relaxed && addrs.iter().any(|a| is_blocked_ip(a.ip()))) {
            return Err(refuse("host resolves to a private or reserved address"));
        }
        let client = reqwest::Client::builder()
            .timeout(JWKS_FETCH_TIMEOUT)
            // The key set is at the registered address or nowhere: a redirect
            // would let that host send the engine somewhere else.
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(&host, &addrs)
            .build()
            .map_err(|_| refuse("no client"))?;

        let resp = client
            .get(parsed)
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|e| {
                tracing::warn!(uri, error = %e, "token exchange: key set fetch failed");
                Reject::KeySetUnavailable
            })?;
        if !resp.status().is_success() {
            tracing::warn!(uri, status = %resp.status(), "token exchange: key set fetch refused");
            return Err(Reject::KeySetUnavailable);
        }
        if resp
            .content_length()
            .is_some_and(|n| n as usize > MAX_JWKS_BYTES)
        {
            return Err(Reject::KeySetUnavailable);
        }
        let body = resp.bytes().await.map_err(|_| Reject::KeySetUnavailable)?;
        if body.len() > MAX_JWKS_BYTES {
            return Err(Reject::KeySetUnavailable);
        }
        parse_jwks(&body).ok_or(Reject::KeySetUnavailable)
    }
}

/// `{ "keys": [ { "kty": "OKP", "crv": "Ed25519", "kid", "x", "use"? } ] }`.
/// Keys of any other shape are skipped, not fatal: a set may carry keys for
/// other purposes.
fn parse_jwks(body: &[u8]) -> Option<Vec<VerifyingKeyEntry>> {
    let doc: Value = serde_json::from_slice(body).ok()?;
    let mut out = Vec::new();
    for jwk in doc.get("keys")?.as_array()? {
        if jwk.get("kty").and_then(Value::as_str) != Some("OKP")
            || jwk.get("crv").and_then(Value::as_str) != Some("Ed25519")
        {
            continue;
        }
        if jwk.get("use").is_some_and(|u| u.as_str() != Some("sig")) {
            continue;
        }
        let (Some(kid), Some(x)) = (
            jwk.get("kid").and_then(Value::as_str),
            jwk.get("x").and_then(Value::as_str),
        ) else {
            continue;
        };
        let Ok(bytes) = URL_SAFE_NO_PAD.decode(x) else {
            continue;
        };
        let Ok(bytes) = <[u8; 32]>::try_from(bytes.as_slice()) else {
            continue;
        };
        if let Ok(key) = VerifyingKey::from_bytes(&bytes) {
            out.push(VerifyingKeyEntry {
                kid: kid.to_string(),
                key,
            });
        }
    }
    Some(out)
}

fn decode_json(segment: &str) -> Result<Value, Reject> {
    let bytes = URL_SAFE_NO_PAD
        .decode(segment)
        .map_err(|_| Reject::Malformed)?;
    serde_json::from_slice(&bytes).map_err(|_| Reject::Malformed)
}

/// An integer claim. A float (`1700000000.0`) is refused: the contract's
/// canonical JSON has none.
fn int_claim(claims: &Value, name: &str) -> Result<i64, Reject> {
    claims
        .get(name)
        .and_then(Value::as_i64)
        .ok_or(Reject::BadClaims)
}

fn str_claim<'a>(claims: &'a Value, name: &str) -> Result<&'a str, Reject> {
    claims
        .get(name)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or(Reject::BadClaims)
}

/// A plain address: one `@`, something on each side, no whitespace or control
/// characters, bounded length. The issuer vouches for it; this only keeps junk
/// out of identity storage.
fn usable_email(email: &str) -> bool {
    if email.is_empty() || email.len() > MAX_EMAIL_LEN {
        return false;
    }
    if email.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let mut parts = email.split('@');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(l), Some(d), None) if !l.is_empty() && d.contains('.') && !d.starts_with('.') && !d.ends_with('.')
    )
}

/// Verify `token` for `repo` against `issuers` at time `now` (unix seconds).
pub async fn verify(
    token: &str,
    repo: &str,
    issuers: &[TrustedTokenIssuer],
    cache: &JwksCache,
    now: i64,
) -> Result<VerifiedToken, Reject> {
    if token.len() > MAX_TOKEN_BYTES {
        return Err(Reject::Malformed);
    }
    let mut parts = token.split('.');
    let (Some(h), Some(p), Some(s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Reject::Malformed);
    };

    // 1. header
    let header = decode_json(h)?;
    if header.get("alg").and_then(Value::as_str) != Some("EdDSA") {
        return Err(Reject::WrongAlgorithm);
    }
    if header.get("typ").and_then(Value::as_str) != Some(TOKEN_TYPE) {
        return Err(Reject::WrongType);
    }
    if header.get("crit").is_some() {
        return Err(Reject::Malformed);
    }
    let kid = header
        .get("kid")
        .and_then(Value::as_str)
        .filter(|k| !k.is_empty())
        .ok_or(Reject::MissingKid)?;

    // 2. issuer and audience (claims read before the signature only to pick
    //    the entry; nothing from them is used until the signature holds).
    let claims = decode_json(p)?;
    if !claims.is_object() {
        return Err(Reject::Malformed);
    }
    let iss = str_claim(&claims, "iss").map_err(|_| Reject::UntrustedIssuer)?;
    let aud = str_claim(&claims, "aud").map_err(|_| Reject::UntrustedIssuer)?;
    let entry = issuers
        .iter()
        .find(|e| e.issuer == iss && e.audience == aud)
        .ok_or(Reject::UntrustedIssuer)?;

    // 3. signature
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(s)
        .map_err(|_| Reject::BadSignature)?;
    let signature = Signature::from_slice(&sig_bytes).map_err(|_| Reject::BadSignature)?;
    let key = cache.key(&entry.jwks_uri, kid).await?;
    let signed = &token[..h.len() + 1 + p.len()];
    key.verify_strict(signed.as_bytes(), &signature)
        .map_err(|_| Reject::BadSignature)?;

    // 4. repo
    if str_claim(&claims, "repo").map_err(|_| Reject::WrongRepo)? != repo {
        return Err(Reject::WrongRepo);
    }

    // 5. times
    let iat = int_claim(&claims, "iat")?;
    let exp = int_claim(&claims, "exp")?;
    if exp <= iat || exp - iat > MAX_LIFETIME_SECS {
        return Err(Reject::BadTimes);
    }
    if now > exp {
        return Err(Reject::Expired);
    }
    if iat - IAT_SKEW_SECS > now {
        return Err(Reject::NotYetValid);
    }

    // 6. identity
    if claims.get("email_verified").and_then(Value::as_bool) != Some(true) {
        return Err(Reject::EmailNotVerified);
    }
    let email = str_claim(&claims, "email")?;
    if !usable_email(email) {
        return Err(Reject::BadClaims);
    }
    let jti = str_claim(&claims, "jti")?;
    if jti.len() > MAX_JTI_LEN {
        return Err(Reject::BadClaims);
    }
    let subject = str_claim(&claims, "sub")?;

    let mut roles: Vec<String> = Vec::new();
    match claims.get("roles") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let role = item.as_str().ok_or(Reject::BadClaims)?;
                if entry.allowed_roles.iter().any(|a| a == role) && !roles.iter().any(|r| r == role)
                {
                    roles.push(role.to_string());
                }
            }
        }
        Some(_) => return Err(Reject::BadClaims),
    }

    Ok(VerifiedToken {
        issuer: entry.issuer.clone(),
        subject: subject.to_string(),
        email: email.to_lowercase(),
        name: claims
            .get("name")
            .and_then(Value::as_str)
            .map(|n| n.trim().chars().take(200).collect::<String>())
            .filter(|n| !n.is_empty()),
        roles,
        jti: jti.to_string(),
        expires_at: exp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;

    const NOW: i64 = 1_800_000_000;
    const ISS: &str = "https://app.example.test";
    const AUD: &str = "studio:acme";

    pub(crate) fn signing_key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    pub(crate) fn jwks(keys: &[(&str, &SigningKey)]) -> String {
        let keys: Vec<Value> = keys
            .iter()
            .map(|(kid, k)| {
                json!({
                    "kty": "OKP", "crv": "Ed25519", "kid": kid, "use": "sig",
                    "x": URL_SAFE_NO_PAD.encode(k.verifying_key().as_bytes()),
                })
            })
            .collect();
        json!({ "keys": keys }).to_string()
    }

    pub(crate) fn claims() -> Value {
        json!({
            "iss": ISS, "aud": AUD, "sub": "pw_abc", "email": "Ada@Example.com",
            "email_verified": true, "name": "Ada", "repo": "studio",
            "roles": ["studio_admin", "root"], "iat": NOW, "exp": NOW + 60,
            "jti": "jti-0123456789abcdefghij",
        })
    }

    pub(crate) fn sign(key: &SigningKey, header: &Value, claims: &Value) -> String {
        let signing_input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(header).unwrap()),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap())
        );
        let sig = key.sign(signing_input.as_bytes());
        format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig.to_bytes()))
    }

    pub(crate) fn header() -> Value {
        json!({ "alg": "EdDSA", "kid": "k1", "typ": TOKEN_TYPE })
    }

    /// Serves `body` at `/jwks` on 127.0.0.1 and counts the requests.
    pub(crate) async fn serve_jwks(
        body: std::sync::Arc<Mutex<String>>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use axum::routing::get;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let app = axum::Router::new().route(
            "/jwks",
            get(move || {
                let body = body.clone();
                let h = h.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    let b = body.lock().unwrap().clone();
                    ([("content-type", "application/json")], b)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/jwks"), hits)
    }

    pub(crate) fn issuer(uri: &str) -> TrustedTokenIssuer {
        TrustedTokenIssuer {
            issuer: ISS.into(),
            jwks_uri: uri.into(),
            audience: AUD.into(),
            allowed_roles: vec!["studio_admin".into(), "studio_editor".into()],
        }
    }

    struct Fixture {
        key: SigningKey,
        issuers: Vec<TrustedTokenIssuer>,
        cache: JwksCache,
    }

    async fn fixture() -> Fixture {
        let key = signing_key(7);
        let body = std::sync::Arc::new(Mutex::new(jwks(&[("k1", &key)])));
        let (uri, _) = serve_jwks(body).await;
        Fixture {
            key,
            issuers: vec![issuer(&uri)],
            cache: JwksCache::default().relaxed(true),
        }
    }

    async fn check(f: &Fixture, token: &str) -> Result<VerifiedToken, Reject> {
        verify(token, "studio", &f.issuers, &f.cache, NOW).await
    }

    #[tokio::test]
    async fn accepts_a_good_token_and_intersects_roles() {
        let f = fixture().await;
        let t = sign(&f.key, &header(), &claims());
        let v = check(&f, &t).await.unwrap();
        assert_eq!(v.email, "ada@example.com");
        assert_eq!(
            v.roles,
            vec!["studio_admin".to_string()],
            "`root` is not allowed"
        );
        assert_eq!(v.name.as_deref(), Some("Ada"));
        assert_eq!(v.expires_at, NOW + 60);
    }

    #[tokio::test]
    async fn refuses_every_header_defect() {
        let f = fixture().await;
        let c = claims();
        for (h, want) in [
            (
                json!({ "alg": "HS256", "kid": "k1", "typ": TOKEN_TYPE }),
                Reject::WrongAlgorithm,
            ),
            (
                json!({ "alg": "none", "kid": "k1", "typ": TOKEN_TYPE }),
                Reject::WrongAlgorithm,
            ),
            (
                json!({ "alg": "EdDSA", "kid": "k1", "typ": "JWT" }),
                Reject::WrongType,
            ),
            (json!({ "alg": "EdDSA", "kid": "k1" }), Reject::WrongType),
            (
                json!({ "alg": "EdDSA", "typ": TOKEN_TYPE }),
                Reject::MissingKid,
            ),
            (
                json!({ "alg": "EdDSA", "kid": "k1", "typ": TOKEN_TYPE, "crit": ["x"] }),
                Reject::Malformed,
            ),
        ] {
            assert_eq!(check(&f, &sign(&f.key, &h, &c)).await, Err(want));
        }
    }

    #[tokio::test]
    async fn refuses_malformed_tokens() {
        let f = fixture().await;
        for t in [
            "",
            "a.b",
            "a.b.c.d",
            "!!.!!.!!",
            "x".repeat(MAX_TOKEN_BYTES + 1).as_str(),
        ] {
            assert_eq!(check(&f, t).await, Err(Reject::Malformed), "{t:.20}");
        }
        let t = sign(&f.key, &header(), &claims());
        let h = t.split('.').next().unwrap();
        let junk = URL_SAFE_NO_PAD.encode("not json");
        assert_eq!(
            check(&f, &format!("{h}.{junk}.AAAA")).await,
            Err(Reject::Malformed)
        );
        let arr = URL_SAFE_NO_PAD.encode("[1]");
        assert_eq!(
            check(&f, &format!("{h}.{arr}.AAAA")).await,
            Err(Reject::Malformed)
        );
    }

    #[tokio::test]
    async fn refuses_an_issuer_or_audience_without_an_entry() {
        let f = fixture().await;
        for (k, v) in [("iss", "https://evil.test"), ("aud", "studio:other")] {
            let mut c = claims();
            c[k] = json!(v);
            assert_eq!(
                check(&f, &sign(&f.key, &header(), &c)).await,
                Err(Reject::UntrustedIssuer)
            );
        }
        let mut c = claims();
        c.as_object_mut().unwrap().remove("iss");
        assert_eq!(
            check(&f, &sign(&f.key, &header(), &c)).await,
            Err(Reject::UntrustedIssuer)
        );
        // No entries at all: the exchange is closed.
        let none = verify(
            &sign(&f.key, &header(), &claims()),
            "studio",
            &[],
            &f.cache,
            NOW,
        )
        .await;
        assert_eq!(none, Err(Reject::UntrustedIssuer));
    }

    #[tokio::test]
    async fn refuses_a_forged_or_tampered_signature() {
        let f = fixture().await;
        // Signed by a key the issuer does not publish.
        let other = signing_key(9);
        assert_eq!(
            check(&f, &sign(&other, &header(), &claims())).await,
            Err(Reject::BadSignature)
        );
        // Payload changed after signing.
        let t = sign(&f.key, &header(), &claims());
        let mut parts: Vec<String> = t.split('.').map(String::from).collect();
        let mut c = claims();
        c["roles"] = json!(["studio_admin", "studio_editor"]);
        c["email"] = json!("mallory@example.com");
        parts[1] = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&c).unwrap());
        assert_eq!(check(&f, &parts.join(".")).await, Err(Reject::BadSignature));
        // Not 64 bytes.
        parts[2] = "AAAA".into();
        assert_eq!(check(&f, &parts.join(".")).await, Err(Reject::BadSignature));
    }

    #[tokio::test]
    async fn refuses_a_malleable_signature() {
        // s + L is the same signature to a lenient verifier; verify_strict
        // (and the canonical-S rule) refuses it.
        let f = fixture().await;
        let t = sign(&f.key, &header(), &claims());
        let mut parts: Vec<String> = t.split('.').map(String::from).collect();
        let mut sig = URL_SAFE_NO_PAD.decode(&parts[2]).unwrap();
        // L = 2^252 + 27742317777372353535851937790883648493 (little endian).
        let l: [u8; 32] = [
            0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9,
            0xde, 0x14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10,
        ];
        let mut carry = 0u16;
        for i in 0..32 {
            let v = sig[32 + i] as u16 + l[i] as u16 + carry;
            sig[32 + i] = v as u8;
            carry = v >> 8;
        }
        parts[2] = URL_SAFE_NO_PAD.encode(&sig);
        assert_eq!(check(&f, &parts.join(".")).await, Err(Reject::BadSignature));
    }

    #[tokio::test]
    async fn refuses_a_token_for_another_repo() {
        let f = fixture().await;
        let mut c = claims();
        c["repo"] = json!("shop");
        assert_eq!(
            check(&f, &sign(&f.key, &header(), &c)).await,
            Err(Reject::WrongRepo)
        );
        c.as_object_mut().unwrap().remove("repo");
        assert_eq!(
            check(&f, &sign(&f.key, &header(), &c)).await,
            Err(Reject::WrongRepo)
        );
    }

    #[tokio::test]
    async fn enforces_the_time_window() {
        let f = fixture().await;
        let with = |iat: i64, exp: i64| {
            let mut c = claims();
            c["iat"] = json!(iat);
            c["exp"] = json!(exp);
            sign(&f.key, &header(), &c)
        };
        // Lifetime: 120 is the limit, 121 is over, zero or negative is refused.
        assert!(check(&f, &with(NOW, NOW + 120)).await.is_ok());
        assert_eq!(
            check(&f, &with(NOW, NOW + 121)).await,
            Err(Reject::BadTimes)
        );
        assert_eq!(check(&f, &with(NOW, NOW)).await, Err(Reject::BadTimes));
        assert_eq!(check(&f, &with(NOW + 10, NOW)).await, Err(Reject::BadTimes));
        // exp: valid at exp, expired one second later.
        assert!(check(&f, &with(NOW - 60, NOW)).await.is_ok());
        assert_eq!(
            check(&f, &with(NOW - 61, NOW - 1)).await,
            Err(Reject::Expired)
        );
        // iat: 30 s skew allowed, 31 s refused.
        assert!(check(&f, &with(NOW + 30, NOW + 90)).await.is_ok());
        assert_eq!(
            check(&f, &with(NOW + 31, NOW + 91)).await,
            Err(Reject::NotYetValid)
        );
        // Non-integer or missing times.
        let mut c = claims();
        c["exp"] = json!(1_800_000_060.5);
        assert_eq!(
            check(&f, &sign(&f.key, &header(), &c)).await,
            Err(Reject::BadClaims)
        );
        c["exp"] = json!("1800000060");
        assert_eq!(
            check(&f, &sign(&f.key, &header(), &c)).await,
            Err(Reject::BadClaims)
        );
        c.as_object_mut().unwrap().remove("exp");
        assert_eq!(
            check(&f, &sign(&f.key, &header(), &c)).await,
            Err(Reject::BadClaims)
        );
    }

    #[tokio::test]
    async fn requires_a_verified_email() {
        let f = fixture().await;
        for v in [json!(false), json!("true"), json!(1), Value::Null] {
            let mut c = claims();
            c["email_verified"] = v;
            assert_eq!(
                check(&f, &sign(&f.key, &header(), &c)).await,
                Err(Reject::EmailNotVerified)
            );
        }
        let mut c = claims();
        c.as_object_mut().unwrap().remove("email_verified");
        assert_eq!(
            check(&f, &sign(&f.key, &header(), &c)).await,
            Err(Reject::EmailNotVerified)
        );
    }

    #[tokio::test]
    async fn refuses_unusable_claims() {
        let f = fixture().await;
        for (k, v) in [
            ("email", json!("not-an-address")),
            ("email", json!("a b@example.com")),
            ("email", json!("a@b@example.com")),
            ("email", json!("")),
            ("jti", json!("")),
            ("jti", json!("j".repeat(MAX_JTI_LEN + 1))),
            ("sub", json!("")),
            ("roles", json!("studio_admin")),
            ("roles", json!([1])),
        ] {
            let mut c = claims();
            c[k] = v.clone();
            assert_eq!(
                check(&f, &sign(&f.key, &header(), &c)).await,
                Err(Reject::BadClaims),
                "{k} = {v}"
            );
        }
    }

    #[tokio::test]
    async fn an_unreachable_key_set_refuses() {
        let key = signing_key(7);
        let issuers = vec![issuer("http://127.0.0.1:1/jwks")];
        let r = verify(
            &sign(&key, &header(), &claims()),
            "studio",
            &issuers,
            &JwksCache::default().relaxed(true),
            NOW,
        )
        .await;
        assert_eq!(r, Err(Reject::KeySetUnavailable));
        let issuers = vec![issuer("file:///etc/passwd")];
        let r = verify(
            &sign(&key, &header(), &claims()),
            "studio",
            &issuers,
            &JwksCache::default().relaxed(true),
            NOW,
        )
        .await;
        assert_eq!(r, Err(Reject::KeySetUnavailable));
    }

    #[tokio::test]
    async fn the_key_set_is_cached_and_an_unknown_kid_refetches_once() {
        use std::sync::atomic::Ordering;
        let k1 = signing_key(1);
        let k2 = signing_key(2);
        let body = std::sync::Arc::new(Mutex::new(jwks(&[("k1", &k1)])));
        let (uri, hits) = serve_jwks(body.clone()).await;
        let issuers = vec![issuer(&uri)];
        // No minimum between refetches here, to observe the rotation path.
        let cache = JwksCache::new(JWKS_TTL, Duration::ZERO).relaxed(true);

        let t1 = sign(&k1, &header(), &claims());
        for _ in 0..3 {
            assert!(verify(&t1, "studio", &issuers, &cache, NOW).await.is_ok());
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1, "served from the cache");

        // The issuer rotates: k2 appears. The unknown kid triggers one refetch.
        *body.lock().unwrap() = jwks(&[("k1", &k1), ("k2", &k2)]);
        let mut h2 = header();
        h2["kid"] = json!("k2");
        let t2 = sign(&k2, &h2, &claims());
        assert!(verify(&t2, "studio", &issuers, &cache, NOW).await.is_ok());
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(verify(&t2, "studio", &issuers, &cache, NOW).await.is_ok());
        assert_eq!(hits.load(Ordering::SeqCst), 2, "now cached");

        // A kid nobody publishes: one refetch, then refused.
        let mut h3 = header();
        h3["kid"] = json!("nope");
        let t3 = sign(&k1, &h3, &claims());
        assert_eq!(
            verify(&t3, "studio", &issuers, &cache, NOW).await,
            Err(Reject::UnknownKey)
        );
        assert_eq!(hits.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn forged_kids_cannot_amplify_fetches() {
        use std::sync::atomic::Ordering;
        let k1 = signing_key(1);
        let body = std::sync::Arc::new(Mutex::new(jwks(&[("k1", &k1)])));
        let (uri, hits) = serve_jwks(body).await;
        let issuers = vec![issuer(&uri)];
        let cache = JwksCache::default().relaxed(true);
        assert!(verify(
            &sign(&k1, &header(), &claims()),
            "studio",
            &issuers,
            &cache,
            NOW
        )
        .await
        .is_ok());
        for i in 0..20 {
            let mut h = header();
            h["kid"] = json!(format!("forged-{i}"));
            let r = verify(&sign(&k1, &h, &claims()), "studio", &issuers, &cache, NOW).await;
            assert_eq!(r, Err(Reject::UnknownKey));
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_expired_cache_entry_is_refetched() {
        use std::sync::atomic::Ordering;
        let k1 = signing_key(1);
        let body = std::sync::Arc::new(Mutex::new(jwks(&[("k1", &k1)])));
        let (uri, hits) = serve_jwks(body).await;
        let issuers = vec![issuer(&uri)];
        let cache = JwksCache::new(Duration::from_millis(30), Duration::ZERO).relaxed(true);
        let t = sign(&k1, &header(), &claims());
        assert!(verify(&t, "studio", &issuers, &cache, NOW).await.is_ok());
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(verify(&t, "studio", &issuers, &cache, NOW).await.is_ok());
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    /// The key-set address is the operator's, but the engine still must not be
    /// walked into its own network through it.
    #[tokio::test]
    async fn key_set_addresses_inside_the_network_are_never_fetched() {
        use std::sync::atomic::Ordering;
        let k1 = signing_key(1);
        let body = std::sync::Arc::new(Mutex::new(jwks(&[("k1", &k1)])));
        let (local, hits) = serve_jwks(body).await; // http://127.0.0.1:port/jwks
        let strict = JwksCache::default().relaxed(false);
        let token = sign(&k1, &header(), &claims());
        let port = local
            .rsplit(':')
            .next()
            .unwrap()
            .trim_end_matches("/jwks")
            .to_string();
        for uri in [
            local.clone(),                            // plain http
            format!("https://127.0.0.1:{port}/jwks"), // loopback
            format!("https://[::1]:{port}/jwks"),
            "https://169.254.169.254/latest/meta-data".to_string(), // metadata
            "https://10.0.0.1/jwks".to_string(),
            "https://192.168.0.1/jwks".to_string(),
            format!("https://localhost:{port}/jwks"), // name that means this machine
            "https://user:pw@example.com/jwks".to_string(),
            "file:///etc/passwd".to_string(),
        ] {
            let r = verify(&token, "studio", &[issuer(&uri)], &strict, NOW).await;
            assert_eq!(r, Err(Reject::KeySetUnavailable), "{uri}");
        }
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "nothing reached the local server"
        );
    }

    #[test]
    fn parse_jwks_skips_foreign_keys() {
        let k = signing_key(3);
        let x = URL_SAFE_NO_PAD.encode(k.verifying_key().as_bytes());
        let doc = json!({ "keys": [
            { "kty": "RSA", "kid": "r", "n": "AQAB", "e": "AQAB" },
            { "kty": "OKP", "crv": "X25519", "kid": "x", "x": x },
            { "kty": "OKP", "crv": "Ed25519", "kid": "enc", "use": "enc", "x": x },
            { "kty": "OKP", "crv": "Ed25519", "kid": "short", "x": "AAAA" },
            { "kty": "OKP", "crv": "Ed25519", "x": x },
            { "kty": "OKP", "crv": "Ed25519", "kid": "good", "x": x },
        ]});
        let keys = parse_jwks(doc.to_string().as_bytes()).unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].kid, "good");
        assert!(parse_jwks(b"not json").is_none());
        assert!(parse_jwks(b"{}").is_none());
    }
}

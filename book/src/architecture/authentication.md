# Authentication

RaisinDB provides a pluggable authentication system inspired by Passport.js, implemented in the `raisin-auth` crate. Rather than coupling authentication to a single provider, the system defines a strategy abstraction that lets each tenant mix and match providers -- local passwords, magic links, OIDC, API keys -- while sharing a unified session and token infrastructure underneath.

This chapter covers the full authentication pipeline: from how credentials enter the system, through identity resolution and token issuance, to session lifecycle management. For what happens *after* authentication -- workspace-level roles, permissions, and enforcement -- see the [Access Control](./access-control.md) chapter.

## Architecture

```
┌─────────────────────────────────────────────────────────────┐
│                     AUTHENTICATION LAYER                    │
│                                                             │
│  ┌─────────────┐  ┌─────────────┐  ┌─────────────┐         │
│  │   Local     │  │   OIDC      │  │  Magic Link │  ...    │
│  │  Strategy   │  │  Strategy   │  │  Strategy   │         │
│  └──────┬──────┘  └──────┬──────┘  └──────┬──────┘         │
│         └────────────────┼────────────────┘                 │
│                          ▼                                  │
│              ┌───────────────────────┐                      │
│              │  AuthStrategyRegistry │                      │
│              └───────────┬───────────┘                      │
│                          ▼                                  │
│              ┌───────────────────────┐                      │
│              │      AuthService      │                      │
│              │  (JWT + Sessions)     │                      │
│              └───────────────────────┘                      │
└─────────────────────────────────────────────────────────────┘
```

Every authentication attempt follows the same flow regardless of strategy:

1. The transport layer receives credentials and wraps them in an `AuthCredentials` variant.
2. The `AuthStrategyRegistry` routes the credentials to the matching strategy.
3. The strategy validates the credentials and returns a verified `Identity`.
4. `AuthService` creates or updates a `Session`, then issues JWT access and refresh tokens.

This separation means adding a new authentication method (say, SAML) requires only a new strategy implementation -- the session, token, and middleware infrastructure stays untouched.

## Authentication Strategies

Each strategy maps to one or more variants of the `AuthCredentials` enum:

| Strategy | Credential Variant | Use Case |
|----------|-------------------|----------|
| Local | `UsernamePassword` | Traditional email + password login |
| Magic Link | `MagicLinkToken` | Passwordless email authentication |
| OIDC | `OAuth2Code`, `OAuth2RefreshToken` | Google, Okta, Keycloak, Azure AD |
| One-Time Token | `OneTimeToken` | Email verification, password reset, invitations |
| API Key | `ApiKey` | Machine-to-machine access |

### Local Strategy

Username and password authentication with bcrypt password hashing:

```rust
use raisin_auth::{AuthStrategyRegistry, AuthCredentials};
use raisin_auth::strategies::LocalStrategy;

let registry = AuthStrategyRegistry::new();
registry.register(Arc::new(LocalStrategy::new())).await;

// Authenticate with username/password
let result = auth_service.authenticate(
    "tenant-1",
    AuthCredentials::UsernamePassword {
        username: "user@example.com".to_string(),
        password: "secure-password".to_string(),
    },
).await?;
```

Password complexity is enforced by a configurable policy (see [AuthConfig](#tenant-level-configuration) below). The policy controls minimum and maximum length, and whether uppercase, lowercase, digit, and special characters are required.

### Magic Link Strategy

Passwordless authentication via email-based one-time tokens. The user requests a magic link, receives it by email, and clicking the link completes authentication without ever setting a password:

```rust
let credentials = AuthCredentials::MagicLinkToken {
    token: "one-time-token-from-email".to_string(),
};
```

Magic links are configurable per tenant -- they can be enabled or disabled, and their expiration time is adjustable (see the `magic_link` section of `AuthConfig`).

### OIDC Strategy

OpenID Connect integration with support for:

- **Google** -- Google Workspace and consumer accounts
- **Okta** -- Enterprise identity provider
- **Keycloak** -- Open-source identity management
- **Azure AD** -- Microsoft identity platform

The OIDC strategy requires the `oidc` feature flag:

```toml
[dependencies]
raisin-auth = { path = "../raisin-auth", features = ["oidc"] }
```

The HTTP transport exposes two endpoints per provider: one to start the OAuth2 flow (`GET /auth/oidc/{provider}`) and one to handle the callback (`GET /auth/oidc/{provider}/callback`). On successful callback, the strategy resolves the provider's user ID to a local `Identity`, creating one if it does not exist, and links the provider via `LinkedProvider`.

### Trusted Token Exchange

A repository can accept a sign-in token that an external issuer signed (for example a hosting control plane that signs its members into their Studio). `POST /auth/{repo}/token-exchange` with `{ "token": "<jws>" }` redeems it for the same session `POST /auth/{repo}/login` answers.

The repo opts in with `trusted_token_issuers` on its `raisin:RepoAuthConfig` (`raisin:system:/config/repos/{repo}`): a list of `{ issuer, jwks_uri, audience, allowed_roles }`. Empty (the default) closes the exchange. A token is a compact JWS, header `{ "alg": "EdDSA", "kid", "typ": "maravilla-sso+jwt" }`, claims `iss`, `aud`, `sub`, `email`, `email_verified`, `repo`, `roles`, `iat`, `exp`, `jti`. It is accepted only when:

1. the signature verifies strictly (Ed25519, `verify_strict`) against the key `kid` of the entry's JWKS (cached up to 10 minutes; an unknown `kid` refetches once, at most every 10 seconds);
2. an entry has `issuer == iss` and `audience == aud`, and `repo` equals the path's repo;
3. `exp - iat <= 120` and `iat - 30 <= now <= exp`;
4. `email_verified` is `true`;
5. its `jti` was not redeemed before (remembered until `exp + 60` s as a `raisin:OneTimeToken`).

Every refusal is the same `401 INVALID_TOKEN`; the reason is only logged. The engine then finds the identity by email (or creates it, verified; `allow_registration` does not apply because the issuer vouches for the member), ensures its `raisin:User` node in the repo and **adds** `roles ∩ allowed_roles` to it. Roles granted in the repo are never removed.

### App Sign-in (OAuth app clients)

Native and mobile apps sign a person in through the system browser with OAuth 2.1 and PKCE and receive an ordinary identity session for the repository. The repository opts in per app with `app_clients` on its `raisin:RepoAuthConfig`. See [Signing in native and mobile apps](./oauth-app-clients.md).

### One-Time Token Strategy

Short-lived tokens for specific purposes like email verification, password reset, or workspace invitations. These tokens are single-use and expire quickly, making them suitable for sensitive operations.

### API Key Strategy

Long-lived credentials for machine-to-machine access. API keys authenticate as an identity but bypass the interactive login flow, making them suitable for CI/CD pipelines, scripts, and service integrations.

## Identity

The `Identity` is RaisinDB's representation of a person or service account within a tenant. It is the anchor point that ties together all authentication methods and sessions for a single user.

```rust
pub struct Identity {
    pub identity_id: String,
    pub tenant_id: String,
    pub email: String,
    pub email_verified: bool,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub is_active: bool,
    pub linked_providers: Vec<LinkedProvider>,
    pub local_credentials: Option<LocalCredentials>,
    pub metadata: HashMap<String, serde_json::Value>,
    pub created_at: StorageTimestamp,
    pub last_login_at: Option<StorageTimestamp>,
}
```

Key properties:

| Field | Purpose |
|-------|---------|
| `identity_id` | Globally unique identifier within the tenant |
| `email_verified` | Whether the email has been confirmed; used in `GlobalFlags` on tokens |
| `is_active` | Disabled identities cannot authenticate |
| `linked_providers` | External providers (OIDC, etc.) linked to this identity |
| `local_credentials` | Bcrypt-hashed password for local strategy |
| `metadata` | Arbitrary key-value data attached by the application |

### Identity Linking

A single identity can be linked to multiple authentication providers. For example, a user might authenticate with both Google OIDC and a local password. Each link is tracked by a `LinkedProvider`:

```rust
pub struct LinkedProvider {
    pub strategy_id: String,      // e.g., "oidc:google"
    pub external_id: String,      // Provider's user ID
    pub display_name: Option<String>,
    pub linked_at: StorageTimestamp,
}
```

The `strategy_id` uses a namespaced format (`oidc:google`, `oidc:okta`) so that multiple OIDC providers can coexist without collision. When an OIDC callback returns, the system first searches for an existing identity with a matching `(strategy_id, external_id)` pair before creating a new one.

### Stable user keys (the user home path)

In each repository a person is a `raisin:User` node in `raisin:access_control`,
their **home**. A home the engine creates lives at

```text
/users/internal/<user_key>        user_key = u_ + 22 random base62 characters
```

The key is minted once when the home is created and is never derived from the
email address or the identity UUID. The home path is therefore the person's
stable key: it is what `auth.home`, the JWT `home` claim and every reference
to the home already carry, it survives an email change and a re-registration
(which rebinds `user_id`), and a package or backup round trip keeps it.
Node ids are not a person key (they change when content is recreated or
installed from YAML without ids); `user_id` is the tenant identity, kept
outside repository backups.

The contract:

- **Minted in one place.** The storage write path (transaction `add_node` /
  `put_node`, repository create and deep create; `raisin_rocksdb::user_homes`)
  names every `raisin:User` created directly under `/users/internal` by a
  freshly minted key, whichever entry point created it (identity
  provisioning: registration, login, magic link, OIDC, guests, admin
  identity creation; the node API; SQL `INSERT` and
  `CREATE USER ... IN FOLDER '/users/internal'`). The entry points read the
  stored node back for the real path. A supplied name is never adopted, even
  when it looks like a key: nobody can pick or re-claim a person's key.
- **Imports keep the key.** A package install (a content import by a system
  principal) keeps the path its content carries, a key or a legacy home; an
  import that would write a keyed home over a different person (another
  email) is refused as a key collision. A backup restore writes the records
  as they are.
- **Immutable.** A home, and the folders holding every home (`/users`,
  `/users/internal`), cannot be moved or renamed (node API, SQL `MOVE`, a
  `put` that changes the path). Only a package migration (inside an install)
  may. Delete and recreate is a new person with a new key.
- **Found by email.** Re-registration and login find an existing home by its
  unique `email` property, then at the legacy email-slug path.
- **One rule for "which user node is this identity".**
  `raisin_core::services::user_resolution::resolve_user_node` is used by the
  permission service (and with it every auth context and `auth.home`), the
  SQL ACL statements, identity provisioning and the identity cascade: the
  `raisin:User` whose `user_id` property is the identity id (more than one is
  an error, never "the first"), else the legacy `/users/<id>` only when that
  node is a `raisin:User` with that `user_id`.
- **Exposed** as `auth.user_key` in permission conditions (RLS and REL,
  also `$auth.user_key` / `$user.user_key` in role conditions), `user_key` in
  `GET /auth/{repo}/me` and `/auth/me`, `caller.user_key` in a function's
  context, and `user_key` in the JS SDK's `IdentityMe`. It is not in the JWT
  and never taken from the token's `home` claim: it is derived from the user
  node resolved for the request's repository (`AuthContext::resolved_home`,
  the node that also gives `auth.local_user_id`), and only when that path is
  exactly `/users/internal/<key>`. Absent for anonymous callers and for homes
  created before keys (email-slug paths are left as they are; there is no
  migration). `auth.home` is the same resolved node path; a token's `home`
  claim is only a fallback when no user node was resolved, and only for a
  token issued for exactly this repository (a token without a `repository`
  claim never supplies a home). Refreshed tokens keep their `repository`.
- **A deleted person never comes back.** Deleting a user home on `main`
  (where `raisin:access_control` lives) through the node API, SQL `DELETE`,
  `DROP USER`, the admin console, an erasure or a cascade records its key in
  the tenant's **retired user keys ledger**: the key and the time, no email,
  no name, no repository. The decision is made on the authoritative copy
  only: the delete on `main` retires the key whatever copies exist on other
  branches or in other repositories (copies never veto). Branch prunes,
  merges, displacements, deletes on other branches and the replication apply
  never retire a key. The one exception is a home recreated in place: when
  another live home with the key is on `main` at HEAD, the key stays. The
  ledger is tenant storage next to the identities, not repository content,
  so deleting, recreating or restoring a repository does not lose it. An
  import into a repository leaves a retired home out unless the living
  person is right there (a live home with that key on `main` at HEAD of the
  target: an update, logged as a warning). A mistaken retirement is corrected
  only by an administrator's un-retire, never automatically.
  - Administrators can list the ledger and un-retire a key retired by
    mistake: `GET /api/raisindb/sys/{tenant}/retired-user-keys`,
    `DELETE /api/raisindb/sys/{tenant}/retired-user-keys/{user_key}` (tenant
    admin with console access; audit-logged with the key only). Cluster
    note: the ledger is written on the node that ran the delete; it is not
    replicated yet.
  - A package install (any mode) skips a home whose key is retired, with
    everything below it and every relation on it, and reports
    `skipped_retired_keys` (count) and `skipped_retired_key_list` (keys only)
    in its result; `relations_skipped_retired` counts the relations.
  - A backup carries the ledger (`retired_user_keys.jsonl`); a restore merges
    it into the tenant ledger (union, never a replacement) and then leaves
    out every retired home with its subtree and relations
    (`RestoreReport::skipped_retired_keys`).
  - Branch copies and merges refuse a retired home; a write that would keep
    a carried key refuses a retired one; a freshly minted key is never a
    retired one.
  - **Override, for deliberate disaster recovery only:**
    `POST /api/repos/{repo}/packages/{name}/install?allow_retired_user_keys=true`
    (administrators only) or `RestoreOptions::allow_retired_user_keys`. It is
    off by default and logged as an audit event (target `raisin::audit`) with
    the actor and the restored keys. **GDPR:** restoring a deleted person
    re-creates personal data that was erased; do it only when the deletion
    itself was the mistake, and record why.
- **Returning by email is a new person.** Someone who was deleted and signs
  up again with the same address gets a new home with a new key; nothing
  links the two. What the ledger refuses is bringing the OLD home back.
- **Who can see it.** The built-in `authenticated_user` role lets every
  signed-in user read every `raisin:User` node (`display_name` field only)
  and friends read profiles, so a key is visible to other users; it is an
  identifier, not a secret.
- **For admins** the key says nothing: user homes carry `title` (the name,
  else the email), `display_name` and `email`, and admin tools show those.

`raisin_models::auth::is_user_key` checks the format
(`^u_[0-9A-Za-z]{22}$`); `user_key_from_home` returns the key of a home path.
Applications should reject a home that is not keyed where they rely on it.

## JWT Tokens

Authentication produces a pair of tokens with different lifetimes and purposes:

- **Access Token** (1 hour) -- Short-lived JWT containing user claims. Validated on every request by the auth middleware. Kept intentionally compact for fast validation.
- **Refresh Token** (30 days) -- Longer-lived token for obtaining new access tokens without re-authentication. Supports rotation for security.

### AuthClaims

The access token carries the following claims:

```rust
pub struct AuthClaims {
    pub sub: String,              // identity_id
    pub email: String,
    pub tenant_id: String,
    pub repository: Option<String>,
    pub home: Option<String>,     // raisin:User node path for path-based ACL
    pub sid: String,              // session_id
    pub auth_strategy: String,
    pub auth_time: i64,           // For sudo mode re-auth
    pub global_flags: GlobalFlags,
    pub token_type: TokenType,
    pub exp: i64,
    pub iat: i64,
    pub nbf: Option<i64>,
    pub jti: String,
    pub iss: Option<String>,
    pub aud: Option<String>,
}
```

A few claims deserve explanation:

| Claim | Purpose |
|-------|---------|
| `home` | Points to the `raisin:User` node for this identity in a workspace. Used by the [Access Control](./access-control.md) layer for path-based ACL resolution. |
| `auth_time` | Records when the user last actively authenticated (not refreshed). Enables sudo mode -- sensitive operations can require that `auth_time` be within the `sudo_threshold_seconds` window. |
| `auth_strategy` | Which strategy produced this token (`local`, `oidc:google`, etc.). Policies can require specific strategies for sensitive operations. |
| `global_flags` | Tenant-wide flags that travel with every request (see below). |
| `token_type` | Distinguishes access, refresh, and impersonation tokens. |

Note that **workspace permissions are NOT stored in the JWT**. They are resolved per-request via an LRU cache with a 5-minute TTL, keeping tokens small and permissions always fresh. See [Access Control](./access-control.md) for details.

### GlobalFlags

```rust
pub struct GlobalFlags {
    pub is_tenant_admin: bool,
    pub email_verified: bool,
    pub must_change_password: bool,
}
```

These flags are embedded in every access token so the middleware can enforce tenant-wide policies (like blocking unverified emails or forcing password changes) without additional storage lookups.

### TokenType

```rust
pub enum TokenType {
    Access,
    Refresh,
    Impersonation { original_user_id: String },
}
```

The `Impersonation` variant supports admin debugging workflows. When an admin impersonates a user (via the `X-Raisin-Impersonate` header), the resulting token records the original admin's identity so audit logs can distinguish impersonated actions from real ones.

## Session Management

Every successful authentication creates a server-side `Session`. Sessions are the ground truth for whether a user is logged in -- even if a JWT has not yet expired, the middleware checks that the referenced session has not been revoked.

```rust
pub struct Session {
    pub session_id: String,
    pub tenant_id: String,
    pub identity_id: String,
    pub strategy_id: String,
    pub created_at: StorageTimestamp,
    pub expires_at: StorageTimestamp,
    pub last_activity_at: StorageTimestamp,
    pub client_info: ClientInfo,
    pub revoked: bool,
    pub refresh_token_hash: Option<String>,
    pub token_family: String,
    pub token_generation: u32,
}
```

### Refresh Token Rotation

When `rotate_refresh_tokens` is enabled (the default), each use of a refresh token issues a new refresh token and increments `token_generation`. The old refresh token becomes invalid immediately.

The `token_family` field ties all refresh tokens in a rotation chain to the same root. If a previously-used refresh token is presented again -- indicating it was stolen and the legitimate user already rotated past it -- the system detects this as **token reuse**. When `revoke_on_reuse_detection` is enabled, the entire token family is revoked, forcing re-authentication on all devices that share the compromised chain.

### Session Limits

The `max_sessions_per_user` setting (default: 10) caps how many concurrent sessions a single identity can hold. When the limit is reached, the oldest session is revoked to make room for the new one.

## HTTP API Endpoints

### Identity Authentication

| Method | Path | Description |
|--------|------|-------------|
| `POST` | `/auth/providers` | List available authentication providers for the tenant |
| `POST` | `/auth/register` | Register a new user with local credentials |
| `POST` | `/auth/login` | Authenticate with credentials |
| `POST` | `/auth/magic-link` | Request a magic link email |
| `GET` | `/auth/magic-link/verify` | Verify a magic link token |
| `POST` | `/auth/{repo}/token-exchange` | Sign in with a token a trusted issuer signed |
| `GET` | `/auth/oidc/{provider}` | Start an OIDC authentication flow |
| `GET` | `/auth/oidc/{provider}/callback` | Handle the OIDC provider callback |
| `POST` | `/auth/refresh` | Exchange a refresh token for a new access token |
| `POST` | `/auth/logout` | Logout and revoke the current session |
| `GET` | `/auth/sessions` | List all sessions for the current user |
| `DELETE` | `/auth/sessions/{session_id}` | Revoke a specific session |
| `GET` | `/auth/me` | Return the current user's identity and claims |

### Workspace Access

These endpoints manage who can access a workspace. For the permission model within a workspace (roles, groups, node-level permissions), see [Access Control](./access-control.md).

| Method | Path | Description |
|--------|------|-------------|
| `POST` | `/repos/{repo}/access/request` | Request access to a workspace |
| `GET` | `/repos/{repo}/access/requests` | List pending access requests |
| `POST` | `/repos/{repo}/access/approve/{request_id}` | Approve an access request |
| `POST` | `/repos/{repo}/access/deny/{request_id}` | Deny an access request |
| `POST` | `/repos/{repo}/access/invite` | Invite a user to a workspace |
| `POST` | `/repos/{repo}/access/revoke/{identity_id}` | Revoke a user's workspace access |
| `GET` | `/repos/{repo}/access/members` | List workspace members |

## Auth Middleware

The HTTP transport layer uses two middleware variants to protect routes:

1. **`require_auth_middleware`** -- Validates the JWT, checks that the referenced session is active, and injects `AuthClaims` into the request context. Returns `401 Unauthorized` if the token is missing, expired, or the session is revoked.

2. **`optional_auth_middleware`** -- Performs the same validation when a token is present, but allows the request to proceed anonymously if no token is provided. Used for public content endpoints where authentication enhances but does not gate access.

Both middleware variants support **dual JWT validation** -- they accept tokens signed by either the tenant's user signing key or the admin signing key. This allows admin tooling and user-facing applications to share the same API surface.

**Admin impersonation** is supported via the `X-Raisin-Impersonate` header. When an admin-signed token includes this header, the middleware resolves the target user's identity and issues an `Impersonation` token type, preserving the original admin's ID for audit purposes.

## Tenant-Level Configuration

Each tenant configures authentication independently through the `AuthConfig` node type. This is stored as a node in the tenant's system workspace, making it versionable and replicable like any other data.

| Property | Type | Default | Description |
|----------|------|---------|-------------|
| `session_duration_hours` | Number | 24 | How long a session remains valid |
| `refresh_token_duration_days` | Number | 30 | Refresh token lifetime |
| `max_sessions_per_user` | Number | 10 | Concurrent session limit per identity |
| `sudo_threshold_seconds` | Number | 300 | Max age of `auth_time` for sensitive operations |
| `rotate_refresh_tokens` | Boolean | true | Issue new refresh token on each use |
| `revoke_on_reuse_detection` | Boolean | true | Revoke token family on reuse detection |
| `audit_enabled` | Boolean | true | Log authentication events |
| `anonymous_enabled` | Boolean | false | Allow unauthenticated access |

### Password Policy

Nested under `password_policy`:

| Property | Description |
|----------|-------------|
| `min_length` | Minimum password length |
| `max_length` | Maximum password length |
| `require_uppercase` | Require at least one uppercase letter |
| `require_lowercase` | Require at least one lowercase letter |
| `require_digit` | Require at least one digit |
| `require_special` | Require at least one special character |

### Magic Link Settings

Nested under `magic_link`:

| Property | Description |
|----------|-------------|
| `enabled` | Whether magic link authentication is available |
| `expiration_minutes` | How long a magic link remains valid |

### Rate Limiting

Nested under `rate_limiting`:

| Property | Description |
|----------|-------------|
| `max_attempts_per_minute` | Throttle for authentication attempts |
| `lockout_duration_minutes` | How long an account is locked after too many failures |
| `lockout_threshold` | Number of failures before lockout triggers |

This per-tenant configuration allows different tenants on the same RaisinDB instance to use different authentication providers, password policies, and security settings without any code changes.

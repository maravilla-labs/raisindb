# Signing in native and mobile apps (OAuth app clients)

A desktop or mobile app that works against a repository signs the person in through the system
browser with standard OAuth 2.1: authorization code, PKCE (`S256`), a custom-scheme or loopback
redirect (RFC 8252). The result is an ordinary identity session for the repository, the same one
`POST /auth/{repo}/login` gives a browser: it works on the WebSocket and on every identity HTTP route,
refreshes the same way, and shows up in the person's session list where it can be revoked.

This is the same authorization server that lets MCP clients connect, with one difference in what the
client asks for.

## Two kinds of grant

| | MCP grant | App grant |
|---|---|---|
| `resource` | `{issuer}/mcp/{repo}/{branch}/{slug}` | `{issuer}/auth/{repo}` |
| Who may ask | any client (dynamic client registration) | only clients listed in the repository's config |
| Token | bound to the MCP endpoint (`aud`), refused as a login token | a login token: no `aud`, names the repository |
| Refresh | `POST /token` with `grant_type=refresh_token` | `POST /auth/{repo}/refresh` |
| Consent | scopes the person already holds | full access as the person |

An MCP token is still refused by the WebSocket handshake and the identity routes. An app grant never
produces one.

## Allowing an app

An app may ask for a session only when the repository says so. On the repository's
`raisin:RepoAuthConfig` node (`raisin:system:/config/repos/{repo}`):

```yaml
app_clients:
  - client_id: studio-desktop          # fixed, chosen by you
    client_name: Studio                # what the consent shows
    redirect_uris:                     # exact match, no wildcards
      - mstudio://oauth/callback
      - http://127.0.0.1:53682/callback
login_url: https://studio.example.com/oauth/consent   # optional, see below
app_approval_max_auth_age_seconds: 600                 # optional, see below
cors_allowed_origins:
  - https://studio.example.com
```

An empty or missing `app_clients` refuses every app sign-in. A client registered dynamically is
never an app client: the list fixes the `client_id`, the name the person reads and the redirect
URIs, so a random client cannot ask for a full session under a name it picked. Remove an entry and
the next request, including the code redemption of a sign-in already under way, is refused.

Redirect URIs match exactly, with one exception, RFC 8252 section 7.3: a registered `http` loopback
IP literal with **no port**, `http://127.0.0.1/callback` or `http://[::1]/callback`, matches a
request whose redirect has **any port**, so an app can bind a free port at sign-in time. Scheme,
host, path and query must still match exactly, and the code is redeemed only with the same redirect
(port included) that started the sign-in. `localhost` is a name, not a loopback literal, so
`http://localhost/cb` stays an exact match, as does a registered URI that names a port, a custom
scheme and any non-loopback `http` URI.
`http://127.0.0.1:80/cb` is `http://127.0.0.1/cb` (80 is the default port for `http`), so it is
port-agnostic too; to pin a port, register a non-default one.

## The flow

1. The app makes a PKCE verifier and challenge and opens the system browser at
   `{issuer}/authorize?response_type=code&client_id=studio-desktop&redirect_uri=...&state=...&code_challenge=...&code_challenge_method=S256&resource={issuer}/auth/{repo}&device_name=Ada%27s%20Mac`.
   `device_name` is optional; the session is labelled "Studio on Ada's Mac" in the session list.
2. The person signs in and approves (below).
3. The browser is sent to the redirect URI with `code` and the app's `state`, or with
   `error=access_denied`. The app checks `state`.
4. The app posts to `{issuer}/token`: `grant_type=authorization_code`, `code`, `redirect_uri`,
   `client_id`, `code_verifier`. The answer is the login answer, plus the OAuth names:

   ```json
   { "access_token": "...", "refresh_token": "...", "token_type": "Bearer",
     "expires_in": 3600, "expires_at": 1790000000, "identity": { "id": "...", "email": "...", "home": "..." } }
   ```

5. The app uses the access token (WebSocket `authenticate`, HTTP bearer) and refreshes at
   `POST /auth/{repo}/refresh` with `{ "refresh_token": "..." }`. Each refresh rotates the token;
   presenting an old one ends the session. There is no second refresh path: this server issues no
   OAuth refresh token for an app grant.

A code is single use, lives five minutes and is bound to the client, the redirect URI and the PKCE
challenge. The token endpoint refuses a wrong or missing verifier, a different redirect URI, a
replayed code and a code from another tenant.

## Signing in and consent

**Built-in form.** With no `login_url`, `/authorize` shows a password form. It states that the app
gets full access as the person and stays signed in until the session is ended.

**Your own page.** With `login_url`, the form is replaced by a page you host, where the person is
already signed in by any method (password, single sign-on, magic link). `/authorize` redirects the
browser to `login_url?request=<handle>`. The handle is sealed and expires in ten minutes. It carries
the client, redirect URI, PKCE challenge and device label, none of which the page can read or change.
The origin of `login_url` must be one of the repository's `cors_allowed_origins`; otherwise the
request is refused. The URL must be `https`; plain `http` is accepted only for `localhost`,
`127.0.0.1` and `[::1]`. The redirect, the consent page and the form carry
`Content-Security-Policy: frame-ancestors 'none'`, `X-Frame-Options: DENY`,
`Cache-Control: no-store` and `Referrer-Policy: no-referrer`, so a consent cannot be framed and the
handle in the URL is not cached or sent onward.
The engine sets these on its own responses only. The `login_url` page you host must itself send
`Referrer-Policy: no-referrer` (or scrub `?request=` from the URL on load), or the handle can leak
in the `Referer` of anything the page links to or loads.

The page then calls two endpoints on the engine, from the browser:

- `GET /auth/{repo}/oauth/request?request=<handle>` returns what to show:
  `{ client_name, device_name, repository, expires_at }`.
- `POST /auth/{repo}/oauth/decision` with the person's own identity access token for `{repo}` as
  `Authorization: Bearer` and body `{ "request": "<handle>", "decision": "approve" | "deny" }`
  returns `{ "redirect_to": "<redirect_uri>?code=...&state=..." }` (or
  `?error=access_denied&state=...`). The page sends the browser there.

Approving mints a persistent session, so the approver must have **signed in recently**. The session
behind the token must have been created within `app_approval_max_auth_age_seconds` (default 600).
Refreshing a token renews the token, never the session, so a stolen or long-lived access token is not
enough. An older session is answered `401` with error `reauth_required` (and
`max_auth_age_seconds`): the page sends the person through a normal sign-in and calls again, the
handle is not used up. An app session (`auth_strategy: oauth_app`) or an impersonation token cannot
approve at all: `403` with `approver_not_allowed`.

The decision is also refused (`401`) without an identity token, with an API-key or MCP token, or when
the session behind the token has been ended; refused (`403`) for a token that names no repository or
another one, and for a client that is no longer listed; and refused (`400`) for a tampered, expired
or already decided handle. The code is bound to the
identity that approved, so the app receives the session of whoever approved on that page.

## Operating it

- `GET /auth/sessions` lists app sessions with `auth_strategy: oauth_app` and their `device_name`;
  `DELETE /auth/sessions/{id}` revokes one. An access token already issued stays valid until it
  expires (one hour by default), the same as any session; the next refresh fails.
- Each app session records the `client_id` and repository it was issued for. Delisting an app
  (removing it from `app_clients`) ends its sessions at their next `POST /auth/{repo}/refresh`
  (`401`, `APP_CLIENT_NOT_ALLOWED`, the session is revoked and stays revoked if the app is listed
  again). To end them now, an operator calls
  `POST /auth/{repo}/oauth/clients/{client_id}/revoke-sessions` (operator or superadmin token only;
  an identity user gets `403`), which answers `{ "revoked": <n> }`. Access tokens already issued live
  until they expire.
- The built-in form locks an account by the tenant's auth policy (threshold and duration), like the
  normal sign-in, and an unknown email costs the same time as a wrong password.
- A wrong PKCE verifier or redirect URI at `/token` is refused before the code is claimed, so someone
  who intercepted a code cannot burn it for the app. A correct redemption still uses it up once.
- The device label is trimmed, stripped of control and Unicode format characters (bidi overrides,
  zero-width characters) and capped at 80 characters and 160 bytes.
- The session lifetime is the tenant's "remember me" lifetime, and extends on use.
- The consent text and the session label are the only places an app's name appears, and both come
  from the repository's configuration, never from the request.

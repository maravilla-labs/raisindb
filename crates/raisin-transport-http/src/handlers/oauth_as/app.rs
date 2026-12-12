// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! App sign-in at `/authorize`: the half of the authorization endpoint that
//! serves native and mobile apps (resource `{issuer}/auth/{repo}`).
//!
//! The request is accepted only for a client the repo's auth config lists
//! (`app_clients`); a dynamically registered client is refused, because the
//! entry fixes the `client_id`, the name the consent shows and the exact
//! redirect URIs. The person then either lands on the repo's own sign-in page
//! (`login_url`, see [`super::app_decision`]) or on the built-in password form,
//! and either way the code that comes out is redeemed by [`super::app_token`]
//! for an ordinary identity session.

use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};

use raisin_auth::authserver::{
    app_client, clean_device_name, AuthServerError, AuthorizationRequest, PendingAuthorization,
    ResourceOwner, ValidatedAuthorizationRequest, PENDING_AUTHORIZATION_TTL_SECONDS, PENDING_KIND,
};
use raisin_models::auth::AppOAuthClient;

use super::authorize::{
    access_denied_response, server_error_response, verify_owner_credentials, AuthorizeForm,
    AuthorizeQuery,
};
use super::consent::render_app_consent_form;
use super::helpers::{
    app_resource_url, issuer_from_request, load_tenant_trusted_hosts, oauth_error_response,
    origin_of,
};
use crate::handlers::identity_auth::repo_auth_config::{resolve_app_oauth, AppOAuthSettings};
use crate::middleware::TenantInfo;
use crate::state::AppState;

/// A request that passed every check up to "who is the person?".
pub(super) struct Prepared {
    pub validated: ValidatedAuthorizationRequest,
    pub client: AppOAuthClient,
    pub settings: AppOAuthSettings,
    /// Label the session will carry: "<app> on <device>", or just "<app>".
    pub device_name: Option<String>,
}

/// The app client entry the repo lists under `client_id`.
pub(super) fn find_client<'a>(
    settings: &'a AppOAuthSettings,
    client_id: &str,
) -> Result<&'a AppOAuthClient, AuthServerError> {
    settings
        .clients
        .iter()
        .find(|c| c.client_id == client_id)
        .ok_or_else(|| {
            AuthServerError::UnauthorizedClient(
                "this client is not allowed to sign people in to this repository".to_string(),
            )
        })
}

/// The session label: the app's name, with the device the app reported.
pub(super) fn session_label(client_name: &str, device: Option<&str>) -> Option<String> {
    let device = device.and_then(clean_device_name);
    clean_device_name(&match device {
        Some(d) => format!("{client_name} on {d}"),
        None => client_name.to_string(),
    })
}

/// Validate an app authorization request against the repo's configuration.
pub(super) async fn prepare(
    state: &AppState,
    headers: &HeaderMap,
    tenant_id: &str,
    req: &AuthorizationRequest,
    repo: &str,
    device: Option<&str>,
) -> Result<Prepared, AuthServerError> {
    let resource = req.resource.clone().unwrap_or_default();

    // The resource must be on this issuer's own origin: a client cannot choose
    // an audience for someone else (same rule as an MCP resource).
    let tenant_hosts = load_tenant_trusted_hosts(state, tenant_id).await;
    let issuer = issuer_from_request(headers, &tenant_hosts)?;
    let requested_origin = origin_of(&resource).ok_or_else(|| {
        AuthServerError::InvalidTarget(format!("resource '{resource}' has no usable origin"))
    })?;
    let issuer_origin = origin_of(&issuer).unwrap_or_else(|| issuer.clone());
    if requested_origin != issuer_origin {
        return Err(AuthServerError::InvalidTarget(format!(
            "resource origin '{requested_origin}' is not this authorization server's issuer \
             '{issuer_origin}'"
        )));
    }

    let settings = resolve_app_oauth(state, tenant_id, repo).await;
    let entry = find_client(&settings, &req.client_id)?.clone();
    let client = app_client(
        tenant_id,
        &entry.client_id,
        &entry.client_name,
        &raisin_auth::authserver::app_redirect_uris(
            &entry.redirect_uris,
            req.redirect_uri.as_deref(),
        ),
    );

    let mut validated = state
        .oauth_server
        .begin_authorization_for_client(&client, req)?;
    validated.resource = app_resource_url(&issuer, repo);

    let device_name = session_label(&entry.client_name, device);
    Ok(Prepared {
        validated,
        client: entry,
        settings,
        device_name,
    })
}

/// `GET /authorize` for an app resource.
#[cfg(feature = "storage-rocksdb")]
pub(super) async fn authorize_get(
    state: AppState,
    tenant_info: TenantInfo,
    headers: HeaderMap,
    query: AuthorizeQuery,
    repo: String,
) -> Response {
    let tenant_id = tenant_info.tenant_id;
    let req = AuthorizationRequest::from(&query);
    let prepared = match prepare(
        &state,
        &headers,
        &tenant_id,
        &req,
        &repo,
        query.device_name.as_deref(),
    )
    .await
    {
        Ok(p) => p,
        Err(err) => return oauth_error_response(&err),
    };

    // A repo that names a sign-in page delegates the whole interaction to it:
    // the person is already signed in there by whatever method, and the page
    // approves with their own identity token.
    if let Some(login_url) = prepared.settings.login_url.clone() {
        return delegate(&state, &tenant_id, &repo, &prepared, &login_url);
    }

    with_page_headers(
        Html(render_app_consent_form(
            &prepared.validated,
            &repo,
            &prepared.client.client_name,
            prepared.device_name.as_deref(),
        ))
        .into_response(),
    )
}

/// Headers for every page that carries a sign-in decision or a request handle:
/// not framable (clickjacking a consent), not cached, and no Referer (the
/// handle in the URL must not leak onward).
fn with_page_headers(mut resp: Response) -> Response {
    use axum::http::{header, HeaderValue};
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

/// Plain http is acceptable for the sign-in page only on this machine.
fn is_loopback_host(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Seal the request into a handle and send the browser to the repo's page.
fn delegate(
    state: &AppState,
    tenant_id: &str,
    repo: &str,
    prepared: &Prepared,
    login_url: &str,
) -> Response {
    let misconfigured = |why: &str| {
        tracing::warn!(repo, why, "app sign-in page is misconfigured");
        oauth_error_response(&AuthServerError::ServerError(
            "the sign-in page configured for this repository is not usable".to_string(),
        ))
    };
    let Ok(mut target) = url::Url::parse(login_url) else {
        return misconfigured("login_url is not a URL");
    };
    // The page must be an origin the repo already trusts for cross-origin
    // calls: it is the page that will call the decision endpoint.
    let page_origin = origin_of(login_url).unwrap_or_default();
    let trusted = prepared
        .settings
        .allowed_origins
        .iter()
        .any(|o| origin_of(o).as_deref() == Some(page_origin.as_str()));
    if !trusted {
        return misconfigured("login_url origin is not in cors_allowed_origins");
    }
    // The handle travels in this URL and the page holds a bearer token: https,
    // or http only for a page on this machine.
    let scheme_ok = match target.scheme() {
        "https" => true,
        "http" => is_loopback_host(&target),
        _ => false,
    };
    if !scheme_ok {
        return misconfigured("login_url must be https (http only on loopback)");
    }

    let now = chrono::Utc::now().timestamp();
    let pending = PendingAuthorization {
        kind: PENDING_KIND.to_string(),
        id: uuid::Uuid::new_v4().to_string(),
        tenant_id: tenant_id.to_string(),
        repository: repo.to_string(),
        client_id: prepared.client.client_id.clone(),
        redirect_uri: prepared.validated.redirect_uri.clone(),
        state: prepared.validated.state.clone(),
        code_challenge: prepared.validated.code_challenge.clone(),
        code_challenge_method: prepared.validated.code_challenge_method,
        resource: prepared.validated.resource.clone(),
        client_name: prepared.client.client_name.clone(),
        device_name: prepared.device_name.clone(),
        expires_at: now + PENDING_AUTHORIZATION_TTL_SECONDS,
    };
    let handle = match state.oauth_server.seal_pending(&pending) {
        Ok(h) => h,
        Err(err) => return oauth_error_response(&err),
    };
    target.query_pairs_mut().append_pair("request", &handle);
    with_page_headers(Redirect::to(target.as_str()).into_response())
}

/// `POST /authorize` for an app resource: the built-in password form.
#[cfg(feature = "storage-rocksdb")]
pub(super) async fn authorize_post(
    state: AppState,
    tenant_info: TenantInfo,
    headers: HeaderMap,
    form: AuthorizeForm,
    repo: String,
) -> Response {
    let tenant_id = tenant_info.tenant_id;
    let req = AuthorizationRequest::from(&form);
    let prepared = match prepare(
        &state,
        &headers,
        &tenant_id,
        &req,
        &repo,
        form.device_name.as_deref(),
    )
    .await
    {
        Ok(p) => p,
        Err(err) => return oauth_error_response(&err),
    };
    // A repo that delegates sign-in has no password form: refuse a direct POST.
    if prepared.settings.login_url.is_some() {
        return access_denied_response("This repository signs people in on its own page.");
    }

    let identity =
        match verify_owner_credentials(&state, &tenant_id, &form.email, &form.password).await {
            Ok(identity) => identity,
            Err(resp) => return resp,
        };
    let owner = ResourceOwner {
        identity_id: identity.identity_id,
        email: identity.email,
        repository: repo,
        branch: "main".to_string(),
        granted_scopes: Vec::new(),
    };
    let code = match state
        .oauth_server
        .complete_app_authorization(
            &tenant_id,
            &prepared.validated,
            &owner,
            prepared.device_name,
        )
        .await
    {
        Ok(code) => code,
        Err(err) => return oauth_error_response(&err),
    };

    let mut redirect = match url::Url::parse(&prepared.validated.redirect_uri) {
        Ok(u) => u,
        Err(_) => return server_error_response("registered redirect_uri is not a URL"),
    };
    redirect.query_pairs_mut().append_pair("code", &code);
    if let Some(state_val) = &prepared.validated.state {
        redirect.query_pairs_mut().append_pair("state", state_val);
    }
    Redirect::to(redirect.as_str()).into_response()
}

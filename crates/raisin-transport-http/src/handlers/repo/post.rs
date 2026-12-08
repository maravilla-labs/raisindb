// SPDX-License-Identifier: BSL-1.1

//! POST request handlers for repository nodes.
//!
//! Handles creating new nodes, file uploads (multipart and inline),
//! command execution, and sign URL generation.
//! Upload logic is split into [`super::post_multipart`] and [`super::post_external`].

use axum::{
    body::{Body, Bytes},
    extract::{Extension, Json, Path, Query, State},
    http::{header, StatusCode},
};
use http_body_util::BodyExt;
use raisin_core::NodeService;
use raisin_models as models;
use raisin_models::auth::AuthContext;
use raisin_storage::{transactional::TransactionalStorage, Storage};

use crate::{
    error::ApiError,
    handlers::context::RequestContext,
    middleware::{RaisinContext, TenantInfo},
    state::AppState,
    types::{CommandBody, RepoQuery},
};

use super::assets::{
    parse_grant_command_from_path, parse_sign_command_from_path, GrantAssetRequest,
    SignAssetRequest,
};

/// Above this, a multipart upload is streamed to storage instead of being
/// collected into memory first (100MB).
///
/// Lowering this to 8MB looked like a free win — no 90MB package held whole in
/// RAM per concurrent upload — and instead moved every ordinary package onto a
/// path that had never carried one: the streaming handler omitted the required
/// `name` property, so a 92MB package was refused AFTER its entire body had
/// been stored. The two paths are not interchangeable; the streaming one is
/// also asynchronous, answering with a job id instead of the finished package.
///
/// So the threshold stays where the well-trodden path ends. Move it only with
/// evidence that the streaming path handles what is being moved onto it.
const BUFFER_THRESHOLD: u64 = 100 * 1024 * 1024;

/// POST handler for creating nodes at the root level.
#[axum::debug_handler]
pub async fn repo_post_root(
    State(state): State<AppState>,
    ctx: RequestContext,
    Json(json_body): Json<serde_json::Value>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let tenant_id = ctx.tenant_id().to_string();
    let repo = ctx.repo().to_string();
    let branch = ctx.branch().to_string();
    let ws = ctx.workspace().to_string();

    tracing::info!(
        "POST root: tenant={}, repo={}, branch={}, ws={}",
        tenant_id,
        repo,
        branch,
        ws
    );

    let nodes_svc = ctx.node_service(&state);

    // Check for commit metadata
    let commit_info: Option<crate::types::CommitInfo> = json_body
        .get("commit")
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    // Extract node data (try both root "node" field and direct properties)
    let mut node: models::nodes::Node = if let Some(node_val) = json_body.get("node") {
        serde_json::from_value(node_val.clone())?
    } else {
        // Assume entire body is the node (backward compatible)
        serde_json::from_value(json_body.clone())?
    };

    tracing::info!(
        "Node data: name={}, node_type={}",
        node.name,
        node.node_type
    );

    if let Some(mut commit) = commit_info {
        // Commit mode: Create node via transaction. Recorded under the caller;
        // another actor only for the system or an admin.
        commit.actor =
            crate::commit_actor::commit_actor(nodes_svc.auth_context(), Some(&commit.actor))?;
        node.created_by = Some(commit.actor.clone());
        node.updated_by = Some(commit.actor.clone());

        // Ensure node has required fields
        if node.id.is_empty() {
            node.id = nanoid::nanoid!();
        }
        if node.path.is_empty() {
            node.path = format!("/{}", node.name);
        }

        let node_id = node.id.clone();

        let mut tx = nodes_svc.transaction();
        tx.create(node);

        let revision = tx.commit(commit.message, commit.actor).await?;

        // Fetch the created node at the specific revision it was created at
        let created_node = nodes_svc.at_revision(revision).get(&node_id).await?;

        return Ok((
            StatusCode::CREATED,
            Json(serde_json::json!({
                "node": created_node,
                "revision": revision,
                "committed": true
            })),
        ));
    }

    // Direct mode: Add node without creating revision
    tracing::info!("Calling add_node with path='/'");
    let n = nodes_svc.add_node("/", node).await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::to_value(n).unwrap_or_default()),
    ))
}

/// POST handler for creating/uploading nodes at a specific path.
///
/// Supports:
/// - JSON node creation (with optional commit)
/// - Multipart file uploads (inline and external storage)
/// - Large file streaming (>100MB threshold)
/// - Command execution via raisin:cmd pattern
/// - Asset URL signing via raisin:sign pattern
pub async fn repo_post(
    State(state): State<AppState>,
    Extension(ctx): Extension<RaisinContext>,
    Extension(tenant_info): Extension<TenantInfo>,
    Path((repo, branch, ws, _node_path)): Path<(String, String, String, String)>,
    auth: Option<Extension<AuthContext>>,
    Query(q): Query<RepoQuery>,
    request: axum::http::Request<Body>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let tenant_id = tenant_info.tenant_id.as_str();

    // Check for raisin:sign command in the path
    if let Some(asset_path) = parse_sign_command_from_path(&ctx.cleaned_path) {
        let body_bytes = request
            .into_body()
            .collect()
            .await
            .map_err(|e| ApiError::validation_failed(format!("Failed to read body: {}", e)))?
            .to_bytes();

        let sign_request: SignAssetRequest = serde_json::from_slice(&body_bytes)
            .map_err(|e| ApiError::validation_failed(format!("Invalid JSON: {}", e)))?;

        let response = super::assets::sign_asset_url_internal(
            &state,
            &ctx,
            tenant_id,
            &repo,
            &branch,
            &ws,
            &asset_path,
            sign_request,
            auth.as_ref().map(|Extension(a)| a.clone()),
        )
        .await?;
        return Ok((StatusCode::OK, Json(serde_json::to_value(response.0)?)));
    }

    // Check for the raisin:grant command in the path. What precedes it is a
    // PREFIX, not one asset: the caller is asking for a single token covering
    // the subtree it is about to render.
    if let Some(prefix) = parse_grant_command_from_path(&ctx.cleaned_path) {
        let body_bytes = request
            .into_body()
            .collect()
            .await
            .map_err(|e| ApiError::validation_failed(format!("Failed to read body: {}", e)))?
            .to_bytes();

        // Every field is optional, so no body at all is a valid request for a
        // grant with the default lifetime.
        let grant_request: GrantAssetRequest = if body_bytes.is_empty() {
            GrantAssetRequest::default()
        } else {
            serde_json::from_slice(&body_bytes)
                .map_err(|e| ApiError::validation_failed(format!("Invalid JSON: {}", e)))?
        };

        let auth_context = auth.map(|Extension(ctx)| ctx);
        let response = super::assets::mint_asset_grant_internal(
            &state,
            auth_context.as_ref(),
            tenant_id,
            &repo,
            &branch,
            &ws,
            &prefix,
            grant_request,
        )
        .await?;
        return Ok((StatusCode::OK, Json(serde_json::to_value(response.0)?)));
    }

    let auth_context = auth.map(|Extension(ctx)| ctx);
    let nodes_svc =
        state.node_service_for_context(tenant_id, &repo, &branch, &ws, auth_context.clone());

    // Use cleaned_path from context (already has leading slash)
    let path = ctx.cleaned_path.clone();

    // Extract headers before consuming request
    let headers = request.headers().clone();
    let archetype_header = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    // Check content length for streaming decision
    let content_length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());

    let is_large_upload = content_length
        .map(|len| len > BUFFER_THRESHOLD)
        .unwrap_or(false);
    let is_multipart = archetype_header.contains("multipart/form-data");

    // For large multipart uploads, handle streaming directly without buffering
    if is_large_upload && is_multipart {
        return super::upload::handle_large_multipart_upload(
            state,
            ctx,
            repo,
            branch,
            ws,
            path.clone(),
            q,
            request,
            &archetype_header,
            auth_context,
            tenant_id,
        )
        .await;
    }

    // Collect body into bytes for small uploads and non-multipart requests
    let body = request.into_body();
    let bytes = body
        .collect()
        .await
        .map_err(|e| ApiError::validation_failed(format!("Failed to read request body: {}", e)))?
        .to_bytes();

    // Handle command execution from context (raisin:cmd marker)
    if ctx.is_command {
        let cmd_name = ctx.command_name.as_deref().unwrap_or("");
        let cmd_body: CommandBody = serde_json::from_slice(&bytes).map_err(|e| {
            tracing::error!("Failed to deserialize command body: {:?}", e);
            tracing::error!(
                "Command: {}, Body bytes: {}",
                cmd_name,
                String::from_utf8_lossy(&bytes)
            );
            ApiError::invalid_json(e.to_string())
        })?;
        return super::commands::repo_execute_command(
            &state,
            tenant_id,
            &repo,
            &branch,
            &ws,
            &ctx.cleaned_path,
            cmd_name,
            cmd_body,
            auth_context.clone(),
        )
        .await;
    }

    // Handle command execution from query parameter
    if let Some(cmd) = q.command.as_deref() {
        let cmd_body: CommandBody = serde_json::from_slice(&bytes).map_err(|e| {
            tracing::error!("Failed to deserialize command body (query param): {:?}", e);
            tracing::error!(
                "Command: {}, Body bytes: {}",
                cmd,
                String::from_utf8_lossy(&bytes)
            );
            ApiError::invalid_json(e.to_string())
        })?;
        return super::commands::repo_execute_command(
            &state,
            tenant_id,
            &repo,
            &branch,
            &ws,
            &path,
            cmd,
            cmd_body,
            auth_context,
        )
        .await;
    }

    if archetype_header.contains("multipart/form-data") {
        return super::post_multipart::handle_multipart_upload(
            &state,
            &nodes_svc,
            &ctx,
            &repo,
            &branch,
            &ws,
            &path,
            &q,
            &archetype_header,
            bytes,
            auth_context,
            tenant_id,
        )
        .await;
    }

    // Non-multipart: Parse JSON body (could be just node, or {node, commit})
    handle_json_post(
        &state,
        &nodes_svc,
        &path,
        &repo,
        &branch,
        &ws,
        bytes,
        auth_context,
        tenant_id,
        q.deep.unwrap_or(false),
    )
    .await
}

/// The ancestors of `parent_path` (itself included) that do not exist yet,
/// outermost first. Empty when the parent exists or is the workspace root.
///
/// Once one ancestor is missing every path below it is missing too, so the
/// walk stops reading at the first gap.
async fn missing_ancestors<S: Storage + TransactionalStorage + 'static>(
    nodes_svc: &NodeService<S>,
    parent_path: &str,
) -> Result<Vec<String>, ApiError> {
    let mut missing = Vec::new();
    let mut current = String::new();
    for segment in parent_path.split('/').filter(|s| !s.is_empty()) {
        current.push('/');
        current.push_str(segment);
        if !missing.is_empty() || nodes_svc.get_by_path(&current).await?.is_none() {
            missing.push(current.clone());
        }
    }
    Ok(missing)
}

/// Handle JSON POST for node creation.
///
/// The parent named by the URL must exist. Without that check the transaction
/// committed the child anyway, at a path no listing reaches (its parent does
/// not list it, because there is no parent) — an orphan. `?deep=true` is the
/// explicit way to ask for the missing ancestors: they are created as
/// `raisin:Folder` nodes in the SAME transaction as the child, so either the
/// whole chain lands or none of it does.
#[allow(clippy::too_many_arguments)]
async fn handle_json_post<S: Storage + TransactionalStorage + 'static>(
    _state: &AppState,
    nodes_svc: &NodeService<S>,
    path: &str,
    _repo: &str,
    _branch: &str,
    _ws: &str,
    bytes: Bytes,
    auth_context: Option<AuthContext>,
    tenant_id: &str,
    deep: bool,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let json_body: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| ApiError::invalid_json(e.to_string()))?;

    // Check for commit metadata, provide defaults if missing
    let commit_info: Option<crate::types::CommitInfo> = json_body
        .get("commit")
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    // Extract node data
    let mut node: models::nodes::Node = if let Some(node_val) = json_body.get("node") {
        serde_json::from_value(node_val.clone())?
    } else {
        serde_json::from_value(json_body.clone())?
    };

    let parent_path = path.trim_end_matches('/').to_string();

    tracing::info!(
        "POST child node: tenant={}, parent_path='{}', name='{}', type='{}'",
        tenant_id,
        parent_path,
        node.name,
        node.node_type
    );

    // ALWAYS use transaction mode (provide default commit info if not specified)
    let default_actor = auth_context
        .as_ref()
        .map(|ctx| ctx.actor_id())
        .unwrap_or_else(|| "system".to_string());
    let commit = commit_info.unwrap_or_else(|| crate::types::CommitInfo {
        message: format!("Create node: {}", node.name),
        actor: default_actor,
    });
    // Recorded under the caller; another actor only for the system or an admin.
    let mut commit = commit;
    commit.actor = crate::commit_actor::commit_actor(auth_context.as_ref(), Some(&commit.actor))?;

    node.created_by = Some(commit.actor.clone());
    node.updated_by = Some(commit.actor.clone());

    if node.id.is_empty() {
        node.id = nanoid::nanoid!();
    }
    if node.path.is_empty() {
        let clean_name = raisin_core::sanitize_name(&node.name)?;
        node.path = if parent_path.is_empty() || parent_path == "/" {
            format!("/{}", clean_name)
        } else {
            format!("{}/{}", parent_path, clean_name)
        };
    }

    let node_id = node.id.clone();

    let missing = missing_ancestors(nodes_svc, &parent_path).await?;
    if !missing.is_empty() && !deep {
        return Err(ApiError::node_not_found(&parent_path));
    }

    let mut tx = nodes_svc.transaction();
    for folder_path in missing {
        let name = folder_path
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_string();
        tx.create(models::nodes::Node {
            id: nanoid::nanoid!(),
            parent: models::nodes::Node::extract_parent_name_from_path(&folder_path),
            name,
            path: folder_path,
            node_type: "raisin:Folder".to_string(),
            created_by: Some(commit.actor.clone()),
            updated_by: Some(commit.actor.clone()),
            ..Default::default()
        });
    }
    tx.create(node);

    let revision = tx.commit(commit.message, commit.actor).await?;

    // Read back the created node (service already has the revision context)
    let created_node = nodes_svc.get(&node_id).await?;

    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "node": created_node,
            "revision": revision,
            "committed": true
        })),
    ))
}

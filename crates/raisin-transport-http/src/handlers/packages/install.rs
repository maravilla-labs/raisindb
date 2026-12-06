// SPDX-License-Identifier: BSL-1.1

//! Package install/uninstall handlers.
//!
//! Handles installing packages by creating background jobs,
//! uninstalling packages, and dry run previews.

use axum::{
    extract::{Extension, Path, State},
    Json,
};
use raisin_binary::BinaryStorage;
use raisin_models::auth::AuthContext;
use raisin_models::nodes::properties::value::PropertyValue;
use std::collections::HashMap;

#[cfg(feature = "storage-rocksdb")]
use raisin_storage::JobType;

use crate::{error::ApiError, middleware::TenantInfo, state::AppState};

use super::types::{
    ActionCounts, DryRunLogEntry, DryRunResponse, DryRunSummary, InstallMode, InstallQuery,
    InstallResponse,
};

/// Install a package (extract and apply node types, workspaces, content).
///
/// Creates a background job to process the installation asynchronously.
///
/// POST /api/repos/{repo}/packages/{name}/install
///
/// Delegates to [`install_package_impl`], which is also what the unified
/// command endpoint uses. This route used to carry its own copy of the lookup
/// and the already-installed guard, and the two drifted: this one ignored
/// `?mode=` entirely and returned early whenever `installed == true`, so a
/// `deploy --install` over an existing package was a silent no-op that never
/// examined a single content node. One implementation, one behaviour.
pub async fn install_package(
    State(state): State<AppState>,
    Path((repo, package_name)): Path<(String, String)>,
    axum::extract::Query(query): axum::extract::Query<InstallQuery>,
    Extension(tenant_info): Extension<TenantInfo>,
    auth: Option<Extension<AuthContext>>,
) -> Result<Json<InstallResponse>, ApiError> {
    let auth_context = Some(super::require_package_admin(
        auth.map(|Extension(ctx)| ctx),
    )?);
    let tenant_id = tenant_info.tenant_id.as_str();
    let branch = query.branch.as_deref().unwrap_or("main");

    install_package_impl(
        &state,
        tenant_id,
        &repo,
        branch,
        &package_name,
        query.mode,
        query.allow_retired_user_keys,
        auth_context,
    )
    .await
    .map(Json)
}

/// Uninstall a package (mark as not installed).
///
/// POST /api/repos/{repo}/packages/{name}/uninstall
pub async fn uninstall_package(
    State(state): State<AppState>,
    Path((repo, package_name)): Path<(String, String)>,
    axum::extract::Query(query): axum::extract::Query<InstallQuery>,
    Extension(tenant_info): Extension<TenantInfo>,
    auth: Option<Extension<AuthContext>>,
) -> Result<Json<InstallResponse>, ApiError> {
    let auth_context = Some(super::require_package_admin(
        auth.map(|Extension(ctx)| ctx),
    )?);
    let tenant_id = tenant_info.tenant_id.as_str();
    let branch = query.branch.as_deref().unwrap_or("main");
    let workspace = "packages";

    let node_service =
        state.node_service_for_context(tenant_id, &repo, branch, workspace, auth_context);

    let mut node = node_service
        .get_by_path(&format!("/{}", package_name))
        .await
        .map_err(|e| ApiError::storage_error(format!("Failed to get package node: {}", e)))?
        .ok_or_else(|| ApiError::not_found(format!("Package '{}' not found", package_name)))?;

    let version = node
        .properties
        .get("version")
        .and_then(|v| match v {
            PropertyValue::String(s) => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "unknown".to_string());

    node.properties
        .insert("installed".to_string(), PropertyValue::Boolean(false));
    node.properties.remove("installed_at");
    // Back to "uploaded": the package binary is still present, just not installed.
    node.properties.insert(
        "status".to_string(),
        PropertyValue::String("uploaded".to_string()),
    );
    node.properties.remove("error");

    node_service
        .upsert(node)
        .await
        .map_err(|e| ApiError::storage_error(format!("Failed to update package node: {}", e)))?;

    Ok(Json(InstallResponse {
        package_name,
        version,
        installed: false,
        installed_at: None,
        job_id: None,
    }))
}

/// Install a package via the unified command endpoint.
pub(super) async fn install_package_impl(
    state: &AppState,
    tenant_id: &str,
    repo: &str,
    branch: &str,
    package_path: &str,
    mode: InstallMode,
    allow_retired_user_keys: bool,
    auth_context: Option<AuthContext>,
) -> Result<InstallResponse, ApiError> {
    let workspace = "packages";
    // The override of the retired keys ledger is an administrator's
    // deliberate act; package installs already require one, this says so
    // where it matters and names the actor for the audit log.
    let override_actor = if allow_retired_user_keys {
        match auth_context.as_ref() {
            Some(a) if a.is_system || a.permissions().is_some_and(|p| p.is_system_admin) => {
                Some(a.actor_id())
            }
            _ => {
                return Err(ApiError::new(
                    axum::http::StatusCode::FORBIDDEN,
                    "FORBIDDEN",
                    "allow_retired_user_keys requires an administrator",
                ))
            }
        }
    } else {
        None
    };

    let node_service =
        state.node_service_for_context(tenant_id, repo, branch, workspace, auth_context);

    let node = node_service
        .get_by_path(&format!("/{}", package_path))
        .await
        .map_err(|e| ApiError::storage_error(format!("Failed to get package node: {}", e)))?
        .ok_or_else(|| ApiError::not_found(format!("Package '{}' not found", package_path)))?;

    let package_name = node.name.clone();

    // An installed package makes a skip-mode request a no-op, unless its
    // last install failed: a failed `post_install` hook keeps `installed:
    // true` with `status: failed`, and this request is how its hooks run
    // again.
    let skip_is_noop = raisin_core::package_registration::skip_install_is_noop(&node);

    let version = node
        .properties
        .get("version")
        .and_then(|v| match v {
            PropertyValue::String(s) => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "unknown".to_string());

    if skip_is_noop && mode == InstallMode::Skip {
        let installed_at = node.properties.get("installed_at").and_then(|v| match v {
            PropertyValue::String(s) => Some(s.clone()),
            PropertyValue::Date(dt) => Some(dt.to_string()),
            _ => None,
        });

        return Ok(InstallResponse {
            package_name,
            version,
            installed: true,
            installed_at,
            job_id: None,
        });
    }

    let resource = node
        .properties
        .get("resource")
        .ok_or_else(|| ApiError::validation_failed("Package has no resource"))?;

    let resource_obj = match resource {
        PropertyValue::Object(obj) => obj,
        _ => {
            return Err(ApiError::validation_failed(
                "Resource is not a valid object",
            ))
        }
    };

    let resource_key = resource_obj
        .get("key")
        .and_then(|v| match v {
            PropertyValue::String(s) => Some(s.clone()),
            _ => None,
        })
        .ok_or_else(|| ApiError::validation_failed("Resource has no key"))?;

    create_install_job(
        state,
        tenant_id,
        repo,
        branch,
        workspace,
        &package_name,
        &version,
        &node.id,
        &resource_key,
        Some(mode),
        override_actor,
    )
    .await
    .map(|Json(resp)| resp)
}

/// Dry run implementation - simulates installation without making changes.
pub(super) async fn dry_run_impl(
    state: &AppState,
    tenant_id: &str,
    repo: &str,
    branch: &str,
    package_path: &str,
    mode: InstallMode,
    auth_context: Option<AuthContext>,
) -> Result<DryRunResponse, ApiError> {
    let workspace = "packages";

    let node_service =
        state.node_service_for_context(tenant_id, repo, branch, workspace, auth_context.clone());

    let node = node_service
        .get_by_path(&format!("/{}", package_path))
        .await
        .map_err(|e| ApiError::storage_error(format!("Failed to get package node: {}", e)))?
        .ok_or_else(|| ApiError::not_found(format!("Package '{}' not found", package_path)))?;

    let package_name = node.name.clone();
    let version = node
        .properties
        .get("version")
        .and_then(|v| match v {
            PropertyValue::String(s) => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "unknown".to_string());

    let resource = node
        .properties
        .get("resource")
        .ok_or_else(|| ApiError::validation_failed("Package has no resource"))?;

    let resource_obj = match resource {
        PropertyValue::Object(obj) => obj,
        _ => {
            return Err(ApiError::validation_failed(
                "Resource is not a valid object",
            ))
        }
    };

    let resource_key = resource_obj
        .get("key")
        .and_then(|v| match v {
            PropertyValue::String(s) => Some(s.clone()),
            _ => None,
        })
        .ok_or_else(|| ApiError::validation_failed("Resource has no key"))?;
    // The key is node content: one outside this tenant is no archive.
    if !raisin_core::readable_blob_key(tenant_id, &resource_key, "package_dry_run") {
        return Err(ApiError::validation_failed("Resource has no key"));
    }

    let zip_data = state.bin.get(&resource_key).await.map_err(|e| {
        ApiError::storage_error(format!("Failed to retrieve package binary: {}", e))
    })?;

    #[cfg(feature = "storage-rocksdb")]
    {
        use raisin_binary::BinaryStorage;
        use raisin_rocksdb::{PackageInstallHandler, PackageInstallMode};
        use std::sync::Arc;

        let rocksdb = state
            .rocksdb_storage
            .as_ref()
            .ok_or_else(|| ApiError::storage_error("RocksDB storage not available"))?;

        let handler_mode = match mode {
            InstallMode::Skip => PackageInstallMode::Skip,
            InstallMode::Overwrite => PackageInstallMode::Overwrite,
            InstallMode::Sync => PackageInstallMode::Sync,
        };

        let handler =
            PackageInstallHandler::new(Arc::clone(rocksdb), rocksdb.job_registry().clone());

        let dry_run_result = handler
            .dry_run(tenant_id, repo, branch, &zip_data, handler_mode)
            .await
            .map_err(|e| ApiError::storage_error(format!("Dry run failed: {}", e)))?;

        let logs: Vec<DryRunLogEntry> = dry_run_result
            .logs
            .into_iter()
            .map(|log| DryRunLogEntry {
                level: log.level,
                category: log.category,
                path: log.path,
                message: log.message,
                action: log.action,
                policy: log.policy,
            })
            .collect();

        let summary = DryRunSummary {
            node_types: ActionCounts {
                create: dry_run_result.summary.node_types.create,
                update: dry_run_result.summary.node_types.update,
                skip: dry_run_result.summary.node_types.skip,
            },
            archetypes: ActionCounts {
                create: dry_run_result.summary.archetypes.create,
                update: dry_run_result.summary.archetypes.update,
                skip: dry_run_result.summary.archetypes.skip,
            },
            element_types: ActionCounts {
                create: dry_run_result.summary.element_types.create,
                update: dry_run_result.summary.element_types.update,
                skip: dry_run_result.summary.element_types.skip,
            },
            workspaces: ActionCounts {
                create: dry_run_result.summary.workspaces.create,
                update: dry_run_result.summary.workspaces.update,
                skip: dry_run_result.summary.workspaces.skip,
            },
            content_nodes: ActionCounts {
                create: dry_run_result.summary.content_nodes.create,
                update: dry_run_result.summary.content_nodes.update,
                skip: dry_run_result.summary.content_nodes.skip,
            },
            binary_files: ActionCounts {
                create: dry_run_result.summary.binary_files.create,
                update: dry_run_result.summary.binary_files.update,
                skip: dry_run_result.summary.binary_files.skip,
            },
            package_assets: ActionCounts {
                create: dry_run_result.summary.package_assets.create,
                update: dry_run_result.summary.package_assets.update,
                skip: dry_run_result.summary.package_assets.skip,
            },
        };

        Ok(DryRunResponse {
            package_name,
            package_version: version,
            mode,
            logs,
            summary,
        })
    }

    #[cfg(not(feature = "storage-rocksdb"))]
    {
        Err(ApiError::storage_error("Dry run requires RocksDB backend"))
    }
}

/// Create a background job for package installation.
async fn create_install_job(
    state: &AppState,
    tenant_id: &str,
    repo: &str,
    branch: &str,
    workspace: &str,
    package_name: &str,
    version: &str,
    node_id: &str,
    resource_key: &str,
    install_mode: Option<InstallMode>,
    retired_keys_override_actor: Option<String>,
) -> Result<Json<InstallResponse>, ApiError> {
    #[cfg(feature = "storage-rocksdb")]
    {
        let rocksdb = state.rocksdb_storage.as_ref().ok_or_else(|| {
            ApiError::storage_error("RocksDB storage not available for job system")
        })?;

        let job_registry = rocksdb.job_registry();
        let job_data_store = rocksdb.job_data_store();

        let job_type = JobType::PackageInstall {
            package_name: package_name.to_string(),
            package_version: version.to_string(),
            package_node_id: node_id.to_string(),
        };

        let mut metadata = HashMap::new();
        metadata.insert("resource_key".to_string(), serde_json::json!(resource_key));
        metadata.insert("package_name".to_string(), serde_json::json!(package_name));
        if let Some(mode) = install_mode {
            metadata.insert("install_mode".to_string(), serde_json::json!(mode));
        }
        if let Some(actor) = retired_keys_override_actor {
            metadata.insert(
                "allow_retired_user_keys".to_string(),
                serde_json::json!(true),
            );
            metadata.insert(
                "retired_keys_override_actor".to_string(),
                serde_json::json!(actor),
            );
        }

        let job_context = raisin_storage::jobs::JobContext {
            tenant_id: tenant_id.to_string(),
            repo_id: repo.to_string(),
            branch: branch.to_string(),
            workspace_id: workspace.to_string(),
            revision: raisin_hlc::HLC::now(),
            metadata,
        };

        // Store job context BEFORE registering so dispatch can never
        // observe the job without its context.
        let job_id = raisin_storage::jobs::JobId::new();
        job_data_store
            .put(&job_id, &job_context)
            .map_err(|e| ApiError::storage_error(format!("Failed to store job context: {}", e)))?;

        job_registry
            .register_job_with_id(
                job_id.clone(),
                job_type,
                tenant_id.to_string(),
                None,
                None,
                None,
            )
            .await
            .map_err(|e| {
                ApiError::storage_error(format!("Failed to register install job: {}", e))
            })?;

        tracing::info!(
            job_id = %job_id,
            package = %package_name,
            version = %version,
            "Created package installation job"
        );

        Ok(Json(InstallResponse {
            package_name: package_name.to_string(),
            version: version.to_string(),
            installed: false,
            installed_at: None,
            job_id: Some(job_id.to_string()),
        }))
    }

    #[cfg(not(feature = "storage-rocksdb"))]
    {
        Err(ApiError::storage_error(
            "Package installation requires RocksDB backend with job system",
        ))
    }
}

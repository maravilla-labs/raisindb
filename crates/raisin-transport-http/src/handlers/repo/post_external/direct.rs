// SPDX-License-Identifier: BSL-1.1

//! Direct-mode external upload: upsert without creating a revision.

use axum::{extract::Json, http::StatusCode};
use raisin_core::NodeService;
use raisin_models as models;
use raisin_storage::{transactional::TransactionalStorage, Storage};

use crate::{error::ApiError, state::AppState};

/// Direct-mode external upload: upsert without creating a revision.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_external_upload_direct<S: Storage + TransactionalStorage + 'static>(
    state: &AppState,
    nodes_svc: &NodeService<S>,
    path: &str,
    ws: &str,
    param_node_type: &str,
    stored: &raisin_binary::StoredObject,
    param_prop_path: &str,
    resource_value: raisin_models::nodes::properties::PropertyValue,
    property_updates: serde_json::Map<String, serde_json::Value>,
    extra_properties: &std::collections::HashMap<
        String,
        raisin_models::nodes::properties::PropertyValue,
    >,
    node_id_override: &Option<String>,
    node_name_override: &Option<String>,
    file_name: Option<&str>,
    tenant_id: &str,
    repo: &str,
    branch: &str,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let asset_name = node_name_override.clone().unwrap_or_else(|| {
        file_name
            .or_else(|| path.rsplit('/').next())
            .unwrap_or("asset")
            .to_string()
    });

    // Build the effective path
    let effective_path = if param_node_type == "raisin:Package" {
        if let Some(ref name) = node_name_override {
            let parent = path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
            if parent.is_empty() {
                format!("/{}", name)
            } else {
                format!("{}/{}", parent, name)
            }
        } else {
            path.to_string()
        }
    } else {
        path.to_string()
    };

    // Check if node exists at the upload path
    let existing_node = nodes_svc
        .get_by_path(&effective_path)
        .await
        .map_err(ApiError::from)?;

    let created_node_id = if let Some(mut node) = existing_node {
        // The `.rap` this upload replaces. Every deploy uploads a fresh blob,
        // and the previous one used to stay on disk for good — on a local dev
        // database, 223 superseded packages were 3.4 GB of the 4.9 GB upload
        // directory. Only once its install has finished: an install still
        // pending reads the blob its job was queued with.
        let replaced_package_blob = replaced_package_blob(
            &node,
            param_node_type,
            param_prop_path,
            &stored.key,
            tenant_id,
        );

        let mut updated_props = node.properties.clone();
        updated_props.insert(param_prop_path.to_string(), resource_value);
        for (k, v) in extra_properties.clone() {
            updated_props.insert(k, v);
        }

        if param_node_type == "raisin:Package" {
            updated_props.insert(
                "upload_state".to_string(),
                raisin_models::nodes::properties::PropertyValue::String("updated".to_string()),
            );
            updated_props.insert(
                "installed".to_string(),
                raisin_models::nodes::properties::PropertyValue::Boolean(false),
            );

            if node.path != effective_path {
                tracing::info!(
                    node_path = %node.path,
                    expected_path = %effective_path,
                    "Updating legacy package (keeping existing path)"
                );
            }
        }

        let node_id = node.id.clone();
        node.properties = updated_props;
        nodes_svc.update_node(node).await?;
        if let Some(old_key) = replaced_package_blob {
            use raisin_binary::BinaryStorage;
            match state.bin.delete(&old_key).await {
                Ok(()) => {
                    tracing::info!(key = %old_key, "Deleted the package blob this upload replaced")
                }
                Err(e) => tracing::warn!(
                    key = %old_key,
                    error = %e,
                    "Could not delete the replaced package blob (history GC will retry)"
                ),
            }
        }
        node_id
    } else {
        let mut props = extra_properties.clone();
        if !props.contains_key("title") {
            props.insert(
                "title".to_string(),
                raisin_models::nodes::properties::PropertyValue::String(asset_name.clone()),
            );
        }
        props.insert(param_prop_path.to_string(), resource_value);

        let node_id = node_id_override
            .clone()
            .unwrap_or_else(|| nanoid::nanoid!());

        let node = models::nodes::Node {
            id: node_id.clone(),
            name: asset_name.clone(),
            path: effective_path.clone(),
            node_type: param_node_type.to_string(),
            archetype: None,
            properties: props,
            children: vec![],
            order_key: String::new(),
            has_children: None,
            parent: None,
            version: 1,
            created_at: None,
            updated_at: None,
            published_at: None,
            published_by: None,
            updated_by: None,
            created_by: None,
            translations: None,
            tenant_id: None,
            workspace: Some(ws.to_string()),
            owner_id: None,
            relations: Vec::new(),
        };
        nodes_svc.create(node).await?;
        node_id
    };

    // Enqueue PackageProcess job for raisin:Package uploads
    #[cfg(feature = "storage-rocksdb")]
    if param_node_type == "raisin:Package" {
        super::jobs::enqueue_package_process_job(
            state,
            &created_node_id,
            stored,
            ws,
            tenant_id,
            repo,
            branch,
        )
        .await;
    }

    let response = if node_id_override.is_some() {
        serde_json::json!({
            "storedKey": stored.key,
            "url": stored.url,
            "node_id": node_id_override
        })
    } else {
        serde_json::json!({"storedKey": stored.key, "url": stored.url})
    };

    Ok((StatusCode::OK, Json(response)))
}

/// The `.rap` an upload over an installed package replaces, if it may be
/// deleted.
///
/// Every deploy uploads a fresh blob, and the previous one used to stay on
/// disk for good (on a local dev database, 223 superseded packages were
/// 3.4 GB of the 4.9 GB upload directory). Only once its install has
/// finished: an install still pending reads the blob its job was queued with.
/// The old key is node content and could name another tenant's file, so it is
/// deleted only when it is under this tenant's prefix
/// ([`raisin_core::deletable_blob_key`]).
fn replaced_package_blob(
    node: &models::nodes::Node,
    node_type: &str,
    prop_path: &str,
    new_key: &str,
    tenant_id: &str,
) -> Option<String> {
    if node_type != "raisin:Package"
        || !matches!(
            node.properties.get("installed"),
            Some(raisin_models::nodes::properties::PropertyValue::Boolean(
                true
            ))
        )
    {
        return None;
    }
    node.properties
        .get(prop_path)
        .and_then(super::resource::stored_key_of)
        .filter(|old| old != new_key)
        .filter(|old| raisin_core::deletable_blob_key(tenant_id, old, "package_upload_replace"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use raisin_models::nodes::properties::PropertyValue;

    fn installed_package(old_key: &str) -> models::nodes::Node {
        let mut node = models::nodes::Node::default();
        node.properties
            .insert("installed".to_string(), PropertyValue::Boolean(true));
        let mut resource = std::collections::HashMap::new();
        resource.insert(
            "key".to_string(),
            PropertyValue::String(old_key.to_string()),
        );
        node.properties
            .insert("resource".to_string(), PropertyValue::Object(resource));
        node
    }

    fn replaced(old_key: &str) -> Option<String> {
        replaced_package_blob(
            &installed_package(old_key),
            "raisin:Package",
            "resource",
            "acme/2026/02/03/new.rap",
            "acme",
        )
    }

    #[test]
    fn only_the_tenants_own_replaced_archive_is_deleted() {
        assert_eq!(
            replaced("acme/2026/01/02/old.rap").as_deref(),
            Some("acme/2026/01/02/old.rap")
        );
        // A node naming another tenant's (or an unprefixed) blob deletes nothing.
        assert_eq!(replaced("other/2026/01/02/old.rap"), None);
        assert_eq!(replaced("2026/01/02/old.rap"), None);
        // The same key, or a package not yet installed, deletes nothing.
        assert_eq!(replaced("acme/2026/02/03/new.rap"), None);
        let mut pending = installed_package("acme/2026/01/02/old.rap");
        pending
            .properties
            .insert("installed".to_string(), PropertyValue::Boolean(false));
        assert_eq!(
            replaced_package_blob(&pending, "raisin:Package", "resource", "x", "acme"),
            None
        );
    }
}

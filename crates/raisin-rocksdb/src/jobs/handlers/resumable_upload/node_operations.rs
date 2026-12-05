//! Node creation and update operations for resumable uploads.
//!
//! Handles creating or updating nodes with uploaded file resources,
//! including property mapping and user metadata merging.

use raisin_error::Result;
use raisin_models::auth::AuthContext;
use raisin_models::nodes::properties::value::{PropertyValue, Resource};
use raisin_models::nodes::Node;
use raisin_storage::jobs::JobContext;
use raisin_storage::transactional::TransactionalStorage;
use raisin_storage::upload_sessions::UploadSession;
use raisin_storage::Storage;
use std::collections::HashMap;

use super::handler::ResumableUploadHandler;

impl<S: Storage + TransactionalStorage> ResumableUploadHandler<S> {
    /// Create or update node with the uploaded file
    pub(super) async fn create_or_update_node(
        &self,
        session: &UploadSession,
        stored: &raisin_binary::StoredObject,
        context: &JobContext,
        commit_message: &Option<String>,
        commit_actor: &Option<String>,
    ) -> Result<String> {
        // Begin transaction with system auth context
        let tx = self.storage.begin_context().await?;
        tx.set_tenant_repo(&context.tenant_id, &context.repo_id)?;
        tx.set_branch(&context.branch)?;
        tx.set_actor(commit_actor.as_deref().unwrap_or("upload-handler"))?;
        tx.set_auth_context(AuthContext::system())?;
        tx.set_message(
            commit_message
                .as_deref()
                .unwrap_or("Complete resumable upload"),
        )?;

        let workspace = &session.workspace;

        // Build Resource property
        let resource = build_resource(session, stored);

        // Check if node already exists at this path
        let existing_node = tx.get_node_by_path(workspace, &session.path).await?;

        let node_id = if let Some(mut node) = existing_node {
            // Update existing node
            tracing::debug!(
                node_id = %node.id,
                path = %session.path,
                "Updating existing node with uploaded file"
            );

            apply_file_properties(&mut node.properties, session, stored, &resource);
            merge_user_metadata(&mut node.properties, &session.metadata);

            tx.upsert_node(workspace, &node).await?;
            tx.commit().await?;

            node.id.clone()
        } else {
            // Create new node
            let node_name = session
                .path
                .rsplit('/')
                .next()
                .unwrap_or(&session.filename)
                .to_string();

            tracing::debug!(
                path = %session.path,
                node_name = %node_name,
                node_type = %session.node_type,
                "Creating new node for uploaded file"
            );

            let mut properties = HashMap::new();
            properties.insert(
                "title".to_string(),
                PropertyValue::String(node_name.clone()),
            );
            apply_file_properties(&mut properties, session, stored, &resource);
            merge_user_metadata(&mut properties, &session.metadata);

            let node = Node {
                id: nanoid::nanoid!(),
                node_type: session.node_type.clone(),
                name: node_name,
                path: session.path.clone(),
                workspace: Some(workspace.clone()),
                parent: None, // Will be set by upsert_deep_node
                properties,
                ..Default::default()
            };

            tx.upsert_deep_node(workspace, &node, "raisin:Folder")
                .await?;
            tx.commit().await?;

            node.id.clone()
        };

        Ok(node_id)
    }
}

/// Build a Resource property value from session and stored object metadata
fn build_resource(session: &UploadSession, stored: &raisin_binary::StoredObject) -> Resource {
    let mut resource_metadata = HashMap::new();
    resource_metadata.insert(
        "storage_key".to_string(),
        PropertyValue::String(stored.key.clone()),
    );

    Resource {
        uuid: nanoid::nanoid!(),
        name: stored.name.clone(),
        size: Some(stored.size),
        // The session's type was normalised when it was created; read it the
        // same strict way again, so a session from anywhere else cannot store
        // a type the serving path would read differently.
        mime_type: session
            .content_type
            .as_deref()
            .and_then(raisin_core::normalize_content_type),
        url: Some(stored.url.clone()),
        metadata: Some(resource_metadata),
        is_loaded: Some(true),
        is_external: Some(false),
        created_at: stored.created_at.into(),
        updated_at: stored.updated_at.into(),
    }
}

/// Apply file-related properties to a node's property map
fn apply_file_properties(
    properties: &mut HashMap<String, PropertyValue>,
    session: &UploadSession,
    stored: &raisin_binary::StoredObject,
    resource: &Resource,
) {
    properties.insert(
        "file".to_string(),
        PropertyValue::Resource(resource.clone()),
    );
    properties.insert(
        "file_type".to_string(),
        PropertyValue::String(raisin_core::content_type_or_octet_stream(
            session.content_type.as_deref(),
        )),
    );
    properties.insert("file_size".to_string(), PropertyValue::Integer(stored.size));
}

/// The properties that describe the stored file. The upload writes them, and
/// an uploader's metadata never does.
const FILE_PROPERTIES: [&str; 3] = ["file", "file_type", "file_size"];

/// Merge user-provided metadata into node properties.
///
/// The metadata comes from the uploader, so it may only carry plain values:
/// a string, a number or a boolean, each stored as exactly that. It used to
/// go through the PropertyValue deserializer, which turns an object shaped
/// like a Resource or a Reference into one, so any key could point the node
/// at another blob (any storage key) or another node; objects, arrays and
/// nulls are now dropped. [`FILE_PROPERTIES`] are skipped too: the upload
/// set them from the bytes that were actually stored.
fn merge_user_metadata(
    properties: &mut HashMap<String, PropertyValue>,
    metadata: &serde_json::Value,
) {
    let serde_json::Value::Object(user_meta) = metadata else {
        return;
    };
    for (key, value) in user_meta {
        if FILE_PROPERTIES.contains(&key.as_str()) {
            continue;
        }
        if let Some(prop_value) = scalar_metadata(value) {
            properties.insert(key.clone(), prop_value);
        }
    }
}

/// A plain metadata value as the property it names, or `None` for anything
/// that is not a string, a number or a boolean.
fn scalar_metadata(value: &serde_json::Value) -> Option<PropertyValue> {
    match value {
        serde_json::Value::String(s) => Some(PropertyValue::String(s.clone())),
        serde_json::Value::Bool(b) => Some(PropertyValue::Boolean(*b)),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(i) => Some(PropertyValue::Integer(i)),
            None => n.as_f64().map(PropertyValue::Float),
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stored_file() -> HashMap<String, PropertyValue> {
        let mut props = HashMap::new();
        props.insert(
            "file_type".to_string(),
            PropertyValue::String("image/png".to_string()),
        );
        props.insert("file_size".to_string(), PropertyValue::Integer(1234));
        props.insert(
            "file".to_string(),
            PropertyValue::String("the stored resource".to_string()),
        );
        props
    }

    #[test]
    fn metadata_cannot_change_the_file_properties() {
        let mut props = stored_file();
        merge_user_metadata(
            &mut props,
            &json!({
                "file": { "raisin:ref": "elsewhere" },
                "file_type": "text/html",
                "file_size": 1,
                "title": "Holiday",
            }),
        );
        assert_eq!(props, {
            let mut want = stored_file();
            want.insert(
                "title".to_string(),
                PropertyValue::String("Holiday".to_string()),
            );
            want
        });
    }

    #[test]
    fn metadata_can_carry_no_resource_reference_or_structure() {
        let mut props = stored_file();
        merge_user_metadata(
            &mut props,
            &json!({
                "poster": {
                    "uuid": "x",
                    "name": "other.png",
                    "metadata": { "storage_key": "other-tenant/blob" },
                },
                "link": { "raisin:ref": "/elsewhere", "raisin:workspace": "people" },
                "tags": ["a", "b"],
                "nothing": null,
                "count": 3,
                "ratio": 0.5,
                "public": true,
                "taken": "2026-12-05T10:00:00Z",
            }),
        );
        for dropped in ["poster", "link", "tags", "nothing"] {
            assert!(!props.contains_key(dropped), "{dropped} was merged");
        }
        assert_eq!(props.get("count"), Some(&PropertyValue::Integer(3)));
        assert_eq!(props.get("ratio"), Some(&PropertyValue::Float(0.5)));
        assert_eq!(props.get("public"), Some(&PropertyValue::Boolean(true)));
        // A date-looking string stays a string: nothing is guessed.
        assert_eq!(
            props.get("taken"),
            Some(&PropertyValue::String("2026-12-05T10:00:00Z".to_string()))
        );
    }

    #[test]
    fn no_metadata_changes_nothing() {
        let mut props = stored_file();
        merge_user_metadata(&mut props, &serde_json::Value::Null);
        merge_user_metadata(&mut props, &json!(["not", "an", "object"]));
        assert_eq!(props, stored_file());
    }
}

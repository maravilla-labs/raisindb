// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file at the root of this repository.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

//! Node operation callbacks for function execution.
//!
//! These callbacks implement the `raisin.nodes.*` API available to JavaScript functions.
//! All operations are routed through SQL execution to ensure consistent transaction handling
//! with auto-commit behavior matching `raisin-sql-execution`.

use std::sync::Arc;

use raisin_binary::BinaryStorage;
use raisin_models::auth::AuthContext;
use raisin_models::nodes::properties::PropertyValue;
use raisin_models::nodes::Node;
use raisin_storage::transactional::TransactionalStorage;
use raisin_storage::Storage;
use raisin_storage::StorageScope;
use serde_json::Value;

use super::query_context::QueryContext;
use super::sql_generator;
use crate::api::{
    NodeApplyChildOrderCallback, NodeCreateCallback, NodeDeleteCallback, NodeGetByIdCallback,
    NodeGetCallback, NodeGetChildrenCallback, NodeHistoryCallback, NodeMoveCallback,
    NodeMoveChildRelativeCallback, NodeQueryCallback, NodeReorderChildCallback, NodeUpdateCallback,
    NodeUpdatePropertyCallback,
};
use raisin_storage::NodeRepository;

// ============================================================================
// READ OPERATIONS
// ============================================================================

/// Create node_get callback: `raisin.nodes.get(workspace, path)`
///
/// Uses SQL SELECT to retrieve node, ensuring consistent RLS and transaction handling.
pub fn create_node_get<S, B>(query_ctx: Arc<QueryContext<S, B>>) -> NodeGetCallback
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    Arc::new(move |workspace: String, path: String| {
        let ctx = query_ctx.clone();

        Box::pin(async move {
            let stmt = sql_generator::generate_select_by_path(&workspace, &path);
            let rows = ctx.execute_query(&stmt).await?;

            // Return first row or None
            Ok(rows.into_iter().next())
        })
    })
}

/// Create node_get_by_id callback: `raisin.nodes.getById(workspace, id)`
///
/// Uses SQL SELECT to retrieve node by ID.
pub fn create_node_get_by_id<S, B>(query_ctx: Arc<QueryContext<S, B>>) -> NodeGetByIdCallback
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    Arc::new(move |workspace: String, id: String| {
        let ctx = query_ctx.clone();

        Box::pin(async move {
            let stmt = sql_generator::generate_select_by_id(&workspace, &id);
            let rows = ctx.execute_query(&stmt).await?;

            // Return first row or None
            Ok(rows.into_iter().next())
        })
    })
}

/// Create node_history callback: `raisin.nodes.history(workspace, nodeId, limit)`
///
/// Returns the node's MVCC revision history (newest first). Unlike the other
/// read callbacks this does not route through SQL (there is no SQL surface for
/// revision history); it calls the storage `get_node_history` primitive
/// directly. Functions run server-side with a system/granted auth context, so
/// no per-row RLS filtering is applied here.
pub fn create_node_history<S, B>(query_ctx: Arc<QueryContext<S, B>>) -> NodeHistoryCallback
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    Arc::new(
        move |workspace: String, node_id: String, limit: Option<u32>| {
            let ctx = query_ctx.clone();

            Box::pin(async move {
                use raisin_storage::NodeRepository;
                let scope =
                    StorageScope::new(&ctx.tenant_id, &ctx.repo_id, &ctx.branch, &workspace);
                let entries = ctx
                    .deps
                    .storage
                    .nodes()
                    .get_node_history(scope, &node_id, limit.map(|l| l as usize))
                    .await?;
                entries
                    .into_iter()
                    .map(|e| {
                        serde_json::to_value(e).map_err(|err| {
                            raisin_error::Error::Internal(format!(
                                "Failed to serialize revision entry: {}",
                                err
                            ))
                        })
                    })
                    .collect()
            })
        },
    )
}

/// Create node_get_children callback: `raisin.nodes.getChildren(workspace, parentPath, limit)`
///
/// Uses SQL SELECT to retrieve child nodes.
pub fn create_node_get_children<S, B>(query_ctx: Arc<QueryContext<S, B>>) -> NodeGetChildrenCallback
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    Arc::new(
        move |workspace: String, parent_path: String, limit: Option<u32>| {
            let ctx = query_ctx.clone();

            Box::pin(async move {
                let stmt = sql_generator::generate_select_children(&workspace, &parent_path, limit);
                ctx.execute_query(&stmt).await
            })
        },
    )
}

/// Create node_query callback: `raisin.nodes.query(workspace, query)`
///
/// Takes a small declarative FILTER OBJECT and runs it as a parameterised
/// SELECT through the same `QueryContext` every other node callback uses, so it
/// inherits row-level security, the transaction and the tenant scope. See
/// [`sql_generator::generate_node_query`] for the recognised keys.
///
/// This returned `Node query not yet implemented` for every call while being
/// declared in `raisin.d.ts`, so the binding type-checked and then failed at
/// runtime. Anything the filter object cannot express is still
/// `raisin.sql.query()`.
pub fn create_node_query<S, B>(query_ctx: Arc<QueryContext<S, B>>) -> NodeQueryCallback
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    Arc::new(move |workspace: String, query: Value| {
        let ctx = query_ctx.clone();

        Box::pin(async move {
            let stmt = sql_generator::generate_node_query(&workspace, &query)?;
            ctx.execute_query(&stmt).await
        })
    })
}

// ============================================================================
// WRITE OPERATIONS
// ============================================================================

/// Create node_create callback: `raisin.nodes.create(workspace, parentPath, data)`
///
/// Creates a new node using SQL INSERT. The operation goes through QueryEngine
/// with auto-commit, ensuring consistent transaction behavior.
///
/// The `data` object should contain: name, node_type (or type), and properties.
pub fn create_node_create<S, B>(query_ctx: Arc<QueryContext<S, B>>) -> NodeCreateCallback
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    Arc::new(move |workspace: String, parent_path: String, data: Value| {
        let ctx = query_ctx.clone();

        Box::pin(async move {
            // Parse node data from JSON
            let node = parse_node_create_data(&parent_path, data)?;

            tracing::debug!(
                workspace = %workspace,
                path = %node.path,
                node_type = %node.node_type,
                archetype = ?node.archetype,
                "Creating node via SQL INSERT"
            );

            // Generate and execute INSERT.
            //
            // The archetype is a COLUMN, so it has to travel in the INSERT
            // itself — not in a follow-up UPDATE. Writing the archetype column
            // EVICTS the row from every property index, and only a later write
            // that CHANGES an indexed property puts it back; an INSERT followed
            // by an archetype UPDATE would therefore leave a brand-new node
            // un-indexed with nothing to repair it.
            let stmt = match node.archetype.as_deref() {
                Some(archetype) => generate_insert_with_archetype(&workspace, &node, archetype),
                None => sql_generator::generate_insert(&workspace, &node),
            };
            ctx.execute_statement(&stmt).await?;

            // Return created node as JSON
            Ok(serde_json::to_value(node).unwrap_or_default())
        })
    })
}

/// Create node_update callback: `raisin.nodes.update(workspace, path, data)`
///
/// Updates an existing node's properties using SQL UPDATE.
/// Goes through QueryEngine with auto-commit.
pub fn create_node_update<S, B>(query_ctx: Arc<QueryContext<S, B>>) -> NodeUpdateCallback
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    Arc::new(move |workspace: String, path: String, data: Value| {
        let ctx = query_ctx.clone();

        Box::pin(async move {
            // First, get the existing node to apply updates
            let get_stmt = sql_generator::generate_select_by_path(&workspace, &path);
            let rows = ctx.execute_query(&get_stmt).await?;

            let existing_node = rows.into_iter().next().ok_or_else(|| {
                raisin_error::Error::NotFound(format!("Node not found: {}", path))
            })?;

            // What the row says the archetype is RIGHT NOW, read from the raw
            // row rather than from the parsed node: the column may arrive
            // qualified (`<workspace>.archetype`) depending on how the star
            // projection names it, and a prior value mistaken for absent would
            // make every update write the column again.
            let stored_archetype = row_archetype(&existing_node, &workspace);

            let mut node: Node = serde_json::from_value(existing_node).map_err(|e| {
                raisin_error::Error::Internal(format!("Failed to parse node: {}", e))
            })?;
            node.archetype = stored_archetype.clone();

            apply_node_updates(&mut node, data)?;

            tracing::debug!(
                workspace = %workspace,
                path = %path,
                "Updating node via SQL UPDATE"
            );

            // The archetype is a COLUMN, and WRITING IT EVICTS THE ROW FROM
            // EVERY PROPERTY INDEX — re-stating the archetype it already had is
            // enough to do it, and only a later write that CHANGES an indexed
            // property puts the row back. So: write it ONLY when it actually
            // DIFFERS, and write it BEFORE the properties, so the property
            // UPDATE that follows re-indexes the row.
            if node.archetype != stored_archetype {
                if let Some(archetype) = node.archetype.as_deref() {
                    tracing::debug!(
                        workspace = %workspace,
                        path = %path,
                        from = ?stored_archetype,
                        to = %archetype,
                        "Archetype differs — writing the column before the properties"
                    );
                    let stmt = generate_update_archetype(&workspace, &path, archetype);
                    ctx.execute_statement(&stmt).await?;
                }
            }

            // Caveat worth knowing: an archetype-only update (no `properties`
            // in `data`) still issues the properties UPDATE below, but with
            // UNCHANGED values — and it is a write that CHANGES an indexed
            // property that restores a row evicted by the archetype write. So
            // set the archetype together with whatever property change belongs
            // with it whenever you can.

            // Generate and execute UPDATE
            let stmt =
                sql_generator::generate_update_properties(&workspace, &path, &node.properties);
            ctx.execute_statement(&stmt).await?;

            Ok(serde_json::to_value(node).unwrap_or_default())
        })
    })
}

/// Create node_delete callback: `raisin.nodes.delete(workspace, path)`
///
/// Deletes a node and all its descendants using SQL DELETE.
/// Goes through QueryEngine with auto-commit.
pub fn create_node_delete<S, B>(query_ctx: Arc<QueryContext<S, B>>) -> NodeDeleteCallback
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    Arc::new(move |workspace: String, path: String| {
        let ctx = query_ctx.clone();

        Box::pin(async move {
            tracing::debug!(
                workspace = %workspace,
                path = %path,
                "Deleting node via SQL DELETE"
            );

            // Use cascade delete to handle children
            let stmt = sql_generator::generate_delete_cascade(&workspace, &path);
            ctx.execute_statement(&stmt).await?;

            Ok(())
        })
    })
}

/// Create node_update_property callback: `raisin.nodes.updateProperty(workspace, nodePath, propertyPath, value)`
///
/// Updates a single property using SQL UPDATE with JSON merge.
/// Goes through QueryEngine with auto-commit.
pub fn create_node_update_property<S, B>(
    query_ctx: Arc<QueryContext<S, B>>,
) -> NodeUpdatePropertyCallback
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    Arc::new(
        move |workspace: String, node_path: String, property_path: String, value: Value| {
            let ctx = query_ctx.clone();

            Box::pin(async move {
                // Convert JSON value to PropertyValue
                let prop_value = PropertyValue::from_json(&value);

                tracing::debug!(
                    workspace = %workspace,
                    node_path = %node_path,
                    property_path = %property_path,
                    "Updating property via SQL UPDATE"
                );

                // Generate and execute UPDATE
                let stmt = sql_generator::generate_update_single_property(
                    &workspace,
                    &node_path,
                    &property_path,
                    &prop_value,
                );
                ctx.execute_statement(&stmt).await?;

                Ok(())
            })
        },
    )
}

/// Create node_move callback: `raisin.nodes.move(workspace, nodePath, newParentPath)`
///
/// Moves a node to a new parent using SQL MOVE statement.
/// The node's name stays the same; only the parent path changes.
pub fn create_node_move<S, B>(query_ctx: Arc<QueryContext<S, B>>) -> NodeMoveCallback
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    Arc::new(
        move |workspace: String, node_path: String, new_parent_path: String| {
            let ctx = query_ctx.clone();

            Box::pin(async move {
                // Extract node name from current path
                let node_name = node_path.split('/').next_back().ok_or_else(|| {
                    raisin_error::Error::Validation("Invalid node path".to_string())
                })?;

                // Build new path
                let new_path = if new_parent_path == "/" {
                    format!("/{}", node_name)
                } else {
                    format!("{}/{}", new_parent_path, node_name)
                };

                tracing::debug!(
                    workspace = %workspace,
                    old_path = %node_path,
                    new_path = %new_path,
                    "Moving node via SQL MOVE"
                );

                // Generate and execute MOVE
                let stmt = sql_generator::generate_move(&workspace, &node_path, &new_path);
                ctx.execute_statement(&stmt).await?;

                // Fetch the moved node to return it
                let get_stmt = sql_generator::generate_select_by_path(&workspace, &new_path);
                let rows = ctx.execute_query(&get_stmt).await?;

                let moved_node = rows.into_iter().next().ok_or_else(|| {
                    raisin_error::Error::Internal(format!(
                        "Failed to retrieve moved node at: {}",
                        new_path
                    ))
                })?;

                Ok(moved_node)
            })
        },
    )
}

/// Create node_apply_child_order callback.
///
/// Reorders a parent's children on the current (context) branch to match their
/// order on `source_branch`. Goes directly through the storage NodeRepository
/// (not SQL) because order lives in the ordered-children index, not in columns.
pub fn create_node_apply_child_order<S, B>(
    query_ctx: Arc<QueryContext<S, B>>,
) -> NodeApplyChildOrderCallback
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    Arc::new(
        move |workspace: String,
              parent_path: String,
              source_branch: String,
              target_branch: String| {
            let ctx = query_ctx.clone();
            Box::pin(async move {
                raisin_storage::apply_child_order_from_branch(
                    ctx.deps.storage.nodes(),
                    &ctx.tenant_id,
                    &ctx.repo_id,
                    &target_branch,
                    &source_branch,
                    &workspace,
                    &parent_path,
                    None,
                )
                .await
            })
        },
    )
}

/// Who to attribute a function-initiated write to.
///
/// A HUMAN first: a function called on behalf of a signed-in user is that
/// user's write, and their id is what every other surface expects.
///
/// Failing that, the AGENT MARKER — `agent:/agents/triage-bot`,
/// `flow:/flows/publish-approval`, `trigger:/triggers/on-order-created` — which
/// is the namespaced identity of the non-human principal that initiated this
/// execution (`auth::agent_identity`). Without this the marker reached the
/// audit log and the replicated operation while the NODE recorded `"system"`,
/// so a page an automation had just rewritten could not say what had touched
/// it: every agent, every flow and every trigger in the tenant collapsed into
/// one anonymous word, and no UI could show the work an agent did.
///
/// `None` only for a genuinely unattributed context, which storage still
/// renders as `"system"`.
fn function_actor<S, B>(ctx: &QueryContext<S, B>) -> Option<String>
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    let auth = ctx.auth_context.as_ref()?;
    auth.user_id.clone().or_else(|| {
        auth.agent
            .as_deref()
            .map(str::trim)
            .filter(|marker| !marker.is_empty())
            .map(str::to_string)
    })
}

/// Moves a child to a 0-based position among its siblings.
///
/// Like `apply_child_order`, this goes straight through the storage
/// NodeRepository rather than SQL: editorial order lives in the ordered-children
/// index, not in a column.
pub fn create_node_reorder_child<S, B>(
    query_ctx: Arc<QueryContext<S, B>>,
) -> NodeReorderChildCallback
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    Arc::new(
        move |workspace: String, parent_path: String, child_name: String, position: u32| {
            let ctx = query_ctx.clone();
            Box::pin(async move {
                ctx.deps
                    .storage
                    .nodes()
                    .reorder_child(
                        raisin_storage::StorageScope::new(
                            &ctx.tenant_id,
                            &ctx.repo_id,
                            &ctx.branch,
                            &workspace,
                        ),
                        &parent_path,
                        &child_name,
                        position as usize,
                        Some("Reorder child (function)"),
                        function_actor(&ctx).as_deref(),
                    )
                    .await
            })
        },
    )
}

/// Moves a child immediately before or after a named sibling.
pub fn create_node_move_child_relative<S, B>(
    query_ctx: Arc<QueryContext<S, B>>,
) -> NodeMoveChildRelativeCallback
where
    S: Storage + TransactionalStorage + 'static,
    B: BinaryStorage + 'static,
{
    Arc::new(
        move |workspace: String,
              parent_path: String,
              child_name: String,
              reference_child_name: String,
              before: bool| {
            let ctx = query_ctx.clone();
            Box::pin(async move {
                let scope = raisin_storage::StorageScope::new(
                    &ctx.tenant_id,
                    &ctx.repo_id,
                    &ctx.branch,
                    &workspace,
                );
                let nodes = ctx.deps.storage.nodes();
                if before {
                    nodes
                        .move_child_before(
                            scope,
                            &parent_path,
                            &child_name,
                            &reference_child_name,
                            Some("Move child before sibling (function)"),
                            function_actor(&ctx).as_deref(),
                        )
                        .await
                } else {
                    nodes
                        .move_child_after(
                            scope,
                            &parent_path,
                            &child_name,
                            &reference_child_name,
                            Some("Move child after sibling (function)"),
                            function_actor(&ctx).as_deref(),
                        )
                        .await
                }
            })
        },
    )
}

// ============================================================================
// LEGACY FUNCTION SIGNATURES (for backward compatibility during transition)
// ============================================================================

/// Create node_get callback using direct storage access (legacy).
///
/// This is kept for backward compatibility. New code should use the QueryContext version.
#[deprecated(note = "Use the QueryContext-based version instead")]
pub fn create_node_get_legacy<S>(
    storage: Arc<S>,
    tenant_id: String,
    repo_id: String,
    branch: String,
    auth_context: Option<AuthContext>,
) -> NodeGetCallback
where
    S: Storage + 'static,
{
    use raisin_storage::NodeRepository;

    Arc::new(move |workspace: String, path: String| {
        let storage = storage.clone();
        let tenant = tenant_id.clone();
        let repo = repo_id.clone();
        let branch = branch.clone();
        let _auth = auth_context.clone();

        Box::pin(async move {
            let node = storage
                .nodes()
                .get_by_path(
                    StorageScope::new(&tenant, &repo, &branch, &workspace),
                    &path,
                    None,
                )
                .await?;
            Ok(node.map(|n| serde_json::to_value(n).unwrap_or_default()))
        })
    })
}

// ============================================================================
// HELPER FUNCTIONS
// ============================================================================

/// A node NAME is one path segment: not empty, no `/`, not `.` or `..`. A name with a slash or a dot segment would land
/// the node somewhere else than under the parent the caller named (and the caller's checks on that parent), so it is
/// refused rather than normalised.
pub fn validate_node_name(name: &str) -> raisin_error::Result<()> {
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return Err(raisin_error::Error::Validation(format!(
            "invalid node name `{name}`: a name is one path segment (no `/`, not `.` or `..`)"
        )));
    }
    Ok(())
}

/// Parse node creation data from JSON.
pub fn parse_node_create_data(parent_path: &str, data: Value) -> raisin_error::Result<Node> {
    let name = data
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| raisin_error::Error::Validation("Missing 'name' field".to_string()))?;
    validate_node_name(name)?;

    let node_type = data
        .get("node_type")
        .or_else(|| data.get("type"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            raisin_error::Error::Validation("Missing 'node_type' or 'type' field".to_string())
        })?;

    let path = if parent_path == "/" {
        format!("/{}", name)
    } else {
        format!("{}/{}", parent_path, name)
    };

    let mut node = Node {
        id: uuid::Uuid::new_v4().to_string(),
        name: name.to_string(),
        path,
        node_type: node_type.to_string(),
        // The archetype is what makes a created node openable in an editor
        // (`isRecord = !!node.archetype`). It used to be dropped here, so a node
        // a server function created could never be edited by a person.
        archetype: parse_archetype(&data),
        created_at: Some(chrono::Utc::now()),
        ..Default::default()
    };

    // Parse properties if provided
    if let Some(props) = data.get("properties").and_then(|v| v.as_object()) {
        for (key, value) in props {
            node.properties
                .insert(key.clone(), PropertyValue::from_json(value));
        }
    }

    Ok(node)
}

/// Apply updates from JSON data to an existing node.
pub fn apply_node_updates(node: &mut Node, data: Value) -> raisin_error::Result<()> {
    // Update properties if provided
    if let Some(props) = data.get("properties").and_then(|v| v.as_object()) {
        for (key, value) in props {
            node.properties
                .insert(key.clone(), PropertyValue::from_json(value));
        }
    }

    // Update the archetype ONLY WHEN IT DIFFERS from what the node already
    // carries. The archetype is a COLUMN, not a property, and writing it EVICTS
    // THE ROW FROM EVERY PROPERTY INDEX — re-stating the value it already had is
    // enough — so an unconditional set turns any idempotent upsert into
    // something that silently un-indexes its own data. An absent or blank
    // `archetype` in `data` leaves the stored one alone; it never clears it and
    // never becomes `Some("")`.
    if let Some(archetype) = parse_archetype(&data) {
        if node.archetype.as_deref() != Some(archetype.as_str()) {
            node.archetype = Some(archetype);
        }
    }

    // Update timestamp
    node.updated_at = Some(chrono::Utc::now());

    Ok(())
}

/// Read the optional `archetype` a function passed in its node data.
///
/// The archetype is a COLUMN on the node, never a property — code that looks for
/// `properties.archetype` sees `undefined` for ever. Absence stays ABSENCE: a
/// missing key, a non-string value, or a blank/whitespace string all yield
/// `None` rather than `Some(String::new())`, because an empty archetype would
/// still read as "this is a record" downstream while naming no template.
fn parse_archetype(data: &Value) -> Option<String> {
    data.get("archetype")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Read the archetype a stored row currently carries.
///
/// A row from `SELECT *` may name the column plainly (`archetype`) or qualified
/// with the workspace (`<workspace>.archetype`), so both are tried. Returning
/// `None` for a blank value keeps "stored" and "requested" comparable on the
/// same terms as [`parse_archetype`].
fn row_archetype(row: &Value, workspace: &str) -> Option<String> {
    let qualified = format!("{}.archetype", workspace);
    row.get("archetype")
        .or_else(|| row.get(qualified.as_str()))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Generate an INSERT that carries the archetype column as well.
///
/// ```sql
/// INSERT INTO workspace (id, path, node_type, archetype, properties)
/// VALUES ($1, $2, $3, $4, $5::JSONB)
/// ```
///
/// `sql_generator::generate_insert` lists only `id, path, node_type, properties`,
/// so the archetype form is built here — but its PARAMETERS come from that same
/// generator, so the `PropertyValue` -> JSON conversion (private to that module)
/// cannot drift between the two forms. `archetype` is a reserved column of a
/// workspace INSERT (see `raisin-sql-execution`'s `dml_executor::node_helpers`),
/// so it lands as the column and is not folded into properties.
fn generate_insert_with_archetype(
    workspace: &str,
    node: &Node,
    archetype: &str,
) -> sql_generator::SqlStatement {
    let base = sql_generator::generate_insert(workspace, node);
    let mut params = base.params;

    // (id, path, node_type, properties) — the archetype goes in front of the
    // properties parameter. If that shape ever changes, say so and fall back to
    // the plain INSERT rather than mis-order the parameters.
    if params.len() != 4 {
        tracing::error!(
            param_count = params.len(),
            "generate_insert changed shape; archetype NOT written on INSERT"
        );
        return sql_generator::SqlStatement {
            sql: base.sql,
            params,
        };
    }
    params.insert(3, Value::String(archetype.to_string()));

    sql_generator::SqlStatement {
        sql: format!(
            "INSERT INTO {} (id, path, node_type, archetype, properties) VALUES ($1, $2, $3, $4, $5::JSONB)",
            escape_workspace_identifier(workspace)
        ),
        params,
    }
}

/// Generate an UPDATE that sets ONLY the archetype column.
///
/// ```sql
/// UPDATE workspace SET archetype = $1 WHERE path = $2
/// ```
///
/// Only ever issued when the archetype actually differs, and always before the
/// properties UPDATE, because this write evicts the row from every property
/// index and the property write that follows is what puts it back.
fn generate_update_archetype(
    workspace: &str,
    path: &str,
    archetype: &str,
) -> sql_generator::SqlStatement {
    sql_generator::SqlStatement {
        sql: format!(
            "UPDATE {} SET archetype = $1 WHERE path = $2",
            escape_workspace_identifier(workspace)
        ),
        params: vec![
            Value::String(archetype.to_string()),
            Value::String(path.to_string()),
        ],
    }
}

/// Quote a workspace identifier unless it is plainly safe.
///
/// A local twin of `sql_generator`'s private `escape_identifier`; it exists only
/// because that one is not visible here. Keep the two in step.
fn escape_workspace_identifier(name: &str) -> String {
    if name
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
    {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn create_reads_the_archetype_from_the_data() {
        let node = parse_node_create_data(
            "/automations",
            json!({
                "name": "correct-homepage-title",
                "node_type": "studio:Automation",
                "archetype": "studio:AutomationPage",
                "properties": { "title": "Correct the homepage title" }
            }),
        )
        .expect("node parses");

        assert_eq!(node.archetype.as_deref(), Some("studio:AutomationPage"));
        assert_eq!(node.path, "/automations/correct-homepage-title");
    }

    #[test]
    fn an_absent_or_blank_archetype_stays_absent() {
        for data in [
            json!({ "name": "n", "node_type": "studio:Automation" }),
            json!({ "name": "n", "node_type": "studio:Automation", "archetype": "" }),
            json!({ "name": "n", "node_type": "studio:Automation", "archetype": "   " }),
            json!({ "name": "n", "node_type": "studio:Automation", "archetype": null }),
            json!({ "name": "n", "node_type": "studio:Automation", "archetype": 7 }),
        ] {
            let node = parse_node_create_data("/", data).expect("node parses");
            assert_eq!(
                node.archetype, None,
                "blank archetype must not become Some(\"\")"
            );
        }
    }

    #[test]
    fn an_update_sets_the_archetype_only_when_it_differs() {
        let mut node = Node {
            name: "n".to_string(),
            node_type: "studio:Automation".to_string(),
            archetype: Some("studio:AutomationPage".to_string()),
            ..Default::default()
        };

        // Re-stating the same value is not a change — the caller must be able to
        // see that and skip the write that would evict the row from every
        // property index.
        let before = node.archetype.clone();
        apply_node_updates(&mut node, json!({ "archetype": "studio:AutomationPage" })).unwrap();
        assert_eq!(node.archetype, before);

        // A genuinely different value lands.
        apply_node_updates(&mut node, json!({ "archetype": "studio:OtherPage" })).unwrap();
        assert_eq!(node.archetype.as_deref(), Some("studio:OtherPage"));

        // No archetype in the data leaves the stored one alone — it never clears.
        apply_node_updates(&mut node, json!({ "properties": { "x": 1 } })).unwrap();
        assert_eq!(node.archetype.as_deref(), Some("studio:OtherPage"));
    }

    #[test]
    fn the_stored_archetype_is_read_qualified_or_plain() {
        assert_eq!(
            row_archetype(&json!({ "archetype": "a" }), "studio").as_deref(),
            Some("a")
        );
        assert_eq!(
            row_archetype(&json!({ "studio.archetype": "a" }), "studio").as_deref(),
            Some("a")
        );
        assert_eq!(row_archetype(&json!({ "path": "/x" }), "studio"), None);
        assert_eq!(row_archetype(&json!({ "archetype": "" }), "studio"), None);
    }

    #[test]
    fn the_archetype_travels_in_the_insert_itself() {
        let node = parse_node_create_data(
            "/",
            json!({
                "name": "n",
                "node_type": "studio:Automation",
                "archetype": "studio:AutomationPage"
            }),
        )
        .unwrap();

        let stmt = generate_insert_with_archetype("studio", &node, "studio:AutomationPage");
        assert!(stmt
            .sql
            .contains("(id, path, node_type, archetype, properties)"));
        assert_eq!(stmt.params.len(), 5);
        assert_eq!(
            stmt.params[3],
            Value::String("studio:AutomationPage".to_string())
        );
    }
}

#[cfg(test)]
mod node_name_tests {
    use super::*;

    #[test]
    fn a_name_is_one_path_segment() {
        for bad in ["", "a/b", "/a", "a/", ".", "..", "../x"] {
            assert!(validate_node_name(bad).is_err(), "{bad:?} must be refused");
            assert!(
                parse_node_create_data(
                    "/e/qa",
                    serde_json::json!({ "name": bad, "node_type": "x:Y" })
                )
                .is_err(),
                "{bad:?}"
            );
        }
        for ok in ["q1", "so-2026-0001", "a.b", "..a", "l010"] {
            assert!(validate_node_name(ok).is_ok(), "{ok:?}");
        }
        let n = parse_node_create_data(
            "/e/qa",
            serde_json::json!({ "name": "q1", "node_type": "x:Y" }),
        )
        .unwrap();
        assert_eq!(n.path, "/e/qa/q1");
    }
}

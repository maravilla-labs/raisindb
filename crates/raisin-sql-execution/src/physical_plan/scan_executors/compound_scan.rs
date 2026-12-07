// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! Compound index scan executor.
//!
//! Scans a compound (multi-column) index for efficient ORDER BY + filter queries.
//! Allows queries like:
//! `WHERE node_type = 'Article' AND category = 'news' ORDER BY created_at DESC LIMIT 10`
//! to execute in O(LIMIT) time by using a prefix scan.

use super::batch_fetch::{chunk_len, fetch_nodes, per_locale};
use super::helpers::{get_locales_to_use, resolve_node_for_locale};
use super::index_recheck::still_readable;
use super::node_to_row::{node_to_row, node_to_row_owned};
use super::{SCAN_COUNT_CEILING, SCAN_TIME_LIMIT, TIME_CHECK_INTERVAL};
use crate::physical_plan::eval::eval_expr;
use crate::physical_plan::executor::{ExecutionContext, ExecutionError, RowStream};
use crate::physical_plan::operators::PhysicalPlan;
use async_stream::try_stream;
use raisin_core::services::rls_filter;
use raisin_error::Error;
use raisin_models::nodes::properties::schema::CompoundColumnType;
use raisin_models::permissions::PermissionScope;
use raisin_storage::{
    BranchScope, CompoundColumnValue, CompoundIndexRepository, Storage, StorageScope,
};
use std::time::Instant;

/// Encode one matched equality value into the same `CompoundColumnValue` the
/// index WRITER produced for that column.
///
/// The writer resolves a node's value through
/// `extract_compound_column_value` and encodes per declared `column_type`; the
/// planner, by contrast, only ever has the value as a string literal from the
/// WHERE clause. This is the one place those two representations are
/// reconciled, so it must stay in step with
/// `raisin-rocksdb/src/keys/index_keys.rs::build_compound_key`.
///
/// A value that cannot be parsed as its declared type falls back to `String`.
/// That yields a prefix which matches nothing, which is the correct outcome —
/// `WHERE quantity = 'abc'` on an Integer column has no rows — and it is what
/// the writer does too (a type mismatch there drops the node from the index).
fn encode_equality_value(
    prop_name: &str,
    value: &str,
    column_type: &CompoundColumnType,
) -> CompoundColumnValue {
    match column_type {
        // The writers' text encoding: a date-like string is its canonical date.
        CompoundColumnType::String => CompoundColumnValue::text(value),
        CompoundColumnType::Integer => match value.parse::<i64>() {
            Ok(i) => CompoundColumnValue::Integer(i),
            Err(_) => {
                tracing::warn!(
                    "CompoundIndexScan: column '{}' is declared Integer but the predicate value '{}' is not an integer; \
                     the scan prefix cannot match",
                    prop_name,
                    value
                );
                CompoundColumnValue::String(value.to_string())
            }
        },
        CompoundColumnType::Boolean => match value.parse::<bool>() {
            Ok(b) => CompoundColumnValue::Boolean(b),
            Err(_) => {
                tracing::warn!(
                    "CompoundIndexScan: column '{}' is declared Boolean but the predicate value '{}' is not a boolean; \
                     the scan prefix cannot match",
                    prop_name,
                    value
                );
                CompoundColumnValue::String(value.to_string())
            }
        },
        // The writer mints a Timestamp column from `__created_at` /
        // `__updated_at` or from a property holding an instant, and encodes
        // it DESCENDING
        // (`TimestampDesc`) — see `extract_compound_column_value`. Mirror that
        // exactly; an equality predicate on a timestamp is unusual but must
        // still address the bytes that were written.
        CompoundColumnType::Timestamp => match value.parse::<i64>().ok().or_else(|| {
            // A property-backed column is predicated with an instant, not
            // microseconds: the writer's key is `TimestampDesc(micros)` of it.
            chrono::DateTime::parse_from_rfc3339(value)
                .ok()
                .map(|dt| dt.timestamp_micros())
        }) {
            Some(ts) => CompoundColumnValue::TimestampDesc(ts),
            None => {
                tracing::warn!(
                    "CompoundIndexScan: column '{}' is declared Timestamp but the predicate value '{}' is neither \
                     microseconds-since-epoch nor an RFC3339 instant; the scan prefix cannot match",
                    prop_name,
                    value
                );
                CompoundColumnValue::String(value.to_string())
            }
        },
    }
}

/// Whether every node the index read yields becomes a row (so a read cut at
/// a multiple of the LIMIT cannot come back short): no residual filter, no
/// row-level security, and no locale other than the default (a translation
/// can hide a node).
fn index_read_is_exact<S: Storage>(
    filter: &Option<raisin_sql::analyzer::TypedExpr>,
    ctx: &ExecutionContext<S>,
    locales: &[String],
) -> bool {
    filter.is_none()
        && ctx.auth_context.is_none()
        && (ctx.repository_config.is_none()
            || locales
                .iter()
                .all(|locale| locale.as_str() == ctx.default_language.as_ref()))
}

/// Execute a compound index scan.
///
/// Scans a compound (multi-column) index for efficient ORDER BY + filter queries.
/// The compound index pre-sorts data by equality columns followed by a sort column.
pub async fn execute_compound_index_scan<S: Storage + 'static>(
    plan: &PhysicalPlan,
    ctx: &ExecutionContext<S>,
) -> Result<RowStream, ExecutionError> {
    let (
        tenant_id,
        repo_id,
        branch,
        workspace,
        table,
        alias,
        index_name,
        equality_columns,
        _pre_sorted,
        ascending,
        projection,
        filter,
        limit,
    ) = match plan {
        PhysicalPlan::CompoundIndexScan {
            tenant_id,
            repo_id,
            branch,
            workspace,
            table,
            alias,
            index_name,
            equality_columns,
            pre_sorted,
            ascending,
            projection,
            filter,
            limit,
            ..
        } => (
            tenant_id.clone(),
            repo_id.clone(),
            branch.clone(),
            workspace.clone(),
            table.clone(),
            alias.clone(),
            index_name.clone(),
            equality_columns.clone(),
            *pre_sorted,
            *ascending,
            projection.clone(),
            filter.clone(),
            *limit,
        ),
        _ => {
            return Err(Error::Validation(
                "Invalid plan for compound index scan".to_string(),
            ))
        }
    };

    let storage = ctx.storage.clone();
    let ctx_clone = ctx.clone();

    tracing::debug!(
        "   CompoundIndexScan: index='{}', equality_cols={:?}, ascending={}, workspace='{}', branch='{}', limit={:?}",
        index_name, equality_columns, ascending, workspace, branch, limit
    );

    Ok(Box::pin(try_stream! {
        let qualifier = alias.clone().unwrap_or_else(|| table.clone());
        let locales_to_use = get_locales_to_use(&ctx_clone);

        // Encode each equality value the way the WRITER encoded it. The writer
        // (`keys/index_keys.rs::build_compound_key`) switches on the declared
        // `column_type`: only `String` goes in as UTF-8, everything else as
        // big-endian bytes. Encoding everything as `String` here built a prefix
        // that could never match a non-String column, so the scan returned
        // nothing while the planner had already dropped the predicate from the
        // residual filter — silently missing rows, not a slow path.
        let compound_values: Vec<CompoundColumnValue> = equality_columns
            .iter()
            .map(|(prop_name, value, column_type)| {
                encode_equality_value(prop_name, value, column_type)
            })
            .collect();

        tracing::debug!(
            "   Scanning compound index '{}' with {} equality columns...",
            index_name, compound_values.len()
        );

        // The statement's revision: the index is read AS OF it (each
        // `(tuple, node)` decided by its newest entry at or below), and every
        // chunk's node read below uses the same one.
        let scan_revision = ctx_clone.statement_snapshot().await?;

        // The index read may be cut short only when nothing after it can drop
        // a row: no residual filter, no RLS, no locale that can hide a node.
        // Otherwise a cut read returns a SHORT page with no error — a keyset
        // cursor past the cut (`created_at < $cursor`) reads entries that all
        // fail the filter and ends pagination early. The read itself is one
        // equality group either way (`scan_compound_index` collects the group
        // before it truncates); the rows are fetched in chunks below and stop
        // at `limit`.
        let scan_limit = if index_read_is_exact(&filter, &ctx_clone, &locales_to_use) {
            limit.map(|l| l.saturating_mul(10).max(100))
        } else {
            None
        };
        let scan_results = storage
            .compound_index()
            .scan_compound_index(
                StorageScope::new(&tenant_id, &repo_id, &branch, &workspace),
                // `false` = both keyspaces (draft AND published), which is what
                // a SQL scan wants: a node is indexed under exactly one tag, so
                // asking for only one silently drops the other half. Passing
                // `true` would restrict to published-only, which no SQL surface
                // currently asks for.
                &index_name, &compound_values, false, ascending, scan_limit,
                Some(&scan_revision),
            )
            .await?;

        tracing::debug!(
            "   CompoundIndexScan returned {} node IDs from index",
            scan_results.len()
        );

        let mut emitted = 0;
        let mut safety_scanned = 0usize;
        let start_time = Instant::now();

        let ids: Vec<String> = scan_results.into_iter().map(|entry| entry.node_id).collect();
        let mut cursor = 0;
        let mut previous = 0;

        while cursor < ids.len() {
            if let Some(lim) = limit {
                if emitted >= lim { break; }
            }
            let chunk = &ids[cursor..(cursor + chunk_len(limit, emitted, previous)).min(ids.len())];
            cursor += chunk.len();
            previous = chunk.len();

            for _ in chunk {
                safety_scanned += 1;
                if safety_scanned > SCAN_COUNT_CEILING {
                    tracing::warn!("CompoundIndexScan count limit reached: {} nodes checked", safety_scanned);
                    Err(super::scan_count_budget_exceeded(safety_scanned, start_time.elapsed()))?;
                }
                if safety_scanned % TIME_CHECK_INTERVAL == 0 && start_time.elapsed() > SCAN_TIME_LIMIT {
                    tracing::warn!("CompoundIndexScan time limit reached: {:?} elapsed, {} nodes checked",
                                   start_time.elapsed(), safety_scanned);
                    Err(super::scan_time_budget_exceeded(safety_scanned, start_time.elapsed()))?;
                }
            }

            let nodes = fetch_nodes(
                &ctx_clone,
                BranchScope::new(&tenant_id, &repo_id, &branch),
                &workspace,
                chunk,
                &scan_revision,
            )
            .await?;

            for node in nodes.into_iter().flatten() {
                if let Some(lim) = limit {
                    if emitted >= lim { break; }
                }
                if node.path == "/" { continue; }

                let node = if let Some(ref auth) = ctx_clone.auth_context {
                    let scope = PermissionScope::new(&workspace, &branch);
                    let filtered = match crate::physical_plan::scan_executors::helpers::rls_filter_node_graph(&*storage, node, auth, &scope, &tenant_id, &repo_id, &branch, ctx_clone.max_revision.as_ref()).await {
                        Some(n) => n,
                        None => continue,
                    };
                    // The planner dropped every equality this index matched
                    // from the residual filter, so nothing above re-checks it.
                    // On the caller's row a property the grant hides is absent
                    // and such an equality is not true: the index must not
                    // answer it either (no existence oracle on a hidden field).
                    if !equality_columns.iter().all(|(prop, _, _)| still_readable(&filtered, prop)) {
                        continue;
                    }
                    filtered
                } else {
                    node
                };

                for (locale, node) in per_locale(node, &locales_to_use) {
                    let translated_node = match resolve_node_for_locale(node, &ctx_clone, locale).await? {
                        Some(n) => n,
                        None => continue,
                    };

                    // Apply remaining filter if present
                    if let Some(ref filter_expr) = filter {
                        let row = node_to_row(&translated_node, &qualifier, &workspace, &None, &ctx_clone, locale, None,).await?;
                        match eval_expr(filter_expr, &row) {
                            Ok(raisin_sql::analyzer::Literal::Boolean(true)) => {
                                // Filter passed
                            }
                            Ok(raisin_sql::analyzer::Literal::Boolean(false)) => continue,
                            Ok(_) => continue,
                            Err(e) => {
                                tracing::warn!("Filter evaluation error: {:?}", e);
                                continue;
                            }
                        }
                    }

                    let row = node_to_row_owned(translated_node, &qualifier, &workspace, &projection, &ctx_clone, locale, None,).await?;

                    yield row;
                    emitted += 1;

                    if let Some(lim) = limit {
                        if emitted >= lim { break; }
                    }
                }
            }
        }

        tracing::debug!(
            "   CompoundIndexScan completed: {} rows emitted",
            emitted
        );
    }))
}

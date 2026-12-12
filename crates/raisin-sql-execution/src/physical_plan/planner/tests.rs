use super::*;
use raisin_sql::logical_plan::{FilterPredicate, TableSchema};
use std::sync::Arc;

#[test]
fn test_planner_table_scan_no_filter() {
    let planner = PhysicalPlanner::new();
    let schema = Arc::new(TableSchema {
        table_name: "nodes".to_string(),
        columns: vec![],
    });

    let logical = LogicalPlan::Scan {
        table: "nodes".to_string(),
        alias: None,
        schema,
        filter: None,
        projection: None,
        workspace: None,
        max_revision: None,
        branch_override: None,
        locales: vec![],
    };

    let physical = planner.plan(&logical).unwrap();
    assert!(matches!(physical, PhysicalPlan::TableScan { .. }));
}

#[test]
fn test_planner_filter() {
    let planner = PhysicalPlanner::new();
    let schema = Arc::new(TableSchema {
        table_name: "nodes".to_string(),
        columns: vec![],
    });

    let scan = LogicalPlan::Scan {
        table: "nodes".to_string(),
        alias: None,
        schema,
        filter: None,
        projection: None,
        workspace: None,
        max_revision: None,
        branch_override: None,
        locales: vec![],
    };

    let filter = LogicalPlan::Filter {
        input: Box::new(scan),
        predicate: FilterPredicate::from_expr(TypedExpr::literal(Literal::Boolean(true))),
    };

    let physical = planner.plan(&filter).unwrap();
    // The planner optimizes Filter + Scan into a single TableScan with filter pushdown
    assert!(matches!(physical, PhysicalPlan::TableScan { .. }));
}

#[test]
fn test_planner_project() {
    let planner = PhysicalPlanner::new();
    let schema = Arc::new(TableSchema {
        table_name: "nodes".to_string(),
        columns: vec![],
    });

    let scan = LogicalPlan::Scan {
        table: "nodes".to_string(),
        alias: None,
        schema,
        filter: None,
        projection: None,
        workspace: None,
        max_revision: None,
        branch_override: None,
        locales: vec![],
    };

    let project = LogicalPlan::Project {
        input: Box::new(scan),
        exprs: vec![ProjectionExpr {
            expr: TypedExpr::column("nodes".to_string(), "id".to_string(), DataType::Text),
            alias: "id".to_string(),
        }],
    };

    let physical = planner.plan(&project).unwrap();
    assert!(matches!(physical, PhysicalPlan::Project { .. }));
}

#[test]
fn test_planner_property_order_scan() {
    use raisin_sql::analyzer::Expr;

    let planner = PhysicalPlanner::new();
    let schema = Arc::new(TableSchema {
        table_name: "social".to_string(),
        columns: vec![],
    });

    let scan = LogicalPlan::Scan {
        table: "social".to_string(),
        alias: Some("social".to_string()),
        schema,
        filter: None,
        projection: None,
        workspace: None,
        max_revision: None,
        branch_override: None,
        locales: vec![],
    };

    let filter = LogicalPlan::Filter {
        input: Box::new(scan),
        predicate: FilterPredicate::from_expr(TypedExpr::literal(Literal::Boolean(true))),
    };

    let project = LogicalPlan::Project {
        input: Box::new(filter),
        exprs: vec![ProjectionExpr {
            expr: TypedExpr::column("social".to_string(), "path".to_string(), DataType::Text),
            alias: "path".to_string(),
        }],
    };

    let sort = LogicalPlan::Sort {
        input: Box::new(project),
        sort_exprs: vec![SortExpr {
            expr: TypedExpr::new(
                Expr::Column {
                    table: "social".to_string(),
                    column: "created_at".to_string(),
                },
                DataType::TimestampTz,
            ),
            ascending: false,
            nulls_first: true, // DESC defaults to NULLS FIRST
        }],
    };

    let logical = LogicalPlan::Limit {
        input: Box::new(sort),
        limit: 5,
        offset: 0,
    };

    let physical = planner.plan(&logical).unwrap();

    match physical {
        PhysicalPlan::Limit { limit, input, .. } => {
            assert_eq!(limit, 5);
            match input.as_ref() {
                PhysicalPlan::Project { input, .. } => match input.as_ref() {
                    PhysicalPlan::PropertyOrderScan {
                        property_name,
                        ascending,
                        ..
                    } => {
                        assert_eq!(property_name, "__created_at");
                        assert!(!ascending);
                    }
                    other => panic!("Expected PropertyOrderScan, got {:?}", other),
                },
                other => panic!("Expected Project, got {:?}", other),
            }
        }
        other => panic!("Expected Limit plan, got {:?}", other),
    }
}

// ── IN(...) index expansion ──────────────────────────────────────────────

pub(super) fn scan_nodes(table: &str) -> LogicalPlan {
    LogicalPlan::Scan {
        table: table.to_string(),
        alias: None,
        schema: Arc::new(TableSchema {
            table_name: table.to_string(),
            columns: vec![],
        }),
        filter: None,
        projection: None,
        workspace: None,
        max_revision: None,
        branch_override: None,
        locales: vec![],
    }
}

fn plan_with_in(table: &str, lhs: TypedExpr, values: Vec<Literal>) -> PhysicalPlan {
    use raisin_sql::analyzer::Expr;
    let in_expr = TypedExpr::new(
        Expr::InList {
            expr: Box::new(lhs),
            list: values.into_iter().map(TypedExpr::literal).collect(),
            negated: false,
        },
        DataType::Boolean,
    );
    let filter = LogicalPlan::Filter {
        input: Box::new(scan_nodes(table)),
        predicate: FilterPredicate::from_expr(in_expr),
    };
    PhysicalPlanner::new().plan(&filter).unwrap()
}

#[test]
fn test_path_in_expands_to_union_of_path_index_scans() {
    let physical = plan_with_in(
        "nodes",
        TypedExpr::column("nodes".to_string(), "path".to_string(), DataType::Text),
        vec![
            Literal::Text("/a".to_string()),
            Literal::Text("/b".to_string()),
        ],
    );
    let explain = physical.explain();
    assert!(explain.contains("Union: 2 branch(es)"), "{}", explain);
    assert_eq!(explain.matches("PathIndexScan").count(), 2, "{}", explain);
}

#[test]
fn test_id_in_expands_to_union_of_node_id_scans() {
    let physical = plan_with_in(
        "nodes",
        TypedExpr::column("nodes".to_string(), "id".to_string(), DataType::Text),
        vec![
            Literal::Text("id1".to_string()),
            Literal::Text("id2".to_string()),
            Literal::Text("id3".to_string()),
        ],
    );
    let explain = physical.explain();
    assert!(explain.contains("Union: 3 branch(es)"), "{}", explain);
    assert_eq!(explain.matches("NodeIdScan").count(), 3, "{}", explain);
}

#[test]
fn test_node_type_in_expands_to_union_of_property_index_scans() {
    let physical = plan_with_in(
        "nodes",
        TypedExpr::column("nodes".to_string(), "node_type".to_string(), DataType::Text),
        vec![
            Literal::Text("post".to_string()),
            Literal::Text("comment".to_string()),
        ],
    );
    let explain = physical.explain();
    assert!(explain.contains("Union: 2 branch(es)"), "{}", explain);
    assert_eq!(
        explain.matches("PropertyIndexScan").count(),
        2,
        "{}",
        explain
    );
    assert_eq!(
        explain.matches("__node_type=post").count(),
        1,
        "{}",
        explain
    );
    assert_eq!(
        explain.matches("__node_type=comment").count(),
        1,
        "{}",
        explain
    );
}

#[test]
fn test_json_property_in_expands_to_union_of_property_index_scans() {
    use raisin_sql::analyzer::Expr;
    let lhs = TypedExpr::new(
        Expr::JsonExtractText {
            object: Box::new(TypedExpr::column(
                "nodes".to_string(),
                "properties".to_string(),
                DataType::JsonB,
            )),
            key: Box::new(TypedExpr::literal(Literal::Text("status".to_string()))),
        },
        DataType::Nullable(Box::new(DataType::Text)),
    );
    let physical = plan_with_in(
        "nodes",
        lhs,
        vec![
            Literal::Text("in_use".to_string()),
            Literal::Text("reserved".to_string()),
        ],
    );
    let explain = physical.explain();
    assert!(explain.contains("Union: 2 branch(es)"), "{}", explain);
    assert_eq!(
        explain.matches("PropertyIndexScan").count(),
        2,
        "{}",
        explain
    );
}

#[test]
fn test_path_in_deduplicates_and_collapses_single_branch() {
    // path IN ('/a', '/a') → a single PathIndexScan (no Union).
    let physical = plan_with_in(
        "nodes",
        TypedExpr::column("nodes".to_string(), "path".to_string(), DataType::Text),
        vec![
            Literal::Text("/a".to_string()),
            Literal::Text("/a".to_string()),
        ],
    );
    let explain = physical.explain();
    assert!(!explain.contains("Union"), "{}", explain);
    assert_eq!(explain.matches("PathIndexScan").count(), 1, "{}", explain);
}

// ── OR folding / BETWEEN / ranges / pseudo-properties ────────────────────

fn plan_with_filter(table: &str, filter_expr: TypedExpr) -> PhysicalPlan {
    let filter = LogicalPlan::Filter {
        input: Box::new(scan_nodes(table)),
        predicate: FilterPredicate::from_expr(filter_expr),
    };
    PhysicalPlanner::new().plan(&filter).unwrap()
}

fn col_eq(table: &str, column: &str, value: Literal) -> TypedExpr {
    use raisin_sql::analyzer::Expr;
    TypedExpr::new(
        Expr::BinaryOp {
            left: Box::new(TypedExpr::column(
                table.to_string(),
                column.to_string(),
                DataType::Text,
            )),
            op: raisin_sql::analyzer::BinaryOperator::Eq,
            right: Box::new(TypedExpr::literal(value)),
        },
        DataType::Boolean,
    )
}

fn or_expr(left: TypedExpr, right: TypedExpr) -> TypedExpr {
    use raisin_sql::analyzer::Expr;
    TypedExpr::new(
        Expr::BinaryOp {
            left: Box::new(left),
            op: raisin_sql::analyzer::BinaryOperator::Or,
            right: Box::new(right),
        },
        DataType::Boolean,
    )
}

#[test]
fn test_same_column_or_folds_to_union_of_path_scans() {
    // path = '/a' OR path = '/b' ≡ path IN ('/a','/b') → Union of PathIndexScans.
    let physical = plan_with_filter(
        "nodes",
        or_expr(
            col_eq("nodes", "path", Literal::Text("/a".to_string())),
            col_eq("nodes", "path", Literal::Text("/b".to_string())),
        ),
    );
    let explain = physical.explain();
    assert!(explain.contains("Union: 2 branch(es)"), "{}", explain);
    assert_eq!(explain.matches("PathIndexScan").count(), 2, "{}", explain);
}

#[test]
fn test_three_way_or_folds_to_union() {
    // node_type = 'a' OR node_type = 'b' OR node_type = 'c' → 3-branch Union.
    let physical = plan_with_filter(
        "nodes",
        or_expr(
            or_expr(
                col_eq("nodes", "node_type", Literal::Text("a".to_string())),
                col_eq("nodes", "node_type", Literal::Text("b".to_string())),
            ),
            col_eq("nodes", "node_type", Literal::Text("c".to_string())),
        ),
    );
    let explain = physical.explain();
    assert!(explain.contains("Union: 3 branch(es)"), "{}", explain);
    assert_eq!(
        explain.matches("PropertyIndexScan").count(),
        3,
        "{}",
        explain
    );
}

#[test]
fn test_heterogeneous_or_stays_table_scan() {
    // path = '/a' OR node_type = 'b' — branches can overlap, must NOT Union.
    let physical = plan_with_filter(
        "nodes",
        or_expr(
            col_eq("nodes", "path", Literal::Text("/a".to_string())),
            col_eq("nodes", "node_type", Literal::Text("b".to_string())),
        ),
    );
    let explain = physical.explain();
    assert!(!explain.contains("Union"), "{}", explain);
    assert!(explain.contains("TableScan"), "{}", explain);
}

#[test]
fn test_created_at_between_uses_range_scan_with_both_bounds() {
    use raisin_sql::analyzer::Expr;
    let between = TypedExpr::new(
        Expr::Between {
            expr: Box::new(TypedExpr::column(
                "nodes".to_string(),
                "created_at".to_string(),
                DataType::TimestampTz,
            )),
            low: Box::new(TypedExpr::literal(Literal::Int(100))),
            high: Box::new(TypedExpr::literal(Literal::Int(200))),
        },
        DataType::Boolean,
    );
    let physical = plan_with_filter("nodes", between);
    let explain = physical.explain();
    assert!(explain.contains("PropertyRangeScan"), "{}", explain);
    assert!(explain.contains("__created_at"), "{}", explain);
    // Both bounds present: ">= …100 AND <= …200"
    assert!(explain.contains(">="), "{}", explain);
    assert!(explain.contains("<="), "{}", explain);
}

#[test]
fn test_two_sided_range_keeps_both_bounds() {
    use raisin_sql::analyzer::Expr;
    // Regression: created_at >= 100 AND created_at <= 200 previously dropped
    // the second bound from the scan AND from the residual filter.
    let ge = TypedExpr::new(
        Expr::BinaryOp {
            left: Box::new(TypedExpr::column(
                "nodes".to_string(),
                "created_at".to_string(),
                DataType::TimestampTz,
            )),
            op: raisin_sql::analyzer::BinaryOperator::GtEq,
            right: Box::new(TypedExpr::literal(Literal::Int(100))),
        },
        DataType::Boolean,
    );
    let le = TypedExpr::new(
        Expr::BinaryOp {
            left: Box::new(TypedExpr::column(
                "nodes".to_string(),
                "created_at".to_string(),
                DataType::TimestampTz,
            )),
            op: raisin_sql::analyzer::BinaryOperator::LtEq,
            right: Box::new(TypedExpr::literal(Literal::Int(200))),
        },
        DataType::Boolean,
    );
    let and = TypedExpr::new(
        Expr::BinaryOp {
            left: Box::new(ge),
            op: raisin_sql::analyzer::BinaryOperator::And,
            right: Box::new(le),
        },
        DataType::Boolean,
    );
    let physical = plan_with_filter("nodes", and);
    let explain = physical.explain();
    assert!(explain.contains("PropertyRangeScan"), "{}", explain);
    assert!(explain.contains(">="), "{}", explain);
    assert!(explain.contains("<="), "{}", explain);
}

#[test]
fn test_json_property_text_range_uses_property_range_scan() {
    use raisin_sql::analyzer::Expr;
    // properties->>'sku' > 'M' → lexicographic PropertyRangeScan on 'sku'.
    let extract = TypedExpr::new(
        Expr::JsonExtractText {
            object: Box::new(TypedExpr::column(
                "nodes".to_string(),
                "properties".to_string(),
                DataType::JsonB,
            )),
            key: Box::new(TypedExpr::literal(Literal::Text("sku".to_string()))),
        },
        DataType::Nullable(Box::new(DataType::Text)),
    );
    let gt = TypedExpr::new(
        Expr::BinaryOp {
            left: Box::new(extract),
            op: raisin_sql::analyzer::BinaryOperator::Gt,
            right: Box::new(TypedExpr::literal(Literal::Text("M".to_string()))),
        },
        DataType::Boolean,
    );
    let physical = plan_with_filter("nodes", gt);
    let explain = physical.explain();
    assert!(explain.contains("PropertyRangeScan"), "{}", explain);
    assert!(explain.contains("sku"), "{}", explain);
}

#[test]
fn test_archetype_equality_uses_property_index_scan() {
    let physical = plan_with_filter(
        "nodes",
        col_eq("nodes", "archetype", Literal::Text("cms:page".to_string())),
    );
    let explain = physical.explain();
    assert!(
        explain.contains("PropertyIndexScan: __archetype=cms:page"),
        "{}",
        explain
    );
}

// ── Compound-index prefix matching ───────────────────────────────────────

/// A compound state source that reports every index as built.
///
/// Needed because the planner now fails CLOSED: a declared index it has no
/// build state for is declined, so a planner assembled from a bare catalog
/// plans as if it had no compound indexes at all. These tests are about the
/// MATCHING logic, so they assert against an index that is genuinely ready.
/// `compound_index_declined_when_not_built` covers the other half.
#[derive(Debug)]
struct AllBuilt;

impl raisin_storage::compound::CompoundStateSource for AllBuilt {
    fn compound_availability(
        &self,
        _tenant_id: &str,
        _repo_id: &str,
        _branch: &str,
        _workspace: &str,
        definition: &raisin_models::nodes::properties::schema::CompoundIndexDefinition,
    ) -> raisin_storage::compound::CompoundAvailability {
        raisin_storage::compound::CompoundAvailability::Ready {
            built_through: raisin_hlc::HLC::now(),
            definition_hash: definition.definition_hash(),
        }
    }
}

fn compound_planner(built: bool) -> PhysicalPlanner {
    let mut catalog = crate::physical_plan::catalog::RocksDBIndexCatalog::new();
    if built {
        catalog = catalog.with_optional_compound_state(Some(std::sync::Arc::new(AllBuilt)));
    }
    PhysicalPlanner::with_catalog(
        "default".into(),
        "default".into(),
        "main".into(),
        "default".into(),
        std::sync::Arc::new(catalog),
    )
}

/// The whole point of the availability signal: a DECLARED index with no build
/// state must not be planned against.
///
/// Before this, `has_compound_index()` answered a hardcoded `true` that nothing
/// read, and a declaration was taken as proof the entries existed. Since the
/// planner strips the matched equality predicates from the residual filter, an
/// empty or stale keyspace meant missing rows, not a slow query.
#[test]
fn compound_index_declined_when_not_built() {
    use raisin_models::nodes::properties::schema::{
        CompoundColumnType, CompoundIndexColumn, CompoundIndexDefinition,
    };

    // Same declaration as `planner_with_compound_index`, but a catalog with no
    // compound state source — so availability fails closed to `NotBuilt`.
    let mut planner = compound_planner(false);
    planner.set_compound_indexes(vec![CompoundIndexDefinition {
        name: "grp_status_time".to_string(),
        columns: vec![
            CompoundIndexColumn {
                property: "group".to_string(),
                column_type: CompoundColumnType::String,
                ascending: None,
            },
            CompoundIndexColumn {
                property: "status".to_string(),
                column_type: CompoundColumnType::String,
                ascending: None,
            },
        ],
        has_order_column: false,
        owner: None,
    }]);

    let filter = LogicalPlan::Filter {
        input: Box::new(scan_nodes("nodes")),
        predicate: FilterPredicate::from_expr(and(
            json_eq("nodes", "group", "/g1"),
            json_eq("nodes", "status", "open"),
        )),
    };
    let physical = planner.plan(&filter).unwrap();
    let explain = physical.explain();

    assert!(
        !explain.contains("CompoundIndexScan"),
        "an unbuilt compound index must not be planned against; plan:\n{}",
        explain
    );
}

/// An index belongs to the NodeType that declared it, and may only answer a
/// query scoped to that type.
///
/// Regression for a measured fault: selection keyed on property NAME alone, so
/// `commerce:StockReservation`'s `(status, expires_at)` index was chosen to
/// answer a `studio:Event` query in a DIFFERENT workspace and returned zero
/// rows at full speed, with no error anywhere. Any common column name — status,
/// code, email, slug — carried the same hazard: the first NodeType to index it
/// captured every unqualified query on it across the whole repository.
#[test]
fn a_compound_index_serves_only_its_owning_node_type() {
    use raisin_models::nodes::properties::schema::{
        CompoundColumnType, CompoundIndexColumn, CompoundIndexDefinition,
    };

    let owned_index = || CompoundIndexDefinition {
        name: "reservation_status_expires".to_string(),
        columns: vec![CompoundIndexColumn {
            property: "status".to_string(),
            column_type: CompoundColumnType::String,
            ascending: None,
        }],
        has_order_column: false,
        owner: Some(
            raisin_models::nodes::properties::schema::CompoundIndexOwner::NodeType(
                "commerce:StockReservation".to_string(),
            ),
        ),
    };

    let plan_for = |predicate: TypedExpr| {
        let mut planner = compound_planner(true);
        planner.set_compound_indexes(vec![owned_index()]);
        planner
            .plan(&LogicalPlan::Filter {
                input: Box::new(scan_nodes("nodes")),
                predicate: FilterPredicate::from_expr(predicate),
            })
            .unwrap()
            .explain()
    };

    // A DIFFERENT type's query must not reach it.
    let other_type = plan_for(and(
        col_eq(
            "nodes",
            "node_type",
            Literal::Text("studio:Event".to_string()),
        ),
        json_eq("nodes", "status", "published"),
    ));
    assert!(
        !other_type.contains("reservation_status_expires"),
        "an index owned by commerce:StockReservation must not serve a \
         studio:Event query; plan:\n{}",
        other_type
    );

    // Neither must an UNTYPED one: the entries cover a single type, so the
    // answer would be a silent subset.
    let untyped = plan_for(json_eq("nodes", "status", "published"));
    assert!(
        !untyped.contains("reservation_status_expires"),
        "a type-owned index must not serve a query with no node_type \
         predicate; plan:\n{}",
        untyped
    );

    // Its OWN type still gets it.
    let owning_type = plan_for(and(
        col_eq(
            "nodes",
            "node_type",
            Literal::Text("commerce:StockReservation".to_string()),
        ),
        json_eq("nodes", "status", "published"),
    ));
    assert!(
        owning_type.contains("reservation_status_expires"),
        "the owning type must still use its own index; plan:\n{}",
        owning_type
    );
}

fn planner_with_compound_index() -> PhysicalPlanner {
    use raisin_models::nodes::properties::schema::{
        CompoundColumnType, CompoundIndexColumn, CompoundIndexDefinition,
    };
    let mut planner = compound_planner(true);
    planner.set_compound_indexes(vec![CompoundIndexDefinition {
        name: "grp_status_time".to_string(),
        columns: vec![
            CompoundIndexColumn {
                property: "group".to_string(),
                column_type: CompoundColumnType::String,
                ascending: None,
            },
            CompoundIndexColumn {
                property: "status".to_string(),
                column_type: CompoundColumnType::String,
                ascending: None,
            },
            CompoundIndexColumn {
                property: "__created_at".to_string(),
                column_type: CompoundColumnType::Timestamp,
                ascending: None,
            },
        ],
        has_order_column: true,
        owner: None,
    }]);
    planner
}

pub(super) fn json_eq(table: &str, key: &str, value: &str) -> TypedExpr {
    eq(
        json_ref(table, key),
        TypedExpr::literal(Literal::Text(value.to_string())),
    )
}

/// `properties->>'key'::String = 'value'` — the documented, always-correct
/// key-cast form. Must plan identically to the bare form (`json_eq` above).
fn json_eq_cast(table: &str, key: &str, value: &str) -> TypedExpr {
    use raisin_sql::analyzer::Expr;
    let cast = TypedExpr::new(
        Expr::Cast {
            expr: Box::new(json_ref(table, key)),
            target_type: DataType::Text,
        },
        DataType::Text,
    );
    eq(cast, TypedExpr::literal(Literal::Text(value.to_string())))
}

pub(super) fn and(left: TypedExpr, right: TypedExpr) -> TypedExpr {
    use raisin_sql::analyzer::Expr;
    TypedExpr::new(
        Expr::BinaryOp {
            left: Box::new(left),
            op: raisin_sql::analyzer::BinaryOperator::And,
            right: Box::new(right),
        },
        DataType::Boolean,
    )
}

#[test]
fn test_compound_index_full_equality_match() {
    let planner = planner_with_compound_index();
    let filter = LogicalPlan::Filter {
        input: Box::new(scan_nodes("nodes")),
        predicate: FilterPredicate::from_expr(and(
            json_eq("nodes", "group", "/g1"),
            json_eq("nodes", "status", "open"),
        )),
    };
    let physical = planner.plan(&filter).unwrap();
    let explain = physical.explain();
    assert!(
        explain.contains("CompoundIndexScan: grp_status_time [group=/g1, status=open]"),
        "{}",
        explain
    );
}

/// The documented `::String` key-cast form must plan exactly like the bare
/// form: same CompoundIndexScan, not a fall-back full scan. Before the fix,
/// the cast wrapped the key extraction in a no-op `Cast(_, Text)` node the
/// compound-index matcher didn't see through, so the recommended-safe
/// spelling silently lost the index the bare form got.
#[test]
fn test_compound_index_full_equality_match_with_string_cast() {
    let planner = planner_with_compound_index();
    let filter = LogicalPlan::Filter {
        input: Box::new(scan_nodes("nodes")),
        predicate: FilterPredicate::from_expr(and(
            json_eq_cast("nodes", "group", "/g1"),
            json_eq_cast("nodes", "status", "open"),
        )),
    };
    let physical = planner.plan(&filter).unwrap();
    let explain = physical.explain();
    assert!(
        explain.contains("CompoundIndexScan: grp_status_time [group=/g1, status=open]"),
        "{}",
        explain
    );
}

/// An unbuilt compound index must still be declined for the cast form —
/// canonicalizing `::String` the same as the bare form must not bypass the
/// `compound_availability` fail-closed gate.
#[test]
fn test_compound_index_declined_when_not_built_with_string_cast() {
    use raisin_models::nodes::properties::schema::{
        CompoundColumnType, CompoundIndexColumn, CompoundIndexDefinition,
    };

    let mut planner = compound_planner(false);
    planner.set_compound_indexes(vec![CompoundIndexDefinition {
        name: "grp_status_time".to_string(),
        columns: vec![
            CompoundIndexColumn {
                property: "group".to_string(),
                column_type: CompoundColumnType::String,
                ascending: None,
            },
            CompoundIndexColumn {
                property: "status".to_string(),
                column_type: CompoundColumnType::String,
                ascending: None,
            },
        ],
        has_order_column: false,
        owner: None,
    }]);

    let filter = LogicalPlan::Filter {
        input: Box::new(scan_nodes("nodes")),
        predicate: FilterPredicate::from_expr(and(
            json_eq_cast("nodes", "group", "/g1"),
            json_eq_cast("nodes", "status", "open"),
        )),
    };
    let physical = planner.plan(&filter).unwrap();
    let explain = physical.explain();

    assert!(
        !explain.contains("CompoundIndexScan"),
        "an unbuilt compound index must not be planned against, cast form included; plan:\n{}",
        explain
    );
}

#[test]
fn test_compound_index_prefix_match_uses_leading_column() {
    // Only `group` (the first equality column) is constrained — the index
    // should still be used as a prefix scan, with nothing dropped.
    let planner = planner_with_compound_index();
    let filter = LogicalPlan::Filter {
        input: Box::new(scan_nodes("nodes")),
        predicate: FilterPredicate::from_expr(json_eq("nodes", "group", "/g1")),
    };
    let physical = planner.plan(&filter).unwrap();
    let explain = physical.explain();
    assert!(
        explain.contains("CompoundIndexScan: grp_status_time [group=/g1]"),
        "{}",
        explain
    );
    assert!(!explain.contains("TableScan"), "{}", explain);
}

#[test]
fn test_compound_index_non_leading_column_no_prefix_match() {
    // Only `status` (the SECOND equality column) — a prefix match is not
    // possible; must fall back to the single-property index, not the compound.
    let planner = planner_with_compound_index();
    let filter = LogicalPlan::Filter {
        input: Box::new(scan_nodes("nodes")),
        predicate: FilterPredicate::from_expr(json_eq("nodes", "status", "open")),
    };
    let physical = planner.plan(&filter).unwrap();
    let explain = physical.explain();
    assert!(!explain.contains("CompoundIndexScan"), "{}", explain);
    assert!(explain.contains("PropertyIndexScan"), "{}", explain);
}

// ── COUNT pushdown over Union ────────────────────────────────────────────

#[test]
fn test_count_over_node_type_in_is_not_pushed_down() {
    // `node_type` is a pseudo-property: its index entries have no residual
    // filter to mask an orphan, so COUNT(*) must not add them up blind. It runs
    // as an aggregate over the (re-checked) PropertyIndexScans instead.
    use raisin_sql::analyzer::Expr;
    use raisin_sql::logical_plan::{AggregateExpr, AggregateFunction};

    let in_expr = TypedExpr::new(
        Expr::InList {
            expr: Box::new(TypedExpr::column(
                "nodes".to_string(),
                "node_type".to_string(),
                DataType::Text,
            )),
            list: vec![
                TypedExpr::literal(Literal::Text("post".to_string())),
                TypedExpr::literal(Literal::Text("comment".to_string())),
            ],
            negated: false,
        },
        DataType::Boolean,
    );
    let filter = LogicalPlan::Filter {
        input: Box::new(scan_nodes("nodes")),
        predicate: FilterPredicate::from_expr(in_expr),
    };
    let agg = LogicalPlan::Aggregate {
        input: Box::new(filter),
        group_by: vec![],
        aggregates: vec![AggregateExpr {
            func: AggregateFunction::Count,
            args: vec![],
            alias: "count_star".to_string(),
            return_type: DataType::BigInt,
            filter: None,
            distinct: false,
            order_by: vec![],
        }],
    };
    let physical = PhysicalPlanner::new().plan(&agg).unwrap();
    let explain = physical.explain();
    assert!(!explain.contains("PropertyIndexCountScan"), "{}", explain);
    assert!(explain.contains("PropertyIndexScan"), "{}", explain);
}

/// `SELECT COUNT(*) FROM ws WHERE __branch = 'x'` counts branch `x`, not the
/// default branch: the count shortcut used to ignore the scan's branch.
#[test]
fn count_star_counts_the_branch_the_scan_names() {
    use raisin_sql::logical_plan::{AggregateExpr, AggregateFunction};
    let count = |branch: Option<&str>| {
        let mut scan = scan_nodes("nodes");
        if let LogicalPlan::Scan {
            branch_override, ..
        } = &mut scan
        {
            *branch_override = branch.map(str::to_string);
        }
        let agg = LogicalPlan::Aggregate {
            input: Box::new(scan),
            group_by: vec![],
            aggregates: vec![AggregateExpr {
                func: AggregateFunction::Count,
                args: vec![],
                alias: "count_star".to_string(),
                return_type: DataType::BigInt,
                filter: None,
                distinct: false,
                order_by: vec![],
            }],
        };
        PhysicalPlanner::new().plan(&agg).unwrap()
    };
    match count(Some("agent_sandbox/helper")) {
        PhysicalPlan::CountScan { branch, .. } => assert_eq!(branch, "agent_sandbox/helper"),
        other => panic!("expected CountScan, got {}", other.explain()),
    }
    match count(None) {
        PhysicalPlan::CountScan { branch, .. } => assert_eq!(branch, "main"),
        other => panic!("expected CountScan, got {}", other.explain()),
    }
}

// ── Expression join keys ─────────────────────────────────────────────────

fn json_ref(table: &str, key: &str) -> TypedExpr {
    use raisin_sql::analyzer::Expr;
    TypedExpr::new(
        Expr::JsonExtractText {
            object: Box::new(TypedExpr::column(
                table.to_string(),
                "properties".to_string(),
                DataType::JsonB,
            )),
            key: Box::new(TypedExpr::literal(Literal::Text(key.to_string()))),
        },
        DataType::Nullable(Box::new(DataType::Text)),
    )
}

fn plan_join(condition: TypedExpr) -> PhysicalPlan {
    let join = LogicalPlan::Join {
        left: Box::new(scan_nodes("a")),
        right: Box::new(scan_nodes("b")),
        join_type: raisin_sql::analyzer::JoinType::Inner,
        condition: Some(condition),
    };
    PhysicalPlanner::new().plan(&join).unwrap()
}

fn eq(left: TypedExpr, right: TypedExpr) -> TypedExpr {
    use raisin_sql::analyzer::Expr;
    TypedExpr::new(
        Expr::BinaryOp {
            left: Box::new(left),
            op: raisin_sql::analyzer::BinaryOperator::Eq,
            right: Box::new(right),
        },
        DataType::Boolean,
    )
}

#[test]
fn test_json_extract_join_key_uses_hash_join() {
    // a.properties->>'ref_id' = b.id → HashJoin, not NestedLoopJoin.
    let physical = plan_join(eq(
        json_ref("a", "ref_id"),
        TypedExpr::column("b".to_string(), "id".to_string(), DataType::Text),
    ));
    assert!(
        matches!(physical, PhysicalPlan::HashJoin { .. }),
        "expected HashJoin, got {}",
        physical.describe()
    );
}

#[test]
fn test_reversed_join_condition_assigns_sides_correctly() {
    // ON b.id = a.properties->>'ref' — operands are side-swapped in the SQL;
    // left_keys must still reference table `a` (the join's left input).
    let physical = plan_join(eq(
        TypedExpr::column("b".to_string(), "id".to_string(), DataType::Text),
        json_ref("a", "ref"),
    ));
    match physical {
        PhysicalPlan::HashJoin {
            left_keys,
            right_keys,
            ..
        } => {
            let left_str = format!("{:?}", left_keys[0]);
            let right_str = format!("{:?}", right_keys[0]);
            assert!(
                left_str.contains("\"a\""),
                "left key must be a's: {}",
                left_str
            );
            assert!(
                right_str.contains("\"b\""),
                "right key must be b's: {}",
                right_str
            );
        }
        other => panic!("expected HashJoin, got {}", other.describe()),
    }
}

#[test]
fn test_same_side_equality_falls_back_to_nested_loop() {
    // a.x = a.y references only one side — not a join key.
    let physical = plan_join(eq(
        TypedExpr::column("a".to_string(), "x".to_string(), DataType::Text),
        TypedExpr::column("a".to_string(), "y".to_string(), DataType::Text),
    ));
    assert!(
        matches!(physical, PhysicalPlan::NestedLoopJoin { .. }),
        "expected NestedLoopJoin, got {}",
        physical.describe()
    );
}

#[test]
fn test_name_in_expands_to_union_of_property_scans() {
    let physical = plan_with_in(
        "nodes",
        TypedExpr::column("nodes".to_string(), "name".to_string(), DataType::Text),
        vec![
            Literal::Text("a".to_string()),
            Literal::Text("b".to_string()),
        ],
    );
    let explain = physical.explain();
    assert!(explain.contains("Union: 2 branch(es)"), "{}", explain);
    assert!(explain.contains("__name=a"), "{}", explain);
    assert!(explain.contains("__name=b"), "{}", explain);
}

/// A compound index whose trailing column IS the ORDER BY column emits the
/// requested order, so the Sort/TopN above it is pure cost and must be elided.
///
/// The planner has always computed this (`pre_sorted: claims_order`) and the
/// executor has always thrown it away (`_pre_sorted`), so a perfectly matching
/// compound index still materialised and re-sorted the whole result — which is
/// why compound indexes stopped paying off for `ORDER BY ... LIMIT`.
#[test]
fn test_compound_index_order_elides_the_sort() {
    let planner = planner_with_compound_index();

    let filter = LogicalPlan::Filter {
        input: Box::new(scan_nodes("nodes")),
        predicate: FilterPredicate::from_expr(and(
            json_eq("nodes", "group", "/g1"),
            json_eq("nodes", "status", "open"),
        )),
    };
    let sort = LogicalPlan::Sort {
        input: Box::new(filter),
        sort_exprs: vec![SortExpr {
            expr: TypedExpr::new(
                Expr::Column {
                    table: "nodes".to_string(),
                    column: "created_at".to_string(),
                },
                DataType::TimestampTz,
            ),
            ascending: false,
            nulls_first: true,
        }],
    };
    let logical = LogicalPlan::Limit {
        input: Box::new(sort),
        limit: 20,
        offset: 0,
    };

    let physical = planner.plan(&logical).unwrap();
    let explain = physical.explain();

    assert!(
        explain.contains("CompoundIndexScan"),
        "the compound index should drive the scan; plan:\n{explain}"
    );
    assert!(
        !explain.contains("Sort") && !explain.contains("TopN"),
        "the trailing order column matches the ORDER BY, so the sort must be \
         elided; plan:\n{explain}"
    );
}

/// The mirror case: an ORDER BY the index does NOT serve must still be sorted.
/// `pre_sorted` is false there, and eliding would silently return index order.
#[test]
fn test_compound_index_does_not_elide_a_sort_it_cannot_serve() {
    let planner = planner_with_compound_index();

    let filter = LogicalPlan::Filter {
        input: Box::new(scan_nodes("nodes")),
        predicate: FilterPredicate::from_expr(and(
            json_eq("nodes", "group", "/g1"),
            json_eq("nodes", "status", "open"),
        )),
    };
    let sort = LogicalPlan::Sort {
        input: Box::new(filter),
        sort_exprs: vec![SortExpr {
            expr: TypedExpr::new(
                Expr::Column {
                    table: "nodes".to_string(),
                    column: "name".to_string(),
                },
                DataType::Text,
            ),
            ascending: true,
            nulls_first: false,
        }],
    };
    let logical = LogicalPlan::Limit {
        input: Box::new(sort),
        limit: 20,
        offset: 0,
    };

    let physical = planner.plan(&logical).unwrap();
    let explain = physical.explain();

    assert!(
        explain.contains("Sort") || explain.contains("TopN"),
        "`ORDER BY name` is not the index's trailing column, so it must still \
         be sorted; plan:\n{explain}"
    );
}

// ── Hierarchy as a compound-index column ────────────────────────────────────

/// `(__parent_path, __created_at)` — the shape that makes a folder listing
/// ordered by time a seek instead of a read-everything-and-sort.
fn planner_with_parent_path_index() -> PhysicalPlanner {
    use raisin_models::nodes::properties::schema::{
        CompoundColumnType, CompoundIndexColumn, CompoundIndexDefinition,
    };
    let mut planner = compound_planner(true);
    planner.set_compound_indexes(vec![CompoundIndexDefinition {
        name: "folder_time".to_string(),
        columns: vec![
            CompoundIndexColumn {
                property: "__parent_path".to_string(),
                column_type: CompoundColumnType::String,
                ascending: None,
            },
            CompoundIndexColumn {
                property: "__created_at".to_string(),
                column_type: CompoundColumnType::Timestamp,
                ascending: None,
            },
        ],
        has_order_column: true,
        owner: None,
    }]);
    planner
}

pub(super) fn child_of(path: &str) -> TypedExpr {
    use raisin_sql::analyzer::{Expr, FunctionCategory, FunctionSignature};
    TypedExpr::new(
        Expr::Function {
            name: "CHILD_OF".to_string(),
            args: vec![TypedExpr::literal(Literal::Path(path.to_string()))],
            signature: FunctionSignature {
                name: "CHILD_OF".to_string(),
                params: vec![DataType::Path],
                return_type: DataType::Boolean,
                is_deterministic: true,
                category: FunctionCategory::Hierarchy,
            },
            filter: None,
        },
        DataType::Boolean,
    )
}

/// CHILD_OF must be usable as the leading EQUALITY column of a compound index,
/// and the trailing order column must then elide the sort. This is the whole
/// point of the column: hierarchy is the one dimension a hierarchical database
/// filters on constantly, and it could not previously participate in an index
/// that also served an ORDER BY.
#[test]
fn test_child_of_drives_a_compound_index_and_elides_the_sort() {
    let planner = planner_with_parent_path_index();

    let filter = LogicalPlan::Filter {
        input: Box::new(scan_nodes("nodes")),
        predicate: FilterPredicate::from_expr(child_of("/senol/inbox/2026/05")),
    };
    let sort = LogicalPlan::Sort {
        input: Box::new(filter),
        sort_exprs: vec![SortExpr {
            expr: TypedExpr::new(
                Expr::Column {
                    table: "nodes".to_string(),
                    column: "created_at".to_string(),
                },
                DataType::TimestampTz,
            ),
            ascending: false,
            nulls_first: true,
        }],
    };
    let logical = LogicalPlan::Limit {
        input: Box::new(sort),
        limit: 50,
        offset: 0,
    };

    let physical = planner.plan(&logical).unwrap();
    let explain = physical.explain();

    assert!(
        explain.contains("CompoundIndexScan"),
        "CHILD_OF should drive the compound index; plan:\n{explain}"
    );
    assert!(
        explain.contains("__parent_path=/senol/inbox/2026/05"),
        "the parent path should be the leading equality value; plan:\n{explain}"
    );
    assert!(
        !explain.contains("Sort") && !explain.contains("TopN"),
        "the trailing order column serves the ORDER BY, so the sort must be \
         elided; plan:\n{explain}"
    );
    assert!(
        !explain.contains("Filter"),
        "the ChildOf is guaranteed exactly by the index and must not remain a \
         residual filter (it would block elision); plan:\n{explain}"
    );
}

/// A trailing slash must normalise to the same key the writer stores, or the
/// index silently never matches.
#[test]
fn test_child_of_trailing_slash_normalizes_to_the_same_column_value() {
    let planner = planner_with_parent_path_index();
    let filter = LogicalPlan::Filter {
        input: Box::new(scan_nodes("nodes")),
        predicate: FilterPredicate::from_expr(child_of("/senol/inbox/2026/05/")),
    };
    let physical = planner.plan(&filter).unwrap();
    let explain = physical.explain();
    assert!(
        explain.contains("__parent_path=/senol/inbox/2026/05"),
        "trailing slash must be trimmed to match Node::parent_path(); plan:\n{explain}"
    );
}

// ---------------------------------------------------------------------------
// Schema tables: an equality filter on the primary key REACHES the
// schema-table reader.
// ---------------------------------------------------------------------------

/// `SELECT ... FROM Archetypes WHERE name = '...'` used to plan a
/// `PropertyIndexScan` against the CONTENT property index and return zero rows,
/// because only `TableScan` dispatches into `execute_schema_table_scan`. A
/// schema table now always plans as a TableScan carrying the filter.
#[test]
fn schema_table_equality_on_primary_key_reaches_the_schema_reader() {
    let planner = PhysicalPlanner::new();
    let schema = Arc::new(TableSchema {
        table_name: "Archetypes".to_string(),
        columns: vec![],
    });

    let scan = LogicalPlan::Scan {
        table: "Archetypes".to_string(),
        alias: None,
        schema,
        filter: None,
        projection: None,
        workspace: None,
        max_revision: None,
        branch_override: None,
        locales: vec![],
    };

    // WHERE name = 'news:ArticlePage'
    let eq = TypedExpr::new(
        raisin_sql::analyzer::Expr::BinaryOp {
            left: Box::new(TypedExpr::column(
                "Archetypes".to_string(),
                "name".to_string(),
                DataType::Text,
            )),
            op: raisin_sql::analyzer::BinaryOperator::Eq,
            right: Box::new(TypedExpr::literal(Literal::Text(
                "news:ArticlePage".to_string(),
            ))),
        },
        DataType::Boolean,
    );

    let filter = LogicalPlan::Filter {
        input: Box::new(scan),
        predicate: FilterPredicate::from_expr(eq),
    };

    let physical = planner.plan(&filter).unwrap();
    assert!(
        matches!(physical, PhysicalPlan::TableScan { .. })
            || physical
                .inputs()
                .iter()
                .any(|p| matches!(p, PhysicalPlan::TableScan { .. })),
        "a filtered schema table must stay on a TableScan so the read reaches \
         the type registry: {physical:?}"
    );
}

/// `properties->>'title' LIKE 'Post%'` used to plan as a `PropertyRangeScan`
/// whose residual filter was rendered as a bare `title LIKE 'Post%'` — a
/// column no row has — so every row the scan produced was rejected and the
/// query returned nothing. The pattern must stay a row-level filter on the
/// real `->>` expression.
#[test]
fn test_json_property_like_prefix_is_a_row_filter_not_a_range_scan() {
    use raisin_sql::analyzer::Expr;
    let like = TypedExpr::new(
        Expr::Like {
            expr: Box::new(json_ref("nodes", "title")),
            pattern: Box::new(TypedExpr::literal(Literal::Text("Post%".to_string()))),
            negated: false,
        },
        DataType::Boolean,
    );
    let physical = plan_with_filter("nodes", like);
    let explain = physical.explain();
    assert!(!explain.contains("PropertyRangeScan"), "{}", explain);
    assert!(explain.contains("filter"), "{}", explain);

    // Combined with an indexable predicate, that predicate drives the scan and
    // the LIKE remains a residual filter.
    let combined = and(json_eq("nodes", "status", "published"), like_title("Post%"));
    let physical = plan_with_filter("nodes", combined);
    let explain = physical.explain();
    assert!(
        explain.contains("PropertyIndexScan: status=published"),
        "{}",
        explain
    );
    assert!(!explain.contains("PropertyRangeScan"), "{}", explain);
}

fn like_title(pattern: &str) -> TypedExpr {
    use raisin_sql::analyzer::Expr;
    TypedExpr::new(
        Expr::Like {
            expr: Box::new(json_ref("nodes", "title")),
            pattern: Box::new(TypedExpr::literal(Literal::Text(pattern.to_string()))),
            negated: false,
        },
        DataType::Boolean,
    )
}

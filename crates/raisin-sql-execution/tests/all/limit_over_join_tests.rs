//! A LIMIT above a JOIN bounds the join's output, never one of its inputs.
//!
//! The Join arm of the planner passed its context (the LIMIT above it) on to
//! both inputs, so `… JOIN … WHERE o.properties->>'status' = 'paid' LIMIT 1`
//! planned `PropertyIndexScan: status=paid limit=1` under the join: the scan read
//! ONE arbitrary paid order, and when that order was not the one the other side
//! pointed at, the query returned NO rows although a match existed. `LIMIT 2`
//! failed the same way; `LIMIT 50` (more than the candidates) or an
//! `ORDER BY` above the limit hid it. A CTE in place of the left table did not
//! help: the main query's join still bounded its right input.
//!
//! A second defect hid the first in this test: the hash join keyed each value
//! by its literal type's Debug text, so `o.path` (read as `Text`) never met
//! `PARENT(s.path)` (a `Path`) and the plain join returned NO rows in every
//! form; the hash semi-join (`PARENT(path) IN (SELECT path …)`) prefixed the type and
//! failed the same way. Both now key by the stored value (`equality_key`). A CTE
//! materialises `PARENT(path)` as a string first, which is why that form passed.
//!
//! The fixture is the smallest that reaches the property index on both sides:
//! 50 paid orders, ONE seat, held by `me`, under order 7.

use futures::StreamExt;
use raisin_models::auth::AuthContext;
use raisin_sql_execution::{QueryEngine, StaticCatalog};
use raisin_storage::{
    BranchRepository, BranchScope, CommitMetadata, NodeTypeRepository, RepoScope, Storage,
    WorkspaceRepository,
};
use serde_json::Value;
use std::sync::Arc;
use tempfile::TempDir;

const TENANT: &str = "test_tenant";
const REPO: &str = "test_repo";
const BRANCH: &str = "main";
const WS: &str = "shop";

type Store = raisin_rocksdb::RocksDBStorage;

async fn setup() -> (Arc<Store>, TempDir) {
    let temp_dir = TempDir::new().expect("temp dir");
    let storage = Store::new(temp_dir.path()).expect("storage");
    let _ = storage
        .branches()
        .create_branch(TENANT, REPO, BRANCH, "test-user", None, None, false, false)
        .await;
    let storage = Arc::new(storage);
    storage
        .workspaces()
        .put(
            RepoScope::new(TENANT, REPO),
            raisin_models::workspace::Workspace::new(WS.to_string()),
        )
        .await
        .expect("workspace");
    for name in ["test:Order", "test:Seat"] {
        storage
            .node_types()
            .create(
                BranchScope::new(TENANT, REPO, BRANCH),
                serde_json::from_value(serde_json::json!({ "name": name })).expect("nt"),
                CommitMetadata {
                    message: "t".into(),
                    actor: "t".into(),
                    is_system: true,
                },
            )
            .await
            .expect("nodetype");
    }
    (storage, temp_dir)
}

fn engine(storage: &Arc<Store>) -> QueryEngine<Store> {
    let mut catalog = StaticCatalog::default_nodes_schema();
    catalog.register_workspace(WS.to_string());
    QueryEngine::new(storage.clone(), TENANT, REPO, BRANCH)
        .with_catalog(Arc::new(catalog))
        .with_auth(AuthContext::system())
}

async fn rows(engine: &QueryEngine<Store>, sql: &str) -> Vec<Value> {
    let mut stream = engine
        .execute(sql)
        .await
        .unwrap_or_else(|e| panic!("SQL failed [{sql}]: {e}"));
    let mut out = Vec::new();
    while let Some(row) = stream.next().await {
        let row = row.unwrap_or_else(|e| panic!("row error [{sql}]: {e}"));
        out.push(serde_json::to_value(&row.columns).expect("row as json"));
    }
    out
}

async fn insert(engine: &QueryEngine<Store>, path: &str, node_type: &str, props: &str) {
    rows(
        engine,
        &format!(
            "INSERT INTO '{WS}' (path, node_type, properties) \
             VALUES ('{path}', '{node_type}', '{props}'::jsonb)"
        ),
    )
    .await;
}

/// 50 paid orders `/o1` … `/o50`; one seat `/o7/s1` held by `me`.
async fn fixture(engine: &QueryEngine<Store>) {
    for i in 1..=50 {
        insert(
            engine,
            &format!("/o{i}"),
            "test:Order",
            r#"{"status":"paid"}"#,
        )
        .await;
    }
    insert(engine, "/o7/s1", "test:Seat", r#"{"holder":"me"}"#).await;
}

fn paths(found: &[Value]) -> Vec<String> {
    found
        .iter()
        .map(|r| r["path"].as_str().expect("path").to_string())
        .collect()
}

fn plan_of(found: &[Value]) -> String {
    found
        .iter()
        .filter_map(|r| r["QUERY PLAN"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn join_sql(limit: usize) -> String {
    format!(
        "SELECT o.path FROM {WS} s JOIN {WS} o ON o.path = PARENT(s.path) \
         WHERE s.node_type = 'test:Seat' AND s.properties->>'holder'::String = 'me' \
         AND o.properties->>'status'::String = 'paid' LIMIT {limit}"
    )
}

fn cte_sql(limit: usize) -> String {
    format!(
        "WITH mine AS (SELECT PARENT(path) AS op FROM {WS} \
         WHERE node_type = 'test:Seat' AND properties->>'holder'::String = 'me') \
         SELECT o.path FROM mine JOIN {WS} o ON o.path = mine.op \
         WHERE o.properties->>'status'::String = 'paid' LIMIT {limit}"
    )
}

/// The seats whose order is paid: the outer key is `PARENT(path)` (a `Path`), the
/// subquery's column a stored path (`Text`).
fn in_sql(limit: usize) -> String {
    format!(
        "SELECT path FROM {WS} WHERE node_type = 'test:Seat' \
         AND properties->>'holder'::String = 'me' \
         AND PARENT(path) IN (SELECT path FROM {WS} \
         WHERE properties->>'status'::String = 'paid') LIMIT {limit}"
    )
}

/// Every form of the query, with and without a LIMIT, with its plan: a failure names
/// all the forms that fail and shows how each was planned, not only the first.
async fn check_forms(sys: &QueryEngine<Store>, forms: &[(&str, String)], expected: &str) {
    let mut failures = Vec::new();
    for (name, sql) in forms {
        let found = paths(&rows(sys, sql).await);
        let plan = plan_of(&rows(sys, &format!("EXPLAIN {sql}")).await);
        eprintln!("--- {name}: {found:?}\n{sql}\n{plan}");
        if found != vec![expected.to_string()] {
            failures.push(format!("{name}: {found:?}\n{sql}\n{plan}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} form(s) wrong:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

fn unlimited(sql: String) -> String {
    sql.rsplit_once(" LIMIT ")
        .map(|(head, _)| head.to_string())
        .unwrap_or(sql)
}

#[tokio::test]
async fn limit_over_a_join_returns_the_match() {
    let (storage, _dir) = setup().await;
    let sys = engine(&storage);
    fixture(&sys).await;

    let mut forms = vec![("join, no LIMIT", unlimited(join_sql(1)))];
    for (name, limit) in [
        ("join, LIMIT 1", 1),
        ("join, LIMIT 2", 2),
        ("join, LIMIT 50", 50),
    ] {
        forms.push((name, join_sql(limit)));
    }
    // the same join written from the other side
    forms.push((
        "join, ON operands swapped, LIMIT 1",
        join_sql(1).replace("ON o.path = PARENT(s.path)", "ON PARENT(s.path) = o.path"),
    ));
    check_forms(&sys, &forms, "/o7").await;
}

#[tokio::test]
async fn limit_over_a_cte_join_returns_the_match() {
    let (storage, _dir) = setup().await;
    let sys = engine(&storage);
    fixture(&sys).await;

    for limit in [1, 2, 50] {
        let found = rows(&sys, &cte_sql(limit)).await;
        assert_eq!(paths(&found), vec!["/o7"], "CTE, LIMIT {limit}");
    }
}

/// The plan shows why: the index scan under the join is unbounded, the LIMIT
/// sits above the join.
#[tokio::test]
async fn a_semi_join_on_a_parent_path_returns_the_match() {
    let (storage, _dir) = setup().await;
    let sys = engine(&storage);
    fixture(&sys).await;

    let forms = vec![
        ("IN subquery, no LIMIT", unlimited(in_sql(1))),
        ("IN subquery, LIMIT 1", in_sql(1)),
        ("IN subquery, LIMIT 50", in_sql(50)),
    ];
    check_forms(&sys, &forms, "/o7/s1").await;
}

#[tokio::test]
async fn the_index_scan_under_a_join_carries_no_limit() {
    let (storage, _dir) = setup().await;
    let sys = engine(&storage);
    fixture(&sys).await;

    for sql in [join_sql(1), cte_sql(1)] {
        let plan = plan_of(&rows(&sys, &format!("EXPLAIN {sql}")).await);
        assert!(
            plan.contains("PropertyIndexScan: status=paid"),
            "the fixture must reach the property index\n{sql}\n{plan}"
        );
        assert!(
            !plan.contains("status=paid limit="),
            "the join's input must not be bounded by the LIMIT above the join\n{sql}\n{plan}"
        );
    }
}

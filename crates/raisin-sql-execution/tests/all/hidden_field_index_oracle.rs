//! An index never answers for a field the caller may not read.
//!
//! A grant's `except_fields` / `fields` hide properties on the ROW, after row-
//! level security; indexes are built from the WHOLE node. A scan that serves a
//! predicate from an index — and therefore drops it from the residual filter —
//! used to emit the row whenever the index matched, so a caller could test a
//! hidden value: `WHERE node_type = T AND properties->>'holder_email' = $1`
//! returned the row (with `holder_email` masked) for the right address and
//! nothing for a wrong one. Measured live through a compound index on a ticket
//! type; the same shape existed for property ranges, `REFERENCES`, `COUNT(*)`
//! over a property and an ORDER BY served from the property-order index.
//!
//! Every test runs the same query three ways: as the system (the index is
//! used and the row exists), as a reader allowed to see the field (the row
//! comes back), and as a reader whose grant hides the field (nothing).

use futures::StreamExt;
use raisin_models::auth::AuthContext;
use raisin_models::nodes::properties::schema::{
    CompoundColumnType, CompoundIndexColumn, CompoundIndexDefinition,
};
use raisin_models::nodes::properties::{PropertyValue, RaisinReference};
use raisin_models::nodes::Node;
use raisin_models::permissions::{Operation, Permission, ResolvedPermissions};
use raisin_models::workspace::Workspace;
use raisin_sql_execution::{QueryEngine, StaticCatalog};
use raisin_storage::{
    BranchRepository, BranchScope, CommitMetadata, CreateNodeOptions, NodeRepository,
    NodeTypeRepository, RepoScope, Storage, StorageScope, WorkspaceRepository,
};
use std::collections::HashMap;
use std::sync::Arc;
use tempfile::TempDir;

use super::compound_index_hierarchy::typed;

const TENANT: &str = "t_hidden_oracle";
const BRANCH: &str = "main";
const WS: &str = "ws";
const TICKET: &str = "test:Ticket";
const EMAIL: &str = "holder@example.test";

type Engine = QueryEngine<raisin_rocksdb::RocksDBStorage>;

fn column(property: &str) -> CompoundIndexColumn {
    CompoundIndexColumn {
        property: property.to_string(),
        column_type: CompoundColumnType::String,
        ascending: None,
    }
}

/// `(holder_email, event_path)`: the shape of the live finding.
fn by_holder() -> CompoundIndexDefinition {
    CompoundIndexDefinition {
        name: "ticket_holder_event".to_string(),
        columns: vec![column("holder_email"), column("event_path")],
        has_order_column: false,
        owner: None,
    }
}

/// `(event_path, holder_email)`: a VISIBLE leading column with the hidden one
/// behind it. A prefix query on the visible column must keep the row.
fn by_event() -> CompoundIndexDefinition {
    CompoundIndexDefinition {
        name: "ticket_event_holder".to_string(),
        columns: vec![column("event_path"), column("holder_email")],
        has_order_column: false,
        owner: None,
    }
}

fn reader(except: &[&str]) -> AuthContext {
    let mut grant = Permission::new("/**", vec![Operation::Read]).with_workspace(WS);
    if !except.is_empty() {
        grant = grant.with_except_fields(except.iter().map(|s| s.to_string()).collect());
    }
    AuthContext::for_user("door").with_permissions(ResolvedPermissions {
        user_id: "door".into(),
        email: None,
        direct_roles: vec![],
        group_roles: vec![],
        effective_roles: vec![],
        groups: vec![],
        permissions: vec![grant],
        is_system_admin: false,
        home: None,
        resolved_at: Some(std::time::Instant::now()),
    })
}

struct Fixture {
    storage: Arc<raisin_rocksdb::RocksDBStorage>,
    repo: String,
    _tmp: TempDir,
}

impl Fixture {
    fn engine(&self, auth: Option<AuthContext>) -> Engine {
        let mut catalog = StaticCatalog::default_nodes_schema();
        catalog.register_workspace(WS.to_string());
        let engine = QueryEngine::new(
            self.storage.clone(),
            TENANT.to_string(),
            self.repo.clone(),
            BRANCH.to_string(),
        )
        .with_catalog(Arc::new(catalog));
        match auth {
            Some(auth) => engine.with_auth(auth),
            None => engine,
        }
    }

    async fn paths(&self, auth: Option<AuthContext>, sql: &str) -> Vec<String> {
        let engine = self.engine(auth);
        let mut stream = engine
            .execute(sql)
            .await
            .unwrap_or_else(|e| panic!("SQL failed [{sql}]: {e}"));
        let mut out = Vec::new();
        while let Some(row) = stream.next().await {
            let row = row.unwrap_or_else(|e| panic!("row [{sql}]: {e}"));
            if let Some(PropertyValue::String(p)) = row
                .columns
                .iter()
                .find(|(k, _)| k.rsplit('.').next() == Some("path"))
                .map(|(_, v)| v.clone())
            {
                out.push(p);
            }
        }
        out
    }

    async fn count(&self, auth: Option<AuthContext>, sql: &str) -> i64 {
        let engine = self.engine(auth);
        let mut stream = engine
            .execute(sql)
            .await
            .unwrap_or_else(|e| panic!("SQL failed [{sql}]: {e}"));
        let row = stream.next().await.expect("one row").expect("decode");
        match row.columns.into_iter().next().map(|(_, v)| v) {
            Some(PropertyValue::Integer(n)) => n,
            other => panic!("COUNT(*) must be an integer, got {other:?}"),
        }
    }

    async fn explain(&self, sql: &str) -> String {
        let engine = self.engine(None);
        let mut stream = engine
            .execute(&format!("EXPLAIN {sql}"))
            .await
            .expect("explain");
        let row = stream.next().await.expect("row").expect("decode");
        match row.columns.get("QUERY PLAN") {
            Some(PropertyValue::String(p)) => p.clone(),
            other => panic!("unexpected EXPLAIN output: {other:?}"),
        }
    }

    /// The three readings of one query: system, a reader who may see the
    /// field, a reader whose grant hides it.
    async fn three(&self, sql: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
        (
            self.paths(None, sql).await,
            self.paths(Some(reader(&[])), sql).await,
            self.paths(Some(reader(&["holder_email", "buyer"])), sql)
                .await,
        )
    }
}

async fn fixture(repo: &str) -> Fixture {
    let tmp = TempDir::new().expect("temp dir");
    let storage = Arc::new(raisin_rocksdb::RocksDBStorage::new(tmp.path()).expect("storage"));
    let _ = storage
        .branches()
        .create_branch(TENANT, repo, BRANCH, "test", None, None, false, false)
        .await;
    storage
        .node_types()
        .upsert(
            BranchScope::new(TENANT, repo, BRANCH),
            typed(TICKET, Some(vec![by_holder(), by_event()])),
            CommitMetadata::system("seed"),
        )
        .await
        .expect("node type");
    storage
        .workspaces()
        .put(RepoScope::new(TENANT, repo), Workspace::new(WS.to_string()))
        .await
        .expect("workspace");

    let scope = StorageScope::new(TENANT, repo, BRANCH, WS);
    let opts = || CreateNodeOptions {
        validate_parent_allows_child: false,
        validate_workspace_allows_type: false,
        ..Default::default()
    };
    let person = Node {
        id: "p1".into(),
        path: "/p1".into(),
        name: "p1".into(),
        parent: Some("/".into()),
        node_type: TICKET.into(),
        ..Default::default()
    };
    storage
        .nodes()
        .create(scope, person, opts())
        .await
        .expect("person");

    let mut props = HashMap::new();
    props.insert("code".into(), PropertyValue::String("TICKET-1".into()));
    props.insert("holder_email".into(), PropertyValue::String(EMAIL.into()));
    props.insert("event_path".into(), PropertyValue::String("/e".into()));
    props.insert(
        "buyer".into(),
        PropertyValue::Reference(RaisinReference {
            id: "p1".into(),
            workspace: WS.into(),
            path: "/p1".into(),
        }),
    );
    let ticket = Node {
        id: "t1".into(),
        path: "/t1".into(),
        name: "t1".into(),
        parent: Some("/".into()),
        node_type: TICKET.into(),
        properties: props,
        ..Default::default()
    };
    storage
        .nodes()
        .create(scope, ticket, opts())
        .await
        .expect("ticket");

    raisin_rocksdb::management::async_indexing::rebuild_indexes(
        &*storage,
        TENANT,
        repo,
        BRANCH,
        WS,
        raisin_storage::IndexType::Compound,
    )
    .await
    .expect("build the compound indexes");

    Fixture {
        storage,
        repo: repo.to_string(),
        _tmp: tmp,
    }
}

#[tokio::test]
async fn a_compound_index_does_not_match_a_hidden_equality() {
    let f = fixture("r_compound_eq").await;
    let sql = format!(
        "SELECT path FROM {WS} WHERE node_type = '{TICKET}' AND properties->>'holder_email' = '{EMAIL}'"
    );
    let plan = f.explain(&sql).await;
    assert!(
        plan.contains("CompoundIndexScan: ticket_holder_event"),
        "{plan}"
    );

    let (system, allowed, hidden) = f.three(&sql).await;
    assert_eq!(system, vec!["/t1"]);
    assert_eq!(
        allowed,
        vec!["/t1"],
        "a reader who may see the field finds it"
    );
    assert!(
        hidden.is_empty(),
        "a hidden field must not match: {hidden:?}"
    );

    // Both columns bound: still the hidden one decides.
    let both = format!(
        "SELECT path FROM {WS} WHERE node_type = '{TICKET}' AND properties->>'holder_email' = '{EMAIL}' \
         AND properties->>'event_path' = '/e'"
    );
    assert!(f.three(&both).await.2.is_empty());
}

#[tokio::test]
async fn a_visible_prefix_keeps_its_row_when_a_later_column_is_hidden() {
    let f = fixture("r_compound_prefix").await;
    let sql = format!(
        "SELECT path FROM {WS} WHERE node_type = '{TICKET}' AND properties->>'event_path' = '/e'"
    );
    let plan = f.explain(&sql).await;
    assert!(
        plan.contains("CompoundIndexScan: ticket_event_holder"),
        "{plan}"
    );
    let (system, allowed, hidden) = f.three(&sql).await;
    assert_eq!(system, vec!["/t1"]);
    assert_eq!(allowed, vec!["/t1"]);
    assert_eq!(hidden, vec!["/t1"], "only the bound columns are judged");
}

#[tokio::test]
async fn a_range_on_a_hidden_property_matches_nothing() {
    let f = fixture("r_range").await;
    let sql = format!(
        "SELECT path FROM {WS} WHERE properties->>'holder_email' >= 'h' AND properties->>'holder_email' < 'i'"
    );
    let plan = f.explain(&sql).await;
    assert!(plan.contains("PropertyRangeScan"), "{plan}");
    let (system, allowed, hidden) = f.three(&sql).await;
    assert_eq!(system, vec!["/t1"]);
    assert_eq!(allowed, vec!["/t1"]);
    assert!(
        hidden.is_empty(),
        "bisecting a range would read the hidden value: {hidden:?}"
    );
}

#[tokio::test]
async fn references_held_only_in_a_hidden_property_are_not_found() {
    let f = fixture("r_refs").await;
    let sql = format!("SELECT path FROM {WS} WHERE REFERENCES('{WS}:/p1')");
    let plan = f.explain(&sql).await;
    assert!(plan.contains("ReferenceIndexScan"), "{plan}");
    let (system, allowed, hidden) = f.three(&sql).await;
    assert_eq!(system, vec!["/t1"]);
    assert_eq!(allowed, vec!["/t1"]);
    assert!(
        hidden.is_empty(),
        "the reference lives in a hidden property: {hidden:?}"
    );
}

#[tokio::test]
async fn a_count_over_a_hidden_property_counts_nothing() {
    let f = fixture("r_count").await;
    for sql in [
        format!("SELECT COUNT(*) FROM {WS} WHERE properties->>'holder_email' = '{EMAIL}'"),
        format!(
            "SELECT COUNT(*) FROM {WS} WHERE node_type = '{TICKET}' AND properties->>'holder_email' = '{EMAIL}'"
        ),
    ] {
        assert_eq!(f.count(None, &sql).await, 1, "{sql}");
        assert_eq!(f.count(Some(reader(&[])), &sql).await, 1, "{sql}");
        assert_eq!(f.count(Some(reader(&["holder_email"])), &sql).await, 0, "{sql}");
    }
}

#[tokio::test]
async fn an_order_served_by_the_index_does_not_rank_by_a_hidden_value() {
    let f = fixture("r_order").await;
    let sql = format!("SELECT path FROM {WS} ORDER BY properties->>'holder_email' LIMIT 5");
    let plan = f.explain(&sql).await;
    if !plan.contains("PropertyOrderScan") {
        // The planner chose to sort rows: the masked value sorts as NULL,
        // which tells nothing. Nothing for this test to pin.
        return;
    }
    let (system, allowed, hidden) = f.three(&sql).await;
    assert_eq!(system, vec!["/t1"]);
    assert_eq!(allowed, vec!["/t1"]);
    assert!(
        hidden.is_empty(),
        "an index-order position ranks the hidden value: {hidden:?}"
    );
}

#[tokio::test]
async fn the_row_itself_still_carries_the_visible_fields() {
    let f = fixture("r_row").await;
    let sql = format!(
        "SELECT path FROM {WS} WHERE node_type = '{TICKET}' AND properties->>'code' = 'TICKET-1'"
    );
    let (_, _, hidden) = f.three(&sql).await;
    assert_eq!(hidden, vec!["/t1"], "a visible field still finds the row");
}

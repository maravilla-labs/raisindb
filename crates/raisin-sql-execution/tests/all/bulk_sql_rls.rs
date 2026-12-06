//! Security regression: a complex/compound-WHERE SQL UPDATE routes through the
//! BULK update path. That path must enforce Row-Level Security against the
//! caller's `AuthContext` — a restricted user may modify rows they own and must
//! be blocked from rows they do not. This guards the async bulk-SQL executor,
//! which runs deferred bulk writes under the submitter's captured identity (NOT
//! system); the RLS enforcement it relies on lives in this write path.

use futures::StreamExt;
use raisin_models::auth::AuthContext;
use raisin_models::nodes::properties::PropertyValue;
use raisin_models::permissions::{Operation, Permission, ResolvedPermissions};
use raisin_sql_execution::{QueryEngine, StaticCatalog};
use raisin_storage::{
    BranchRepository, NodeTypeRepository, RepoScope, Storage, WorkspaceRepository,
};
use std::sync::Arc;
use tempfile::TempDir;

const TENANT: &str = "test_tenant";
const REPO: &str = "test_repo";
const BRANCH: &str = "main";
const WS: &str = "items";

async fn create_test_storage() -> (Arc<raisin_rocksdb::RocksDBStorage>, TempDir) {
    let temp_dir = TempDir::new().expect("temp dir");
    let storage = raisin_rocksdb::RocksDBStorage::new(temp_dir.path()).expect("storage");
    let _ = storage
        .branches()
        .create_branch(TENANT, REPO, BRANCH, "test-user", None, None, false, false)
        .await;
    (Arc::new(storage), temp_dir)
}

fn catalog() -> Arc<StaticCatalog> {
    let mut catalog = StaticCatalog::default_nodes_schema();
    catalog.register_workspace(WS.to_string());
    Arc::new(catalog)
}

/// A non-admin user that may only read/update nodes whose `owner` property
/// matches their own id (the canonical differential-RLS shape).
fn owner_scoped_user(user: &str) -> AuthContext {
    AuthContext::for_user(user).with_permissions(ResolvedPermissions {
        user_id: user.to_string(),
        email: Some(format!("{user}@test.com")),
        direct_roles: vec![],
        group_roles: vec![],
        effective_roles: vec![],
        groups: vec![],
        permissions: vec![
            Permission::new("/**", vec![Operation::Read, Operation::Update])
                .with_condition("node.owner == auth.user_id".to_string()),
        ],
        is_system_admin: false,
        home: None,
        resolved_at: Some(std::time::Instant::now()),
    })
}

fn engine(
    storage: &Arc<raisin_rocksdb::RocksDBStorage>,
    auth: AuthContext,
) -> QueryEngine<raisin_rocksdb::RocksDBStorage> {
    QueryEngine::new(storage.clone(), TENANT, REPO, BRANCH)
        .with_catalog(catalog())
        .with_auth(auth)
}

/// Execute a statement, draining the stream; panics on any error.
async fn exec(engine: &QueryEngine<raisin_rocksdb::RocksDBStorage>, sql: &str) {
    let mut stream = engine
        .execute(sql)
        .await
        .unwrap_or_else(|e| panic!("SQL failed [{sql}]: {e}"));
    while let Some(row) = stream.next().await {
        row.unwrap_or_else(|e| panic!("row error [{sql}]: {e}"));
    }
}

/// Execute a statement that is expected to be denied; swallow any error so the
/// test can assert on the resulting (unchanged) state instead.
async fn try_exec(engine: &QueryEngine<raisin_rocksdb::RocksDBStorage>, sql: &str) {
    if let Ok(mut stream) = engine.execute(sql).await {
        while let Some(row) = stream.next().await {
            if row.is_err() {
                break;
            }
        }
    }
}

/// Read a node's `status` property via a (system) engine that sees every row.
async fn status(
    engine: &QueryEngine<raisin_rocksdb::RocksDBStorage>,
    path: &str,
) -> Option<String> {
    let sql =
        format!("SELECT properties->>'status'::String AS status FROM items WHERE path = '{path}'");
    let mut stream = engine.execute(&sql).await.expect("status select");
    while let Some(row) = stream.next().await {
        let row = row.expect("status row");
        if let Some(PropertyValue::String(s)) = row.columns.get("status") {
            return Some(s.clone());
        }
    }
    None
}

/// The workspace, the node type and two items (alice's, bob's), written as system.
async fn seeded() -> (Arc<raisin_rocksdb::RocksDBStorage>, TempDir) {
    let (storage, td) = create_test_storage().await;
    storage
        .workspaces()
        .put(
            RepoScope::new(TENANT, REPO),
            raisin_models::workspace::Workspace::new(WS.to_string()),
        )
        .await
        .expect("create workspace");
    storage
        .node_types()
        .create(
            raisin_storage::BranchScope::new(TENANT, REPO, BRANCH),
            serde_json::from_value(serde_json::json!({ "name": "test:Item" })).expect("nodetype"),
            raisin_storage::CommitMetadata {
                message: "test".to_string(),
                actor: "test".to_string(),
                is_system: true,
            },
        )
        .await
        .expect("create nodetype");

    // Admin (system) seeds two items owned by different users. System bypasses RLS.
    let admin = engine(&storage, AuthContext::system());
    exec(
        &admin,
        "INSERT INTO items (id, path, node_type, properties) VALUES \
         ('a','/alice-item','test:Item','{\"owner\":\"alice\",\"status\":\"active\"}'::JSONB)",
    )
    .await;
    exec(
        &admin,
        "INSERT INTO items (id, path, node_type, properties) VALUES \
         ('b','/bob-item','test:Item','{\"owner\":\"bob\",\"status\":\"active\"}'::JSONB)",
    )
    .await;

    (storage, td)
}

#[tokio::test]
async fn bulk_update_enforces_rls_for_restricted_user() {
    let (storage, _td) = seeded().await;
    let admin = engine(&storage, AuthContext::system());
    // Restricted user "alice": owner-scoped read/update only.
    let alice = engine(&storage, owner_scoped_user("alice"));

    // ---- Permitted: alice updates the row she owns (compound WHERE -> bulk path).
    exec(
        &alice,
        "UPDATE items SET properties = properties || '{\"status\":\"updated-by-alice\"}'::jsonb \
         WHERE path = '/alice-item' AND properties->>'owner'::String = 'alice'",
    )
    .await;
    assert_eq!(
        status(&admin, "/alice-item").await.as_deref(),
        Some("updated-by-alice"),
        "alice must be able to update the row she owns"
    );

    // ---- Denied: alice tries to update bob's row (same compound/bulk shape).
    // Whether the bulk path returns 0 matches or errors closed, the row must be
    // untouched — RLS must not be silently bypassed on the async/bulk path.
    try_exec(
        &alice,
        "UPDATE items SET properties = properties || '{\"status\":\"hacked-by-alice\"}'::jsonb \
         WHERE path = '/bob-item' AND properties->>'owner'::String = 'bob'",
    )
    .await;
    assert_eq!(
        status(&admin, "/bob-item").await.as_deref(),
        Some("active"),
        "alice must NOT be able to update a row owned by bob"
    );

    // ---- Control: the EXACT same UPDATE succeeds for bob (the owner). This
    // proves alice's failure above was RLS denial, not a non-matching WHERE.
    let bob = engine(&storage, owner_scoped_user("bob"));
    exec(
        &bob,
        "UPDATE items SET properties = properties || '{\"status\":\"updated-by-bob\"}'::jsonb \
         WHERE path = '/bob-item' AND properties->>'owner'::String = 'bob'",
    )
    .await;
    assert_eq!(
        status(&admin, "/bob-item").await.as_deref(),
        Some("updated-by-bob"),
        "bob (the owner) must be able to update his own row via the same statement"
    );
}

/// An engine whose async bulk routing is live: the registrar counts the
/// statements it was handed (and runs none of them).
fn routed_engine(
    storage: &Arc<raisin_rocksdb::RocksDBStorage>,
    auth: AuthContext,
    jobs: Arc<std::sync::atomic::AtomicUsize>,
) -> QueryEngine<raisin_rocksdb::RocksDBStorage> {
    let registrar: raisin_sql_execution::JobRegistrarCallback =
        Arc::new(move |_sql: String, _actor: String| {
            jobs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok("job-1".to_string()) })
        });
    engine(storage, auth).with_job_registrar(registrar)
}

async fn exec_params(
    engine: &QueryEngine<raisin_rocksdb::RocksDBStorage>,
    sql: &str,
    params: &[serde_json::Value],
) {
    let mut stream = engine
        .execute_batch_with_params(sql, params, &raisin_sql::format_param_value)
        .await
        .unwrap_or_else(|e| panic!("SQL failed [{sql}]: {e}"));
    while let Some(row) = stream.next().await {
        row.unwrap_or_else(|e| panic!("row error [{sql}]: {e}"));
    }
}

/// `markAsRead` in the SDK: `UPDATE … WHERE path = $1 AND node_type = '…'`. It
/// went to a background job that, for a person's token, never wrote anything.
/// Pinned to one path, it runs now, under the caller's RLS — as does the plain
/// `WHERE path = $1` form.
#[tokio::test]
async fn a_pinned_update_by_an_rls_caller_applies_at_once() {
    let (storage, _td) = seeded().await;
    let admin = engine(&storage, AuthContext::system());
    let jobs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let alice = routed_engine(&storage, owner_scoped_user("alice"), jobs.clone());

    exec_params(
        &alice,
        "UPDATE items SET properties = properties || '{\"status\":\"read-typed\"}'::jsonb \
         WHERE path = $1 AND node_type = 'test:Item'",
        &[serde_json::json!("/alice-item")],
    )
    .await;
    assert_eq!(
        status(&admin, "/alice-item").await.as_deref(),
        Some("read-typed")
    );

    exec_params(
        &alice,
        "UPDATE items SET properties = properties || '{\"status\":\"read-plain\"}'::jsonb \
         WHERE path = $1",
        &[serde_json::json!("/alice-item")],
    )
    .await;
    assert_eq!(
        status(&admin, "/alice-item").await.as_deref(),
        Some("read-plain")
    );

    // A filter that pins nothing, from an RLS caller: also now, also RLS-bound.
    exec_params(
        &alice,
        "UPDATE items SET properties = properties || '{\"status\":\"swept\"}'::jsonb \
         WHERE node_type = 'test:Item'",
        &[],
    )
    .await;
    assert_eq!(
        status(&admin, "/alice-item").await.as_deref(),
        Some("swept")
    );
    assert_eq!(
        status(&admin, "/bob-item").await.as_deref(),
        Some("active"),
        "RLS still holds on the synchronous bulk path"
    );

    // The pinned form never needs a job, even for a caller that bypasses RLS.
    let system = routed_engine(&storage, AuthContext::system(), jobs.clone());
    exec_params(
        &system,
        "UPDATE items SET properties = properties || '{\"status\":\"by-system\"}'::jsonb \
         WHERE path = $1 AND node_type = 'test:Item'",
        &[serde_json::json!("/bob-item")],
    )
    .await;
    assert_eq!(
        status(&admin, "/bob-item").await.as_deref(),
        Some("by-system")
    );
    assert_eq!(
        jobs.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "nothing above was deferred"
    );

    // A wide statement from a system caller still goes to a job.
    exec_params(
        &system,
        "UPDATE items SET properties = properties || '{\"status\":\"later\"}'::jsonb \
         WHERE node_type = 'test:Item'",
        &[],
    )
    .await;
    assert_eq!(jobs.load(std::sync::atomic::Ordering::SeqCst), 1);
}

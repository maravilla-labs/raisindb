//! The node-development changeset judges a copy node by node (every node of
//! the subtree readable, creatable at its new path, its keys covered: the copy
//! itself is the storage layer's and writes all of them), and refuses moving a
//! user, group or role for anyone but the system or a system administrator.

use std::collections::HashMap;
use std::sync::Arc;

use raisin_context::RepositoryConfig;
use raisin_core::services::node_dev::{
    ChangeOp, ChangesetRequest, CommitOutcome, DevScope, NodeDevService, Target, WorkRoot,
};
use raisin_core::services::workspace_service::WorkspaceService;
use raisin_models::auth::AuthContext;
use raisin_models::nodes::types::node_type::NodeType;
use raisin_models::permissions::{Operation, Permission, ResolvedPermissions};
use raisin_models::workspace::Workspace;
use raisin_rocksdb::{RocksDBConfig, RocksDBStorage};
use raisin_storage::scope::{BranchScope, StorageScope};
use raisin_storage::{
    BranchRepository, CommitMetadata, NodeRepository, NodeTypeRepository, RegistryRepository,
    RepositoryManagementRepository, Storage,
};
use serde_json::{json, Map, Value};
use tempfile::TempDir;

const TENANT: &str = "ndr";
const REPO: &str = "repo";
const CONTENT: &str = "content";
const ACL: &str = "raisin:access_control";

async fn setup(dir: &TempDir) -> Arc<RocksDBStorage> {
    let mut config = RocksDBConfig::default();
    config.path = dir.path().to_path_buf();
    let storage = Arc::new(RocksDBStorage::with_config(config).unwrap());
    storage
        .registry()
        .register_tenant(TENANT, HashMap::new())
        .await
        .unwrap();
    storage
        .repository_management()
        .create_repository(
            TENANT,
            REPO,
            RepositoryConfig {
                default_language: "en".to_string(),
                supported_languages: vec!["en".to_string()],
                locale_fallback_chains: HashMap::new(),
                default_branch: "main".to_string(),
                description: None,
                tags: HashMap::new(),
                localized_names: Default::default(),
            },
        )
        .await
        .unwrap();
    storage
        .branches()
        .create_branch(TENANT, REPO, "main", "system", None, None, false, false)
        .await
        .unwrap();
    for t in ["raisin:Folder", "raisin:Role", "raisin:Node"] {
        let nt: NodeType = serde_json::from_value(json!({
            "name": t, "strict": false, "allowed_children": ["*"]
        }))
        .unwrap();
        storage
            .node_types()
            .upsert(
                BranchScope::new(TENANT, REPO, "main"),
                nt,
                CommitMetadata::system("seed"),
            )
            .await
            .unwrap();
    }
    for ws in [CONTENT, ACL, "raisin:system"] {
        let mut w = Workspace::new(ws.to_string());
        w.config.default_branch = "main".to_string();
        WorkspaceService::new(storage.clone())
            .put(TENANT, REPO, w)
            .await
            .unwrap();
    }
    storage
}

fn scope() -> DevScope {
    DevScope::new(TENANT, REPO, "main")
}

fn create(node_type: &str, path: &str, props: Value) -> ChangeOp {
    let properties: Map<String, Value> = props.as_object().cloned().unwrap_or_default();
    ChangeOp::Create {
        workspace: None,
        path: path.to_string(),
        node_type: node_type.to_string(),
        archetype: None,
        properties,
    }
}

fn req(ws: &str, ops: Vec<ChangeOp>) -> ChangesetRequest {
    ChangesetRequest {
        roots: vec![WorkRoot::workspace(ws)],
        ops,
        ..ChangesetRequest::default()
    }
}

fn user(permissions: Vec<Permission>) -> AuthContext {
    AuthContext::for_user("u").with_permissions(ResolvedPermissions {
        user_id: "u".to_string(),
        email: None,
        direct_roles: vec![],
        group_roles: vec![],
        effective_roles: vec![],
        groups: vec![],
        permissions,
        is_system_admin: false,
        home: None,
        resolved_at: None,
    })
}

fn all_ops() -> Vec<Operation> {
    vec![
        Operation::Create,
        Operation::Read,
        Operation::Update,
        Operation::Delete,
    ]
}

async fn seed(svc: &NodeDevService<RocksDBStorage>, ws: &str, ops: Vec<ChangeOp>) {
    match svc
        .apply(&scope(), &AuthContext::system(), req(ws, ops))
        .await
        .unwrap()
    {
        CommitOutcome::Committed { .. } => {}
        CommitOutcome::Conflict { conflicts, .. } => panic!("seed conflict: {conflicts:?}"),
    }
}

async fn exists(storage: &RocksDBStorage, ws: &str, path: &str) -> bool {
    storage
        .nodes()
        .get_by_path(StorageScope::new(TENANT, REPO, "main", ws), path, None)
        .await
        .unwrap()
        .is_some()
}

fn copy(source: &str, to_parent: &str, name: &str) -> ChangeOp {
    ChangeOp::Copy {
        source: Target::path(source),
        to_parent: Target::path(to_parent),
        new_name: Some(name.to_string()),
    }
}

#[tokio::test]
async fn a_copy_checks_every_node_it_writes() {
    let dir = TempDir::new().unwrap();
    let storage = setup(&dir).await;
    let svc = NodeDevService::new(storage.clone());
    seed(
        &svc,
        CONTENT,
        vec![
            create("raisin:Folder", "/src", json!({})),
            create("raisin:Folder", "/src/secret", json!({"code": "x"})),
            create("raisin:Folder", "/dst", json!({})),
        ],
    )
    .await;

    // The root is readable, its child is not: the copy is refused, nothing written.
    let reader = user(vec![
        Permission::new("/src", vec![Operation::Read]),
        Permission::new("/dst/**", all_ops()),
        Permission::new("/dst", vec![Operation::Read]),
    ]);
    let err = svc
        .apply(
            &scope(),
            &reader,
            req(CONTENT, vec![copy("/src", "/dst", "c1")]),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "forbidden", "{err:?}");
    assert!(!exists(&storage, CONTENT, "/dst/c1").await);

    // Everything readable, but the create grant does not cover the child's key.
    let limited = user(vec![
        Permission::new("/src", vec![Operation::Read]),
        Permission::new("/src/**", vec![Operation::Read]),
        Permission::new("/dst", vec![Operation::Read]),
        Permission::new("/dst/**", all_ops()).with_fields(vec!["title".to_string()]),
    ]);
    let err = svc
        .apply(
            &scope(),
            &limited,
            req(CONTENT, vec![copy("/src", "/dst", "c2")]),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "forbidden", "{err:?}");
    assert!(!exists(&storage, CONTENT, "/dst/c2").await);

    // With the grants for every node, the copy goes through.
    let full = user(vec![
        Permission::new("/src", vec![Operation::Read]),
        Permission::new("/src/**", vec![Operation::Read]),
        Permission::new("/dst", vec![Operation::Read]),
        Permission::new("/dst/**", all_ops()),
    ]);
    let out = svc
        .apply(
            &scope(),
            &full,
            req(CONTENT, vec![copy("/src", "/dst", "c3")]),
        )
        .await
        .unwrap();
    assert!(matches!(out, CommitOutcome::Committed { .. }));
    assert!(exists(&storage, CONTENT, "/dst/c3/secret").await);
}

#[tokio::test]
async fn a_role_is_moved_or_renamed_only_by_an_administrator() {
    let dir = TempDir::new().unwrap();
    let storage = setup(&dir).await;
    let svc = NodeDevService::new(storage.clone());
    seed(
        &svc,
        ACL,
        vec![
            create("raisin:Folder", "/roles", json!({})),
            create(
                "raisin:Role",
                "/roles/editor",
                json!({"role_id": "editor", "permissions": []}),
            ),
        ],
    )
    .await;
    // A grant that covers update and create everywhere in the workspace.
    let manager = user(vec![
        Permission::new("/**", all_ops()),
        Permission::new("/", all_ops()),
    ]);
    for op in [
        ChangeOp::Rename {
            target: Target::path("/roles/editor"),
            new_name: "admin".to_string(),
            expected_revision: None,
        },
        ChangeOp::Move {
            target: Target::path("/roles/editor"),
            to_parent: Target::path("/"),
            new_name: None,
            expected_revision: None,
        },
    ] {
        let err = svc
            .apply(&scope(), &manager, req(ACL, vec![op]))
            .await
            .unwrap_err();
        assert_eq!(err.code, "forbidden", "{err:?}");
    }
    assert!(exists(&storage, ACL, "/roles/editor").await);

    // The system still renames it.
    let out = svc
        .apply(
            &scope(),
            &AuthContext::system(),
            req(
                ACL,
                vec![ChangeOp::Rename {
                    target: Target::path("/roles/editor"),
                    new_name: "editors".to_string(),
                    expected_revision: None,
                }],
            ),
        )
        .await
        .unwrap();
    assert!(matches!(out, CommitOutcome::Committed { .. }));
    assert!(exists(&storage, ACL, "/roles/editors").await);
}

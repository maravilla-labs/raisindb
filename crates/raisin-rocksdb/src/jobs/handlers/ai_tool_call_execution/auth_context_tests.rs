//! A tool call runs under a context it can name, or not at all: never the
//! system by default (a function given no context runs without RLS).

use super::AIToolCallExecutionHandler;
use crate::RocksDBStorage;
use raisin_context::RepositoryConfig;
use raisin_models::nodes::properties::PropertyValue;
use raisin_models::nodes::Node;
use raisin_storage::{
    BranchRepository, CreateNodeOptions, NodeRepository, RegistryRepository,
    RepositoryManagementRepository, Storage, StorageScope,
};
use std::collections::HashMap;
use std::sync::Arc;

const T: &str = "tc-t";
const R: &str = "tc-r";
const B: &str = "main";
const CHATS: &str = "ai";

async fn storage() -> (tempfile::TempDir, Arc<RocksDBStorage>) {
    let dir = tempfile::tempdir().unwrap();
    let s = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
    s.registry()
        .register_tenant(T, HashMap::new())
        .await
        .unwrap();
    s.repository_management()
        .create_repository(
            T,
            R,
            RepositoryConfig {
                default_language: "en".into(),
                supported_languages: vec!["en".into()],
                locale_fallback_chains: HashMap::new(),
                default_branch: B.into(),
                description: None,
                tags: HashMap::new(),
                localized_names: Default::default(),
            },
        )
        .await
        .unwrap();
    s.branches()
        .create_branch(T, R, B, "system", None, None, false, false)
        .await
        .unwrap();
    (dir, s)
}

async fn seed(
    s: &RocksDBStorage,
    ws: &str,
    path: &str,
    node_type: &str,
    props: &[(&str, PropertyValue)],
) {
    let (parent, name) = path.rsplit_once('/').unwrap();
    let n = Node {
        id: nanoid::nanoid!(),
        name: name.into(),
        path: path.into(),
        parent: Some(if parent.is_empty() { "/" } else { parent }.into()),
        node_type: node_type.into(),
        properties: props
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
        created_by: Some("alice".into()),
        ..Default::default()
    };
    s.nodes()
        .create(
            StorageScope::new(T, R, B, ws),
            n,
            CreateNodeOptions {
                validate_schema: false,
                validate_parent_allows_child: false,
                validate_workspace_allows_type: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

fn agent_ref(path: &str) -> PropertyValue {
    PropertyValue::Object(HashMap::from([
        (
            "raisin:path".to_string(),
            PropertyValue::String(path.into()),
        ),
        (
            "raisin:workspace".to_string(),
            PropertyValue::String("functions".into()),
        ),
    ]))
}

async fn resolve(
    h: &AIToolCallExecutionHandler<RocksDBStorage>,
    tool_call: &str,
) -> Result<(), String> {
    h.resolve_auth_context_for_tool_call(T, R, B, CHATS, tool_call, None)
        .await
        .map(|_| ())
}

#[tokio::test]
async fn a_tool_call_that_cannot_name_its_agent_is_refused() {
    let (_dir, st) = storage().await;
    let h = AIToolCallExecutionHandler::new(st.clone());

    // No conversation in the path, and none at it.
    assert!(resolve(&h, "/x").await.is_err());
    assert!(resolve(&h, "/chats/missing/msg/call").await.is_err());

    // A conversation naming no agent.
    seed(&st, CHATS, "/c1", "raisin:Conversation", &[]).await;
    let err = resolve(&h, "/c1/msg/call").await.unwrap_err();
    assert!(err.contains("names no agent"), "{err}");

    // A conversation naming an agent that is not there.
    seed(
        &st,
        CHATS,
        "/c2",
        "raisin:Conversation",
        &[("agent_ref", agent_ref("/agents/gone"))],
    )
    .await;
    assert!(resolve(&h, "/c2/msg/call").await.is_err());

    // A node at the agent path that is not an agent, whatever it says.
    seed(
        &st,
        "functions",
        "/folder-bot",
        "raisin:Folder",
        &[("execution_context", PropertyValue::String("system".into()))],
    )
    .await;
    seed(
        &st,
        CHATS,
        "/c3",
        "raisin:Conversation",
        &[("agent_ref", agent_ref("/folder-bot"))],
    )
    .await;
    let err = resolve(&h, "/c3/msg/call").await.unwrap_err();
    assert!(err.contains("not an agent"), "{err}");

    // A real agent that says "system" still runs as the system.
    seed(
        &st,
        "functions",
        "/sys-bot",
        "raisin:AIAgent",
        &[("execution_context", PropertyValue::String("system".into()))],
    )
    .await;
    seed(
        &st,
        CHATS,
        "/c4",
        "raisin:Conversation",
        &[("agent_ref", agent_ref("/sys-bot"))],
    )
    .await;
    let ctx = h
        .resolve_auth_context_for_tool_call(T, R, B, CHATS, "/c4/msg/call", None)
        .await
        .unwrap();
    assert!(ctx.is_system);
}

#[tokio::test]
async fn a_tool_call_runs_only_a_function_of_the_functions_workspace() {
    let (_dir, st) = storage().await;
    let h = AIToolCallExecutionHandler::new(st);
    let r = |ws: &str| {
        HashMap::from([(
            "function_ref".to_string(),
            PropertyValue::Object(HashMap::from([
                (
                    "raisin:path".to_string(),
                    PropertyValue::String("/lib/tool".into()),
                ),
                (
                    "raisin:workspace".to_string(),
                    PropertyValue::String(ws.into()),
                ),
            ])),
        )])
    };
    assert!(h.resolve_function_ref(&r("functions")).is_ok());
    assert!(h.resolve_function_ref(&r("content")).is_err());
}

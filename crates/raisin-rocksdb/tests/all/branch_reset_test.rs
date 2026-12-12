// SPDX-License-Identifier: BSL-1.1
//! `reset_branch`: a branch takes another branch's data AND head together;
//! `set_head` no longer moves a head forward past the data; names that could
//! widen a key range are refused at create.

use raisin_context::RepositoryConfig;
use raisin_error::Result;
use raisin_models::nodes::types::archetype::Archetype;
use raisin_rocksdb::RocksDBStorage;
use raisin_storage::scope::BranchScope;
use raisin_storage::{
    ArchetypeRepository, BranchRepository, CommitMetadata, RegistryRepository,
    RepositoryManagementRepository, Storage,
};
use std::collections::HashMap;

const TENANT: &str = "test-tenant";
const REPO: &str = "test-repo";

fn commit() -> CommitMetadata {
    CommitMetadata {
        message: "test".to_string(),
        actor: "test-user".to_string(),
        is_system: false,
    }
}

fn archetype(name: &str) -> Archetype {
    serde_json::from_value(serde_json::json!({ "name": name })).unwrap()
}

async fn storage() -> Result<(RocksDBStorage, tempfile::TempDir)> {
    let dir = tempfile::tempdir().map_err(|e| raisin_error::Error::Backend(e.to_string()))?;
    let storage = RocksDBStorage::new(dir.path())?;
    storage
        .registry()
        .register_tenant(TENANT, HashMap::new())
        .await?;
    let config = RepositoryConfig {
        default_language: "en".to_string(),
        supported_languages: vec!["en".to_string()],
        locale_fallback_chains: HashMap::new(),
        default_branch: "main".to_string(),
        description: None,
        tags: HashMap::new(),
        localized_names: Default::default(),
    };
    storage
        .repository_management()
        .create_repository(TENANT, REPO, config)
        .await?;
    storage
        .branches()
        .create_branch(TENANT, REPO, "main", "u", None, None, false, false)
        .await?;
    Ok((storage, dir))
}

async fn has(s: &RocksDBStorage, branch: &str, name: &str) -> bool {
    s.archetypes()
        .get(BranchScope::new(TENANT, REPO, branch), name, None)
        .await
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn reset_takes_the_sources_data_and_head_and_drops_the_branchs_own_writes() -> Result<()> {
    let (s, _dir) = storage().await?;
    let main = BranchScope::new(TENANT, REPO, "main");
    s.archetypes()
        .create(main, archetype("t:Old"), commit())
        .await?;
    s.branches()
        .create_branch(
            TENANT,
            REPO,
            "agent_sandbox/h",
            "u",
            None,
            Some("main".into()),
            false,
            false,
        )
        .await?;
    // The sandbox writes something of its own; main moves on.
    let sandbox = BranchScope::new(TENANT, REPO, "agent_sandbox/h");
    s.archetypes()
        .create(sandbox, archetype("t:Trial"), commit())
        .await?;
    s.archetypes()
        .create(main, archetype("t:New"), commit())
        .await?;
    assert!(has(&s, "agent_sandbox/h", "t:Trial").await);
    assert!(!has(&s, "agent_sandbox/h", "t:New").await);

    let after = s
        .branches()
        .reset_branch(TENANT, REPO, "agent_sandbox/h", "main")
        .await?;

    let main_head = s
        .branches()
        .get_branch(TENANT, REPO, "main")
        .await?
        .unwrap()
        .head;
    assert_eq!(after.head, main_head);
    assert!(has(&s, "agent_sandbox/h", "t:Old").await);
    assert!(
        has(&s, "agent_sandbox/h", "t:New").await,
        "main's new state is in"
    );
    assert!(
        !has(&s, "agent_sandbox/h", "t:Trial").await,
        "the trial's write is gone"
    );
    let rec = s
        .branches()
        .get_branch(TENANT, REPO, "agent_sandbox/h")
        .await?
        .unwrap();
    assert_eq!(rec.created_by, "u");
    Ok(())
}

#[tokio::test]
async fn reset_refuses_protected_missing_and_self() -> Result<()> {
    let (s, _dir) = storage().await?;
    s.branches()
        .create_branch(
            TENANT,
            REPO,
            "keep",
            "u",
            None,
            Some("main".into()),
            true,
            false,
        )
        .await?;
    let b = s.branches();
    assert!(b.reset_branch(TENANT, REPO, "keep", "main").await.is_err());
    assert!(b.reset_branch(TENANT, REPO, "nope", "main").await.is_err());
    assert!(b.reset_branch(TENANT, REPO, "main", "nope").await.is_err());
    assert!(b.reset_branch(TENANT, REPO, "main", "main").await.is_err());
    Ok(())
}

#[tokio::test]
async fn set_head_refuses_to_move_forward_past_the_data_but_allows_back() -> Result<()> {
    let (s, _dir) = storage().await?;
    let main = BranchScope::new(TENANT, REPO, "main");
    s.branches()
        .create_branch(
            TENANT,
            REPO,
            "side",
            "u",
            None,
            Some("main".into()),
            false,
            false,
        )
        .await?;
    let side_head = s
        .branches()
        .get_branch(TENANT, REPO, "side")
        .await?
        .unwrap()
        .head;
    s.archetypes()
        .create(main, archetype("t:More"), commit())
        .await?;
    let main_head = s
        .branches()
        .get_branch(TENANT, REPO, "main")
        .await?
        .unwrap()
        .head;
    assert!(main_head > side_head);
    assert!(s
        .branches()
        .set_head(TENANT, REPO, "side", main_head)
        .await
        .is_err());
    assert_eq!(
        s.branches()
            .get_branch(TENANT, REPO, "side")
            .await?
            .unwrap()
            .head,
        side_head
    );
    s.branches()
        .set_head(TENANT, REPO, "side", side_head)
        .await?;
    Ok(())
}

#[tokio::test]
async fn names_with_separators_or_control_bytes_are_refused_at_create() -> Result<()> {
    let (s, _dir) = storage().await?;
    for bad in ["a\0b", "main\0", "x\x01", "line\nbreak", ""] {
        let r = s
            .branches()
            .create_branch(TENANT, REPO, bad, "u", None, None, false, false)
            .await;
        assert!(r.is_err(), "{bad:?} must be refused");
    }
    assert!(s
        .branches()
        .get_branch(TENANT, REPO, "main")
        .await?
        .is_some());
    Ok(())
}

#[tokio::test]
async fn an_agent_sandbox_head_cannot_be_moved_by_hand() -> Result<()> {
    let (s, _dir) = storage().await?;
    s.branches()
        .create_branch(
            TENANT,
            REPO,
            "agent_sandbox/h",
            "u",
            None,
            Some("main".into()),
            false,
            false,
        )
        .await?;
    let head = s
        .branches()
        .get_branch(TENANT, REPO, "agent_sandbox/h")
        .await?
        .unwrap()
        .head;
    assert!(s
        .branches()
        .set_head(TENANT, REPO, "agent_sandbox/h", head)
        .await
        .is_err());
    Ok(())
}

/// A replica applies a ResetBranch op against its OWN copy of the source and
/// ends with the origin's data and head; a replica whose source is behind the
/// op's revision refuses (and keeps what it had) instead of copying a source
/// that is missing entries.
#[tokio::test]
async fn a_replica_applying_a_reset_ends_with_the_sources_data() -> Result<()> {
    use raisin_replication::{OpType, Operation, VectorClock};
    use raisin_rocksdb::replication::OperationApplicator;
    use std::sync::Arc;

    let (s, _dir) = storage().await?;
    let main = BranchScope::new(TENANT, REPO, "main");
    s.archetypes()
        .create(main, archetype("t:Old"), commit())
        .await?;
    s.branches()
        .create_branch(
            TENANT,
            REPO,
            "agent_sandbox/h",
            "u",
            None,
            Some("main".into()),
            false,
            false,
        )
        .await?;
    let sandbox = BranchScope::new(TENANT, REPO, "agent_sandbox/h");
    s.archetypes()
        .create(sandbox, archetype("t:Trial"), commit())
        .await?;
    s.archetypes()
        .create(main, archetype("t:New"), commit())
        .await?;
    let main_head = s
        .branches()
        .get_branch(TENANT, REPO, "main")
        .await?
        .unwrap()
        .head;

    let applicator = OperationApplicator::new(
        s.db().clone(),
        s.event_bus(),
        Arc::new(s.branches_impl().clone()),
    );
    let mut record = s
        .branches()
        .get_branch(TENANT, REPO, "agent_sandbox/h")
        .await?
        .unwrap();
    let op = |head: raisin_hlc::HLC| {
        let mut record = record.clone();
        record.head = head;
        Operation {
            op_id: uuid::Uuid::new_v4(),
            op_seq: 1,
            cluster_node_id: "origin".to_string(),
            timestamp_ms: 0,
            vector_clock: VectorClock::new(),
            tenant_id: TENANT.to_string(),
            repo_id: REPO.to_string(),
            branch: "agent_sandbox/h".to_string(),
            op_type: OpType::ResetBranch {
                branch: record,
                from_branch: "main".to_string(),
            },
            revision: Some(head),
            actor: "system".to_string(),
            message: None,
            is_system: true,
            agent: None,
            acknowledged_by: Default::default(),
        }
    };

    // The origin reset to a revision this node's main has not reached.
    let ahead = raisin_hlc::HLC::new(main_head.timestamp_ms + 1_000_000, 0);
    assert!(applicator.apply_operation(&op(ahead)).await.is_err());
    assert!(
        has(&s, "agent_sandbox/h", "t:Trial").await,
        "refused: unchanged"
    );

    // At main's head it applies: data and head both follow.
    applicator.apply_operation(&op(main_head)).await?;
    record = s
        .branches()
        .get_branch(TENANT, REPO, "agent_sandbox/h")
        .await?
        .unwrap();
    assert_eq!(record.head, main_head);
    assert_eq!(record.created_from, Some(main_head));
    assert!(has(&s, "agent_sandbox/h", "t:Old").await);
    assert!(has(&s, "agent_sandbox/h", "t:New").await);
    assert!(!has(&s, "agent_sandbox/h", "t:Trial").await);
    Ok(())
}

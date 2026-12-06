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

//! Content-hash driven resync of built-in definitions into existing repositories.
//!
//! # Why this replaces the version gate
//!
//! The original startup resync (`nodetype_init::init_repository_nodetypes`) only
//! wrote a global NodeType into an existing repo when the YAML's `version:` field
//! was strictly greater than the version already registered there. Editing a
//! definition without also bumping that integer was a silent no-op for every
//! pre-existing tenant: new repos got the new schema, old repos kept the old one
//! and rejected writes carrying the new properties. That footgun cost a full
//! release cycle each time it was hit.
//!
//! This module gates on the **content hash** instead — the same hash
//! `check_pending_updates` already tracks — so any edit propagates, bump or no
//! bump. To keep that safe, changes are classified first: additive/relaxing
//! changes apply automatically, while breaking ones (property removed, type
//! changed, required added, …) are left pending for an explicit, forced admin
//! apply and surface in the admin console's system-updates view.

use super::apply::{apply_nodetype, apply_workspace};
use super::breaking_changes::{
    detect_nodetype_breaking_changes, detect_workspace_breaking_changes,
};
use super::merge::{
    merge_with_stored, non_breaking_merge, same_definition, stored_nodetype_matches,
};
use raisin_error::Result;
use raisin_models::nodes::types::NodeType;
use raisin_models::workspace::Workspace;
use raisin_storage::system_updates::{AppliedDefinition, ResourceType, SystemUpdateRepository};
use raisin_storage::{
    scope::{BranchScope, RepoScope},
    NodeTypeRepository, Storage, WorkspaceRepository,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// How aggressively the startup resync applies changed built-in definitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AutoApplyPolicy {
    /// Never write on startup. Changes are only ever recorded as pending and
    /// must be applied through the admin endpoint / console.
    Off,
    /// Apply changes that cannot invalidate existing data (new properties,
    /// relaxed constraints, …); leave breaking changes pending. Default.
    #[default]
    NonBreaking,
    /// Apply everything, including breaking changes. Use only when the
    /// deployment's data is known to tolerate the new schema.
    All,
}

/// What a resync pass did for one repository.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResyncOutcome {
    /// Definitions written and recorded as applied.
    pub applied: usize,
    /// Definitions that changed but were withheld (breaking under
    /// `NonBreaking`, or anything under `Off`).
    pub pending: usize,
    /// Definitions whose content hash already matched — no work done.
    pub unchanged: usize,
}

impl ResyncOutcome {
    fn merge(&mut self, other: ResyncOutcome) {
        self.applied += other.applied;
        self.pending += other.pending;
        self.unchanged += other.unchanged;
    }
}

/// Resync NodeType definitions into one repository, gated on content hash.
///
/// `definitions` is `(NodeType, content_hash)` as produced by
/// `nodetype_init::load_global_nodetypes_with_hashes` — or, once definition
/// overlays are in play, by the resolved definition stack.
pub async fn resync_nodetypes<S: Storage, R: SystemUpdateRepository>(
    storage: Arc<S>,
    system_update_repo: &R,
    tenant_id: &str,
    repo_id: &str,
    branch: &str,
    definitions: &[(NodeType, String)],
    policy: AutoApplyPolicy,
) -> Result<ResyncOutcome> {
    let mut outcome = ResyncOutcome::default();

    for (nodetype, hash) in definitions {
        let applied = system_update_repo
            .get_applied(tenant_id, repo_id, ResourceType::NodeType, &nodetype.name)
            .await?;

        // A definition that has never been recorded as applied may still exist
        // in the repo (written by the pre-hash-tracking init paths). Compare
        // against what is actually stored so a first-ever hash record does not
        // look like an unclassifiable change.
        let current = storage
            .node_types()
            .get(
                BranchScope::new(tenant_id, repo_id, branch),
                &nodetype.name,
                None,
            )
            .await?;

        // The applied-hash record is keyed by tenant and repository, with NO
        // branch in it — while the registry it describes is PER BRANCH. So the
        // hash says "this repository has seen this definition", never "this
        // branch has it". Checking only that the type EXISTS on the branch was
        // not enough either: the branch visited first records the hash, and a
        // later branch holding an OLDER copy then matched and was skipped. That
        // is how a tenant's `main` kept a `raisin:AclFolder` without
        // `raisin:ConversationRecord` while system-updates said nothing was
        // pending. So the stored copy decides: a branch is up to date when what
        // it stores already carries the definition (see `merge.rs`).
        if let Some(existing) = &current {
            if stored_nodetype_matches(nodetype, existing) {
                if applied.as_ref().map(|a| a.content_hash.as_str()) != Some(hash.as_str()) {
                    // Content already there: record the hash, write nothing.
                    system_update_repo
                        .set_applied(
                            tenant_id,
                            repo_id,
                            ResourceType::NodeType,
                            &nodetype.name,
                            AppliedDefinition {
                                content_hash: hash.clone(),
                                applied_version: nodetype.version,
                                applied_at: chrono::Utc::now(),
                                applied_by: "system".to_string(),
                                detail: None,
                            },
                        )
                        .await?;
                }
                outcome.unchanged += 1;
                continue;
            }
        }

        // Classify what will actually be written: the definition merged with
        // the stored copy, so entries only the stored copy has never count as
        // a removal.
        let breaking = match &current {
            Some(existing) => {
                detect_nodetype_breaking_changes(existing, &merge_with_stored(nodetype, existing))
            }
            // Not present at all → creating it can't break anything.
            None => vec![],
        };

        if should_apply(policy, breaking.is_empty()) {
            apply_nodetype(
                storage.clone(),
                system_update_repo,
                tenant_id,
                repo_id,
                branch,
                nodetype,
                hash,
                "system",
            )
            .await?;
            outcome.applied += 1;
        } else {
            // The full change is breaking, but most of it rarely is: write the
            // part that is not (new properties, allowed children, indexes …),
            // keep the stored types and optionality, and leave only the
            // breaking remainder pending. Withholding the whole definition left
            // forked branches years of additions behind one old type change.
            // Written only when it changes something, so a pending type costs
            // nothing on later boots; no hash is recorded, the remainder is
            // still owed.
            let mut wrote_part = false;
            if policy == AutoApplyPolicy::NonBreaking {
                if let Some(existing) = &current {
                    let part = non_breaking_merge(nodetype, existing);
                    if !same_definition(&part, existing) {
                        write_part(storage.clone(), tenant_id, repo_id, branch, part, existing)
                            .await?;
                        wrote_part = true;
                    }
                }
            }
            outcome.pending += 1;
            tracing::warn!(
                tenant_id = %tenant_id,
                repo_id = %repo_id,
                branch = %branch,
                nodetype = %nodetype.name,
                breaking_changes = breaking.len(),
                non_breaking_part_written = wrote_part,
                policy = ?policy,
                "Built-in NodeType changed but was NOT fully auto-applied; \
                 apply the rest from the admin console (system updates)"
            );
        }
    }

    Ok(outcome)
}

/// Write the non-breaking part of a definition over the stored copy on one
/// branch, keeping its identity. Not recorded as applied.
async fn write_part<S: Storage>(
    storage: Arc<S>,
    tenant_id: &str,
    repo_id: &str,
    branch: &str,
    mut part: NodeType,
    existing: &NodeType,
) -> Result<()> {
    part.id = existing.id.clone();
    part.created_at = existing.created_at;
    part.updated_at = Some(chrono::Utc::now());
    let name = part.name.clone();
    storage
        .node_types()
        .put(
            BranchScope::new(tenant_id, repo_id, branch),
            part,
            raisin_storage::CommitMetadata::system(format!(
                "System update (non-breaking part): {name}"
            )),
        )
        .await?;
    Ok(())
}

/// Merge a built-in Workspace definition with what is stored, preserving
/// package-contributed entries in the two allow-lists.
///
/// Builtin packages deliberately EXTEND a workspace's allow-lists when they
/// install — `builtin-packages/ai-tools/manifest.yaml` adds `raisin:AIAgent` to
/// `functions`, the AI task/tool types to `raisin:access_control`, and so on.
/// The workspace YAML is the *base*, not the complete picture.
///
/// So a plain replace during the unattended resync would strip exactly those
/// additions on every server — and because a removal is classified as breaking,
/// it would instead park `default`, `functions` and `raisin:access_control` in
/// the pending list permanently, on a brand-new install, with no action that
/// safely clears them (a forced apply would really delete the package's types
/// and break AI agents and messaging until the packages reinstalled).
///
/// Unioning removes both failure modes: new entries in the YAML land, entries a
/// package added survive, and the allow-lists can never shrink by accident. A
/// genuine removal is a deliberate act and stays the operator's call through the
/// explicit admin apply, which still replaces wholesale.
fn merge_workspace_allow_lists(base: &Workspace, stored: &Workspace) -> Workspace {
    fn union(from_yaml: &[String], from_storage: &[String]) -> Vec<String> {
        let mut merged = from_yaml.to_vec();
        for existing in from_storage {
            if !merged.contains(existing) {
                merged.push(existing.clone());
            }
        }
        merged
    }

    let mut merged = base.clone();
    merged.allowed_node_types = union(&base.allowed_node_types, &stored.allowed_node_types);
    merged.allowed_root_node_types = union(
        &base.allowed_root_node_types,
        &stored.allowed_root_node_types,
    );
    // An operator's opt-out of a built-in index (plan Phase 13f, settable
    // over SQL on any workspace) is the operator's, not the YAML's: unless
    // the YAML itself sets the switches, the stored ones survive the resync.
    if merged.config.builtin_indexes.is_none() {
        merged.config.builtin_indexes = stored.config.builtin_indexes.clone();
    }
    merged
}

/// Resync Workspace definitions into one repository, gated on content hash.
///
/// Allow-lists are merged rather than replaced — see
/// [`merge_workspace_allow_lists`] for why that is required for correctness,
/// not just convenience.
pub async fn resync_workspaces<S: Storage, R: SystemUpdateRepository>(
    storage: Arc<S>,
    system_update_repo: &R,
    tenant_id: &str,
    repo_id: &str,
    definitions: &[(Workspace, String)],
    policy: AutoApplyPolicy,
) -> Result<ResyncOutcome> {
    let mut outcome = ResyncOutcome::default();

    for (workspace, hash) in definitions {
        let applied = system_update_repo
            .get_applied(tenant_id, repo_id, ResourceType::Workspace, &workspace.name)
            .await?;

        if applied.as_ref().map(|a| a.content_hash.as_str()) == Some(hash.as_str()) {
            outcome.unchanged += 1;
            continue;
        }

        let current = storage
            .workspaces()
            .get(RepoScope::new(tenant_id, repo_id), &workspace.name)
            .await?;

        // Merge first, then classify: what we are about to write is the merged
        // definition, so that is what must be checked for breaking changes.
        let effective = match &current {
            Some(existing) => merge_workspace_allow_lists(workspace, existing),
            None => workspace.clone(),
        };

        let breaking = match &current {
            Some(existing) => detect_workspace_breaking_changes(existing, &effective),
            None => vec![],
        };

        if should_apply(policy, breaking.is_empty()) {
            apply_workspace(
                storage.clone(),
                system_update_repo,
                tenant_id,
                repo_id,
                &effective,
                hash,
                "system",
            )
            .await?;
            outcome.applied += 1;
        } else {
            outcome.pending += 1;
            tracing::warn!(
                tenant_id = %tenant_id,
                repo_id = %repo_id,
                workspace = %workspace.name,
                breaking_changes = breaking.len(),
                policy = ?policy,
                "Built-in Workspace changed but was NOT auto-applied; \
                 apply it from the admin console (system updates)"
            );
        }
    }

    Ok(outcome)
}

/// Resync both NodeTypes and Workspaces for one repository.
pub async fn resync_repository_definitions<S: Storage, R: SystemUpdateRepository>(
    storage: Arc<S>,
    system_update_repo: &R,
    tenant_id: &str,
    repo_id: &str,
    branch: &str,
    nodetypes: &[(NodeType, String)],
    workspaces: &[(Workspace, String)],
    policy: AutoApplyPolicy,
) -> Result<ResyncOutcome> {
    let mut outcome = resync_nodetypes(
        storage.clone(),
        system_update_repo,
        tenant_id,
        repo_id,
        branch,
        nodetypes,
        policy,
    )
    .await?;

    outcome.merge(
        resync_workspaces(
            storage,
            system_update_repo,
            tenant_id,
            repo_id,
            workspaces,
            policy,
        )
        .await?,
    );

    Ok(outcome)
}

fn should_apply(policy: AutoApplyPolicy, is_non_breaking: bool) -> bool {
    match policy {
        AutoApplyPolicy::Off => false,
        AutoApplyPolicy::NonBreaking => is_non_breaking,
        AutoApplyPolicy::All => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dashmap::DashMap;
    use raisin_storage::system_updates::AppliedDefinition;
    use raisin_storage_memory::InMemoryStorage;

    /// Minimal in-memory `SystemUpdateRepository` for these tests. The only
    /// production implementation is RocksDB-backed; the resync logic under test
    /// is storage-agnostic, so a map keeps the tests fast and focused.
    #[derive(Default)]
    struct MemoryUpdateRepo {
        applied: DashMap<String, AppliedDefinition>,
    }

    impl MemoryUpdateRepo {
        fn key(tenant: &str, repo: &str, rt: ResourceType, name: &str) -> String {
            format!("{}\0{}\0{}\0{}", tenant, repo, rt, name)
        }
    }

    #[async_trait::async_trait]
    impl raisin_storage::SystemUpdateRepository for MemoryUpdateRepo {
        async fn get_applied(
            &self,
            tenant_id: &str,
            repo_id: &str,
            resource_type: ResourceType,
            name: &str,
        ) -> Result<Option<AppliedDefinition>> {
            Ok(self
                .applied
                .get(&Self::key(tenant_id, repo_id, resource_type, name))
                .map(|e| e.clone()))
        }

        async fn set_applied(
            &self,
            tenant_id: &str,
            repo_id: &str,
            resource_type: ResourceType,
            name: &str,
            entry: AppliedDefinition,
        ) -> Result<()> {
            self.applied
                .insert(Self::key(tenant_id, repo_id, resource_type, name), entry);
            Ok(())
        }

        async fn list_applied(
            &self,
            _tenant_id: &str,
            _repo_id: &str,
        ) -> Result<Vec<(ResourceType, String, AppliedDefinition)>> {
            Ok(vec![])
        }

        async fn delete_applied(
            &self,
            tenant_id: &str,
            repo_id: &str,
            resource_type: ResourceType,
            name: &str,
        ) -> Result<()> {
            self.applied
                .remove(&Self::key(tenant_id, repo_id, resource_type, name));
            Ok(())
        }
    }

    const TENANT: &str = "t";
    const REPO: &str = "r";
    const BRANCH: &str = "main";

    fn prop(name: &str, required: bool) -> String {
        format!(
            "  - name: {}\n    type: String\n    required: {}\n",
            name, required
        )
    }

    /// Build a NodeType the way the loaders do — from YAML — so the tests
    /// exercise the same shape the global definitions have. `version` is
    /// deliberately pinned at 1 in every variant: these tests are about the
    /// content hash gate, and must pass with the version field frozen.
    fn nodetype(props: Vec<String>) -> NodeType {
        serde_yaml::from_str(&format!(
            "name: test:Thing\nversion: 1\nproperties:\n{}",
            props.concat()
        ))
        .expect("test NodeType YAML should parse")
    }

    async fn stored(storage: &Arc<InMemoryStorage>) -> NodeType {
        storage
            .node_types()
            .get(BranchScope::new(TENANT, REPO, BRANCH), "test:Thing", None)
            .await
            .unwrap()
            .expect("test:Thing should be stored")
    }

    /// A SECOND branch gets the definition even though the repository has
    /// already recorded the very same hash as applied.
    ///
    /// The applied-hash record is keyed by tenant and repo with no branch in
    /// it, while the registry it describes is per branch. So after `main` is
    /// resynced, `publish` matches on hash and used to be skipped — leaving it
    /// without `raisin:Package`, which is the type a package install needs on
    /// the target branch. Every release's "register types on publish" step
    /// failed with `NodeType 'raisin:Package' not found`, on every project,
    /// for weeks.
    #[tokio::test]
    async fn test_a_forked_branch_gets_definitions_already_applied_on_main() {
        let storage = Arc::new(InMemoryStorage::default());
        let repo = MemoryUpdateRepo::default();
        let defs = vec![(nodetype(vec![prop("title", true)]), "hash-v1".to_string())];

        let outcome = resync_nodetypes(
            storage.clone(),
            &repo,
            TENANT,
            REPO,
            BRANCH,
            &defs,
            AutoApplyPolicy::NonBreaking,
        )
        .await
        .unwrap();
        assert_eq!(outcome.applied, 1, "main gets it the first time");

        // Same repository, same hash, different branch — and nothing in its
        // registry yet.
        let outcome = resync_nodetypes(
            storage.clone(),
            &repo,
            TENANT,
            REPO,
            "publish",
            &defs,
            AutoApplyPolicy::NonBreaking,
        )
        .await
        .unwrap();
        assert_eq!(
            outcome.applied, 1,
            "the forked branch must receive it, not count as unchanged"
        );

        storage
            .node_types()
            .get(
                BranchScope::new(TENANT, REPO, "publish"),
                "test:Thing",
                None,
            )
            .await
            .unwrap()
            .expect("test:Thing must exist on the forked branch");

        // Now that it is really there, a further pass is a no-op.
        let outcome = resync_nodetypes(
            storage.clone(),
            &repo,
            TENANT,
            REPO,
            "publish",
            &defs,
            AutoApplyPolicy::NonBreaking,
        )
        .await
        .unwrap();
        assert_eq!(outcome.unchanged, 1, "second pass changes nothing");
    }

    /// The whole point of the hash gate: an edit propagates even though the
    /// YAML `version:` field never moved. Under the old version gate this was
    /// a silent no-op and the repo kept rejecting writes for the new property.
    #[tokio::test]
    async fn test_additive_change_applies_without_a_version_bump() {
        let storage = Arc::new(InMemoryStorage::default());
        let repo = MemoryUpdateRepo::default();

        let v1 = vec![(nodetype(vec![prop("title", true)]), "hash-v1".to_string())];
        let outcome = resync_nodetypes(
            storage.clone(),
            &repo,
            TENANT,
            REPO,
            BRANCH,
            &v1,
            AutoApplyPolicy::NonBreaking,
        )
        .await
        .unwrap();
        assert_eq!(outcome.applied, 1);

        // Same definition, new property, SAME version field, new content hash.
        let v2 = vec![(
            nodetype(vec![prop("title", true), prop("sync_policy", false)]),
            "hash-v2".to_string(),
        )];
        let outcome = resync_nodetypes(
            storage.clone(),
            &repo,
            TENANT,
            REPO,
            BRANCH,
            &v2,
            AutoApplyPolicy::NonBreaking,
        )
        .await
        .unwrap();
        assert_eq!(outcome.applied, 1, "additive change must auto-apply");
        assert_eq!(outcome.pending, 0);

        let props = stored(&storage).await.properties.unwrap();
        assert!(props
            .iter()
            .any(|p| p.name.as_deref() == Some("sync_policy")));
    }

    #[tokio::test]
    async fn test_unchanged_hash_is_a_noop() {
        let storage = Arc::new(InMemoryStorage::default());
        let repo = MemoryUpdateRepo::default();
        let defs = vec![(nodetype(vec![prop("title", true)]), "hash".to_string())];

        for expected in [(1, 0), (0, 1)] {
            let outcome = resync_nodetypes(
                storage.clone(),
                &repo,
                TENANT,
                REPO,
                BRANCH,
                &defs,
                AutoApplyPolicy::NonBreaking,
            )
            .await
            .unwrap();
            assert_eq!((outcome.applied, outcome.unchanged), expected);
        }
    }

    #[tokio::test]
    async fn test_breaking_change_stays_pending_but_applies_under_all() {
        let storage = Arc::new(InMemoryStorage::default());
        let repo = MemoryUpdateRepo::default();

        let v1 = vec![(
            nodetype(vec![prop("title", true), prop("legacy", false)]),
            "hash-v1".to_string(),
        )];
        resync_nodetypes(
            storage.clone(),
            &repo,
            TENANT,
            REPO,
            BRANCH,
            &v1,
            AutoApplyPolicy::NonBreaking,
        )
        .await
        .unwrap();

        // Dropping a property is breaking — existing nodes may carry it.
        let v2 = vec![(nodetype(vec![prop("title", true)]), "hash-v2".to_string())];

        let outcome = resync_nodetypes(
            storage.clone(),
            &repo,
            TENANT,
            REPO,
            BRANCH,
            &v2,
            AutoApplyPolicy::NonBreaking,
        )
        .await
        .unwrap();
        assert_eq!(outcome.pending, 1, "breaking change must be withheld");
        assert_eq!(outcome.applied, 0);
        assert!(
            stored(&storage)
                .await
                .properties
                .unwrap()
                .iter()
                .any(|p| p.name.as_deref() == Some("legacy")),
            "the withheld change must not have been written"
        );

        // An operator who accepts the risk can force it through.
        let outcome = resync_nodetypes(
            storage.clone(),
            &repo,
            TENANT,
            REPO,
            BRANCH,
            &v2,
            AutoApplyPolicy::All,
        )
        .await
        .unwrap();
        assert_eq!(outcome.applied, 1);
        assert!(!stored(&storage)
            .await
            .properties
            .unwrap()
            .iter()
            .any(|p| p.name.as_deref() == Some("legacy")));
    }

    #[tokio::test]
    async fn test_policy_off_writes_nothing() {
        let storage = Arc::new(InMemoryStorage::default());
        let repo = MemoryUpdateRepo::default();
        let defs = vec![(nodetype(vec![prop("title", true)]), "hash".to_string())];

        let outcome = resync_nodetypes(
            storage.clone(),
            &repo,
            TENANT,
            REPO,
            BRANCH,
            &defs,
            AutoApplyPolicy::Off,
        )
        .await
        .unwrap();
        assert_eq!(outcome.pending, 1);
        assert_eq!(outcome.applied, 0);
        assert!(storage
            .node_types()
            .get(BranchScope::new(TENANT, REPO, BRANCH), "test:Thing", None)
            .await
            .unwrap()
            .is_none());
    }

    fn workspace(name: &str, allowed: &[&str], roots: &[&str]) -> Workspace {
        let mut ws = Workspace::new(name.to_string());
        ws.allowed_node_types = allowed.iter().map(|s| s.to_string()).collect();
        ws.allowed_root_node_types = roots.iter().map(|s| s.to_string()).collect();
        ws
    }

    /// Regression guard for the ai-tools case: a builtin package extends
    /// `functions` with `raisin:AIAgent` (and `default` /
    /// `raisin:access_control` with the AI task/tool types) via
    /// `workspace_patches`. The resync must neither strip those nor park the
    /// workspace in the pending list forever on a fresh install.
    #[tokio::test]
    async fn test_package_added_types_survive_workspace_resync() {
        let storage = Arc::new(InMemoryStorage::default());
        let repo = MemoryUpdateRepo::default();

        // What the package install left in storage: YAML base + its addition.
        let stored = workspace(
            "functions",
            &["raisin:Folder", "raisin:Function", "raisin:AIAgent"],
            &["raisin:Folder"],
        );
        storage
            .workspaces()
            .put(RepoScope::new(TENANT, REPO), stored)
            .await
            .unwrap();

        // The embedded YAML knows nothing about raisin:AIAgent.
        let defs = vec![(
            workspace(
                "functions",
                &["raisin:Folder", "raisin:Function", "raisin:Trigger"],
                &["raisin:Folder"],
            ),
            "hash-v2".to_string(),
        )];

        let outcome = resync_workspaces(
            storage.clone(),
            &repo,
            TENANT,
            REPO,
            &defs,
            AutoApplyPolicy::NonBreaking,
        )
        .await
        .unwrap();

        assert_eq!(
            outcome.pending, 0,
            "a package-extended workspace must not be permanently pending"
        );
        assert_eq!(outcome.applied, 1);

        let result = storage
            .workspaces()
            .get(RepoScope::new(TENANT, REPO), "functions")
            .await
            .unwrap()
            .unwrap();

        assert!(
            result
                .allowed_node_types
                .contains(&"raisin:AIAgent".to_string()),
            "the package's node type must survive: {:?}",
            result.allowed_node_types
        );
        assert!(
            result
                .allowed_node_types
                .contains(&"raisin:Trigger".to_string()),
            "the YAML's new node type must land: {:?}",
            result.allowed_node_types
        );
    }

    #[test]
    fn test_merge_unions_both_allow_lists_without_duplicates() {
        let base = workspace("w", &["a", "b"], &["r1"]);
        let stored = workspace("w", &["b", "c"], &["r1", "r2"]);
        let merged = merge_workspace_allow_lists(&base, &stored);
        assert_eq!(merged.allowed_node_types, vec!["a", "b", "c"]);
        assert_eq!(merged.allowed_root_node_types, vec!["r1", "r2"]);
    }

    /// The unattended resync used to write the YAML's config wholesale, so an
    /// operator's opt-out of the built-in `(parent, created_at)` index was
    /// silently reverted (index ON, rebuilt on every node) whenever the
    /// workspace's definition hash changed.
    #[test]
    fn a_builtin_index_opt_out_survives_the_resync() {
        use raisin_models::workspace::BuiltinIndexes;
        let base = workspace("w", &["a"], &[]);
        let mut stored = workspace("w", &["a"], &[]);
        stored.config.builtin_indexes = Some(BuiltinIndexes {
            children_by_created_at: false,
        });
        let merged = merge_workspace_allow_lists(&base, &stored);
        assert_eq!(merged.config.builtin_indexes, stored.config.builtin_indexes);

        // The YAML's own setting still wins.
        let mut yaml_on = workspace("w", &["a"], &[]);
        yaml_on.config.builtin_indexes = Some(BuiltinIndexes::default());
        let merged = merge_workspace_allow_lists(&yaml_on, &stored);
        assert_eq!(
            merged.config.builtin_indexes,
            Some(BuiltinIndexes::default())
        );
    }

    #[test]
    fn test_policy_gating() {
        assert!(!should_apply(AutoApplyPolicy::Off, true));
        assert!(!should_apply(AutoApplyPolicy::Off, false));
        assert!(should_apply(AutoApplyPolicy::NonBreaking, true));
        assert!(!should_apply(AutoApplyPolicy::NonBreaking, false));
        assert!(should_apply(AutoApplyPolicy::All, true));
        assert!(should_apply(AutoApplyPolicy::All, false));
    }

    /// Regression for the 0.7.53 chat outage.
    ///
    /// The startup resync visits branches in key order. A branch sorting
    /// before `main` recorded the (branch-less) applied hash first; `main`
    /// already held an OLDER `raisin:AclFolder`, matched on hash, and was
    /// skipped — so `main` never learned `raisin:ConversationRecord`, every
    /// chat delivery failed validation, and system-updates reported nothing
    /// pending. The stored copy must decide, both for the resync and for the
    /// pending check, and a tenant-added allowed child must survive.
    #[tokio::test]
    async fn an_old_acl_folder_on_main_is_upgraded_even_when_the_hash_is_recorded() {
        use crate::definitions::DefinitionResolver;
        use crate::system_updates::check_pending_updates;
        use raisin_storage::CommitMetadata;

        let storage = Arc::new(InMemoryStorage::default());
        let repo = MemoryUpdateRepo::default();
        let resolver = DefinitionResolver::embedded_only();
        let defs = resolver.nodetypes();

        // An earlier-sorting branch gets everything and records every hash.
        resync_nodetypes(
            storage.clone(),
            &repo,
            TENANT,
            REPO,
            "draft",
            &defs,
            AutoApplyPolicy::NonBreaking,
        )
        .await
        .unwrap();
        // `main` holds every type too, but its AclFolder predates the
        // messaging records and carries a tenant's own child type.
        resync_nodetypes(
            storage.clone(),
            &repo,
            TENANT,
            REPO,
            BRANCH,
            &defs,
            AutoApplyPolicy::NonBreaking,
        )
        .await
        .unwrap();
        let (acl, _) = defs
            .iter()
            .find(|(nt, _)| nt.name == "raisin:AclFolder")
            .expect("raisin:AclFolder is a built-in")
            .clone();
        assert!(acl
            .allowed_children
            .iter()
            .any(|c| c == "raisin:ConversationRecord"));
        let mut old = acl.clone();
        old.allowed_children.retain(|c| {
            !matches!(
                c.as_str(),
                "raisin:ConversationRecord"
                    | "raisin:TaskAssignment"
                    | "raisin:TaskAssignmentResponse"
                    | "raisin:MessagingConfig"
            )
        });
        old.allowed_children.push("acme:Custom".to_string());
        storage
            .node_types()
            .put(
                BranchScope::new(TENANT, REPO, BRANCH),
                old,
                CommitMetadata::system("old"),
            )
            .await
            .unwrap();

        // The detector sees it — and only it — as a non-breaking update.
        let pending =
            check_pending_updates(storage.clone(), &repo, &resolver, TENANT, REPO, BRANCH)
                .await
                .unwrap();
        // (Workspaces and packages are not resynced in this test; only
        // NodeTypes are under test.)
        let nodetype_updates: Vec<_> = pending
            .updates
            .iter()
            .filter(|u| u.resource_type == ResourceType::NodeType)
            .collect();
        let names: Vec<_> = nodetype_updates.iter().map(|u| u.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["raisin:AclFolder"],
            "pending must name the stale type"
        );
        assert!(
            !nodetype_updates[0].is_breaking,
            "adding allowed children is not breaking"
        );

        // The resync repairs it.
        let outcome = resync_nodetypes(
            storage.clone(),
            &repo,
            TENANT,
            REPO,
            BRANCH,
            &defs,
            AutoApplyPolicy::NonBreaking,
        )
        .await
        .unwrap();
        assert_eq!(outcome.applied, 1);
        let repaired = storage
            .node_types()
            .get(
                BranchScope::new(TENANT, REPO, BRANCH),
                "raisin:AclFolder",
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(repaired
            .allowed_children
            .iter()
            .any(|c| c == "raisin:ConversationRecord"));
        assert!(
            repaired.allowed_children.iter().any(|c| c == "acme:Custom"),
            "a tenant-added allowed child must survive the upgrade"
        );

        // And then it is settled: nothing pending, nothing rewritten.
        let pending =
            check_pending_updates(storage.clone(), &repo, &resolver, TENANT, REPO, BRANCH)
                .await
                .unwrap();
        let left: Vec<_> = pending
            .updates
            .iter()
            .filter(|u| u.resource_type == ResourceType::NodeType)
            .map(|u| &u.name)
            .collect();
        assert!(left.is_empty(), "left pending: {left:?}");
        let outcome = resync_nodetypes(
            storage.clone(),
            &repo,
            TENANT,
            REPO,
            BRANCH,
            &defs,
            AutoApplyPolicy::NonBreaking,
        )
        .await
        .unwrap();
        assert_eq!(outcome.applied, 0);
    }

    /// Regression for the branches left behind after 0.7.54 (solutas): the
    /// applied hash is recorded, `main` is current, and a forked `edit-*`
    /// branch holds a `raisin:Package` from long ago — missing later
    /// properties AND with a property of another type. The type difference
    /// made the whole definition breaking, so the branch was withheld every
    /// boot and never got the additions either. Now the non-breaking part
    /// lands, the stored type stays, the remainder stays pending, and a second
    /// boot writes nothing.
    #[tokio::test]
    async fn a_stale_forked_branch_gets_the_non_breaking_part_of_a_breaking_definition() {
        use crate::definitions::DefinitionResolver;
        use crate::system_updates::check_pending_updates;
        use raisin_storage::CommitMetadata;

        const EDIT: &str = "edit-someone-blueprints-starter";
        let storage = Arc::new(InMemoryStorage::default());
        let repo = MemoryUpdateRepo::default();
        let resolver = DefinitionResolver::embedded_only();
        let defs = resolver.nodetypes();
        for b in [EDIT, BRANCH] {
            resync_nodetypes(
                storage.clone(),
                &repo,
                TENANT,
                REPO,
                b,
                &defs,
                AutoApplyPolicy::NonBreaking,
            )
            .await
            .unwrap();
        }

        let (pkg, _) = defs
            .iter()
            .find(|(nt, _)| nt.name == "raisin:Package")
            .unwrap()
            .clone();
        let mut old = pkg.clone();
        let props = old.properties.as_mut().unwrap();
        props.retain(|p| p.name.as_deref() != Some("content_hash"));
        let author = props
            .iter_mut()
            .find(|p| p.name.as_deref() == Some("author"))
            .expect("raisin:Package declares author");
        let old_type = if author.property_type
            == raisin_models::nodes::properties::schema::PropertyType::Float
        {
            raisin_models::nodes::properties::schema::PropertyType::String
        } else {
            raisin_models::nodes::properties::schema::PropertyType::Float
        };
        author.property_type = old_type.clone();
        storage
            .node_types()
            .put(
                BranchScope::new(TENANT, REPO, EDIT),
                old,
                CommitMetadata::system("old fork"),
            )
            .await
            .unwrap();

        let stored = |b: &'static str| {
            let storage = storage.clone();
            async move {
                storage
                    .node_types()
                    .get(BranchScope::new(TENANT, REPO, b), "raisin:Package", None)
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let main_before = stored(BRANCH).await;

        let pending = check_pending_updates(storage.clone(), &repo, &resolver, TENANT, REPO, EDIT)
            .await
            .unwrap();
        assert!(pending
            .updates
            .iter()
            .any(|u| u.name == "raisin:Package" && u.is_breaking));

        for b in [EDIT, BRANCH] {
            resync_nodetypes(
                storage.clone(),
                &repo,
                TENANT,
                REPO,
                b,
                &defs,
                AutoApplyPolicy::NonBreaking,
            )
            .await
            .unwrap();
        }
        let edit = stored(EDIT).await;
        let prop = |nt: &NodeType, n: &str| {
            nt.properties
                .as_ref()
                .unwrap()
                .iter()
                .find(|p| p.name.as_deref() == Some(n))
                .cloned()
        };
        assert!(
            prop(&edit, "content_hash").is_some(),
            "the missing property landed on the fork"
        );
        assert_eq!(
            prop(&edit, "author").unwrap().property_type,
            old_type,
            "the stored type stays"
        );
        assert!(
            same_definition(&stored(BRANCH).await, &main_before),
            "main is untouched"
        );

        // The breaking remainder is still owed on the fork, and nothing more.
        let pending = check_pending_updates(storage.clone(), &repo, &resolver, TENANT, REPO, EDIT)
            .await
            .unwrap();
        let fork_pending: Vec<_> = pending
            .updates
            .iter()
            .filter(|u| u.resource_type == ResourceType::NodeType)
            .map(|u| u.name.as_str())
            .collect();
        assert_eq!(fork_pending, vec!["raisin:Package"]);

        // A second boot writes nothing.
        let before = stored(EDIT).await;
        let outcome = resync_nodetypes(
            storage.clone(),
            &repo,
            TENANT,
            REPO,
            EDIT,
            &defs,
            AutoApplyPolicy::NonBreaking,
        )
        .await
        .unwrap();
        assert_eq!(outcome.applied, 0);
        assert_eq!(outcome.pending, 1);
        assert_eq!(
            stored(EDIT).await.updated_at,
            before.updated_at,
            "no rewrite on a later boot"
        );
    }

    #[test]
    fn test_default_policy_is_non_breaking() {
        assert_eq!(AutoApplyPolicy::default(), AutoApplyPolicy::NonBreaking);
    }
}

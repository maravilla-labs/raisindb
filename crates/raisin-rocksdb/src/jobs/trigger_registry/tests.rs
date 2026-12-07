//! Tests for trigger registry

use super::snapshot::TriggerRegistrySnapshot;
use super::types::{CachedTrigger, TriggerFilters};

#[test]
fn test_snapshot_quick_reject() {
    let mut triggers = vec![];

    // Add trigger for specific workspace and node_type
    triggers.push(CachedTrigger {
        id: "trigger1".to_string(),
        function_path: Some("/functions/test".to_string()),
        trigger_name: "test-trigger".to_string(),
        trigger_path: None,
        priority: 0,
        enabled: true,
        event_kinds: vec!["Created".to_string()],
        filters: TriggerFilters {
            workspaces: Some(vec!["workspace1".to_string()]),
            node_types: Some(vec!["test:Node".to_string()]),
            paths: None,
            property_filters: None,
            changed_properties: None,
        },
        max_retries: None,
        workflow_data: None,
    });

    let snapshot = TriggerRegistrySnapshot::build_indexes(triggers, 1);

    // Should match indexed workspace and type
    assert!(snapshot.could_have_matches("workspace1", "test:Node"));

    // Should not match unindexed workspace and type
    assert!(!snapshot.could_have_matches("other_workspace", "other:Type"));
}

#[test]
fn test_snapshot_wildcards() {
    let mut triggers = vec![];

    // Add trigger with no workspace filter (wildcard)
    triggers.push(CachedTrigger {
        id: "trigger1".to_string(),
        function_path: Some("/functions/test".to_string()),
        trigger_name: "wildcard-trigger".to_string(),
        trigger_path: None,
        priority: 0,
        enabled: true,
        event_kinds: vec!["Created".to_string()],
        filters: TriggerFilters {
            workspaces: None, // Matches all workspaces
            node_types: Some(vec!["test:Node".to_string()]),
            paths: None,
            property_filters: None,
            changed_properties: None,
        },
        max_retries: None,
        workflow_data: None,
    });

    let snapshot = TriggerRegistrySnapshot::build_indexes(triggers, 1);

    // Should match any workspace due to wildcard
    assert!(snapshot.could_have_matches("any_workspace", "test:Node"));
    assert!(snapshot.could_have_matches("another_workspace", "test:Node"));
}

#[test]
fn test_scoped_quick_reject_fails_open_for_other_scopes() {
    // Regression for the lost-continuation hang (production chat-5494d4d7):
    // the global snapshot is loaded from ONE (tenant, repo, branch). After an
    // invalidation from repo B, events from repo A were quick-rejected against
    // B's trigger shapes and silently dropped — the agent-continue trigger
    // never fired and the conversation hung forever. Events from a scope other
    // than the snapshot's must fail OPEN.
    let triggers = vec![CachedTrigger {
        id: "trigger1".to_string(),
        function_path: Some("/functions/test".to_string()),
        trigger_name: "test-trigger".to_string(),
        trigger_path: None,
        priority: 0,
        enabled: true,
        event_kinds: vec!["Created".to_string()],
        filters: TriggerFilters {
            workspaces: Some(vec!["workspace1".to_string()]),
            node_types: Some(vec!["test:Node".to_string()]),
            paths: None,
            property_filters: None,
            changed_properties: None,
        },
        max_retries: None,
        workflow_data: None,
    }];

    let mut snapshot = TriggerRegistrySnapshot::build_indexes(triggers, 1);
    snapshot.scope = Some((
        "tenant-b".to_string(),
        "repo-b".to_string(),
        "main".to_string(),
    ));

    // Same scope: quick-reject is authoritative.
    assert!(snapshot.could_have_matches_scoped(
        "tenant-b",
        "repo-b",
        "main",
        "workspace1",
        "test:Node"
    ));
    assert!(!snapshot.could_have_matches_scoped(
        "tenant-b",
        "repo-b",
        "main",
        "ai",
        "raisin:AIToolResult"
    ));

    // Different repo: MUST fail open even though the shape is not indexed.
    assert!(snapshot.could_have_matches_scoped(
        "tenant-b",
        "repo-a",
        "main",
        "ai",
        "raisin:AIToolResult"
    ));
    // Different tenant and branch likewise.
    assert!(snapshot.could_have_matches_scoped(
        "tenant-a",
        "repo-b",
        "main",
        "ai",
        "raisin:AIToolResult"
    ));
    assert!(snapshot.could_have_matches_scoped(
        "tenant-b",
        "repo-b",
        "dev",
        "ai",
        "raisin:AIToolResult"
    ));

    // Unscoped snapshot (never loaded): fail open for everything.
    let empty = TriggerRegistrySnapshot::empty();
    assert!(empty.could_have_matches_scoped("t", "r", "b", "ai", "raisin:AIToolResult"));
}

#[test]
fn test_get_candidates_filtering() {
    let mut triggers = vec![];

    // Trigger 1: workspace1, test:Node, Created
    triggers.push(CachedTrigger {
        id: "trigger1".to_string(),
        function_path: Some("/functions/test1".to_string()),
        trigger_name: "trigger1".to_string(),
        trigger_path: None,
        priority: 10,
        enabled: true,
        event_kinds: vec!["Created".to_string()],
        filters: TriggerFilters {
            workspaces: Some(vec!["workspace1".to_string()]),
            node_types: Some(vec!["test:Node".to_string()]),
            paths: None,
            property_filters: None,
            changed_properties: None,
        },
        max_retries: None,
        workflow_data: None,
    });

    // Trigger 2: workspace1, test:Node, Updated (different event)
    triggers.push(CachedTrigger {
        id: "trigger2".to_string(),
        function_path: Some("/functions/test2".to_string()),
        trigger_name: "trigger2".to_string(),
        trigger_path: None,
        priority: 5,
        enabled: true,
        event_kinds: vec!["Updated".to_string()],
        filters: TriggerFilters {
            workspaces: Some(vec!["workspace1".to_string()]),
            node_types: Some(vec!["test:Node".to_string()]),
            paths: None,
            property_filters: None,
            changed_properties: None,
        },
        max_retries: None,
        workflow_data: None,
    });

    let snapshot = TriggerRegistrySnapshot::build_indexes(triggers, 1);

    // Should only get trigger1 for Created event
    let candidates = snapshot.get_candidates("workspace1", "test:Node", "Created");
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].trigger_name, "trigger1");

    // Should only get trigger2 for Updated event
    let candidates = snapshot.get_candidates("workspace1", "test:Node", "Updated");
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].trigger_name, "trigger2");

    // Should get no candidates for Deleted event
    let candidates = snapshot.get_candidates("workspace1", "test:Node", "Deleted");
    assert_eq!(candidates.len(), 0);
}

/// The quick-reject tests the INTERSECTION of the workspace and node_type
/// dimensions: a trigger wildcard in one dimension but filtered in the other
/// must NOT make unrelated events pass. (Regression: the old check returned
/// true the moment ANY trigger anywhere was wildcard in ONE dimension, so on
/// real deployments — where most triggers skip one filter — the quick-reject
/// never rejected anything and every import write walked the full list.)
#[test]
fn quick_reject_is_per_dimension_intersection() {
    fn trigger(
        id: &str,
        workspaces: Option<Vec<&str>>,
        node_types: Option<Vec<&str>>,
    ) -> CachedTrigger {
        CachedTrigger {
            id: id.to_string(),
            function_path: Some("/functions/test".to_string()),
            trigger_name: id.to_string(),
            trigger_path: None,
            priority: 0,
            enabled: true,
            event_kinds: vec!["Created".to_string()],
            filters: TriggerFilters {
                workspaces: workspaces.map(|v| v.into_iter().map(String::from).collect()),
                node_types: node_types.map(|v| v.into_iter().map(String::from).collect()),
                paths: None,
                property_filters: None,
                changed_properties: None,
            },
            max_retries: None,
            workflow_data: None,
        }
    }

    // A: only workspace "content", any node_type. B: any workspace, only "blog:Post".
    let snapshot = TriggerRegistrySnapshot::build_indexes(
        vec![
            trigger("a", Some(vec!["content"]), None),
            trigger("b", None, Some(vec!["blog:Post"])),
        ],
        1,
    );

    // An unrelated event (e.g. a system-workspace bookkeeping node) matches
    // NEITHER trigger's intersection — must be rejected.
    assert!(!snapshot.could_have_matches("raisin:system", "raisin:VirtualMount"));

    // Each trigger's own intersection still passes.
    assert!(snapshot.could_have_matches("content", "anything:Else")); // A
    assert!(snapshot.could_have_matches("elsewhere", "blog:Post")); // B

    // A trigger wildcard in BOTH dimensions keeps everything passing.
    let open = TriggerRegistrySnapshot::build_indexes(vec![trigger("c", None, None)], 1);
    assert!(open.could_have_matches("raisin:system", "raisin:VirtualMount"));

    // A loaded-but-empty scope (version >= 1) definitively rejects…
    let empty = TriggerRegistrySnapshot::build_indexes(vec![], 1);
    assert!(!empty.could_have_matches("content", "blog:Post"));
    // …while a never-loaded snapshot (version 0) fails open.
    let unloaded = TriggerRegistrySnapshot::empty();
    assert!(unloaded.could_have_matches("content", "blog:Post"));
}

// ───────────────────────── Per-scope snapshot cache ─────────────────────────

mod snapshot_cache {
    use super::super::registry::{ScopeKey, SnapshotCache};
    use super::super::snapshot::TriggerRegistrySnapshot;
    use std::sync::Arc;
    use std::time::Duration;

    fn key(t: &str, r: &str, b: &str) -> ScopeKey {
        (t.to_string(), r.to_string(), b.to_string())
    }

    fn snapshot(version: u64) -> Arc<TriggerRegistrySnapshot> {
        Arc::new(TriggerRegistrySnapshot::build_indexes(vec![], version))
    }

    #[test]
    fn fresh_snapshot_is_served_per_scope() {
        let cache = SnapshotCache::new(Duration::from_secs(300), 16);
        cache.insert(key("t1", "repo-a", "main"), snapshot(1));
        cache.insert(key("t1", "repo-b", "main"), snapshot(7));

        // Each scope sees only its own snapshot.
        assert_eq!(
            cache
                .get_fresh(&key("t1", "repo-a", "main"))
                .unwrap()
                .version,
            1
        );
        assert_eq!(
            cache
                .get_fresh(&key("t1", "repo-b", "main"))
                .unwrap()
                .version,
            7
        );
        // Inserting repo-b must NOT evict or replace repo-a (the old global
        // single-snapshot design did exactly that).
        assert!(cache.get_fresh(&key("t1", "repo-a", "main")).is_some());

        // Unknown scope: no snapshot -> caller fails open.
        assert!(cache.get_fresh(&key("t2", "repo-a", "main")).is_none());
    }

    #[test]
    fn stale_snapshot_is_not_served() {
        // TTL of zero: everything is immediately stale.
        let cache = SnapshotCache::new(Duration::from_millis(0), 16);
        cache.insert(key("t1", "repo-a", "main"), snapshot(1));
        std::thread::sleep(Duration::from_millis(5));
        assert!(
            cache.get_fresh(&key("t1", "repo-a", "main")).is_none(),
            "stale snapshot must not be served (caller fails open)"
        );
        // version_for still sees the stored entry so reloads stay monotonic.
        assert_eq!(cache.version_for(&key("t1", "repo-a", "main")), 1);
    }

    #[test]
    fn version_is_monotonic_per_scope() {
        let cache = SnapshotCache::new(Duration::from_secs(300), 16);
        assert_eq!(cache.version_for(&key("t1", "r", "main")), 0);
        cache.insert(key("t1", "r", "main"), snapshot(1));
        assert_eq!(cache.version_for(&key("t1", "r", "main")), 1);
        cache.insert(key("t1", "r", "main"), snapshot(2));
        assert_eq!(cache.version_for(&key("t1", "r", "main")), 2);
        // Other scopes keep independent version counters.
        assert_eq!(cache.version_for(&key("t2", "r", "main")), 0);
    }

    #[test]
    fn eviction_respects_bound_and_keeps_newest() {
        let cache = SnapshotCache::new(Duration::from_secs(300), 3);
        cache.insert(key("t", "r1", "main"), snapshot(1));
        std::thread::sleep(Duration::from_millis(2));
        cache.insert(key("t", "r2", "main"), snapshot(1));
        std::thread::sleep(Duration::from_millis(2));
        cache.insert(key("t", "r3", "main"), snapshot(1));
        std::thread::sleep(Duration::from_millis(2));

        // Fourth scope: bound is 3, the oldest (r1) must be evicted.
        cache.insert(key("t", "r4", "main"), snapshot(1));
        assert_eq!(cache.len(), 3);
        assert!(!cache.contains(&key("t", "r1", "main")), "oldest evicted");
        assert!(cache.contains(&key("t", "r4", "main")), "newest kept");

        // Replacing an existing scope never evicts others.
        cache.insert(key("t", "r4", "main"), snapshot(2));
        assert_eq!(cache.len(), 3);
        assert!(cache.contains(&key("t", "r2", "main")));
        assert!(cache.contains(&key("t", "r3", "main")));
    }
}

// ───────────────────────── Reload coordination ─────────────────────────

mod reload_coordinator {
    use super::super::registry::{ReloadCoordinator, ScopeKey};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::sync::Notify;

    fn key(r: &str) -> ScopeKey {
        ("t".to_string(), r.to_string(), "main".to_string())
    }

    /// A fake scope: `definitions` is what storage holds, `snapshot` what the
    /// last finished load stored. The first load pauses at `gate` after it
    /// read storage, so definition events can arrive during it.
    #[derive(Default)]
    struct FakeScope {
        definitions: AtomicU64,
        snapshot: AtomicU64,
        loads: AtomicUsize,
        started: Notify,
        gate: Notify,
    }

    async fn load(scope: Arc<FakeScope>) -> raisin_error::Result<()> {
        let read = scope.definitions.load(Ordering::SeqCst);
        if scope.loads.fetch_add(1, Ordering::SeqCst) == 0 {
            scope.started.notify_one();
            scope.gate.notified().await;
        }
        scope.snapshot.store(read, Ordering::SeqCst);
        Ok(())
    }

    #[tokio::test]
    async fn definition_events_during_a_reload_end_in_the_snapshot() {
        let coordinator = Arc::new(ReloadCoordinator::default());
        let scope = Arc::new(FakeScope::default());

        // An install writes its first definition and announces it.
        scope.definitions.store(1, Ordering::SeqCst);
        let first = {
            let (c, s) = (coordinator.clone(), scope.clone());
            tokio::spawn(async move { c.reload(&key("r"), || load(s.clone())).await })
        };
        scope.started.notified().await;

        // While that reload has read storage and not yet stored, the next
        // batch of definitions arrives. Those calls return at once.
        for n in 2..=3 {
            scope.definitions.store(n, Ordering::SeqCst);
            let s = scope.clone();
            coordinator
                .reload(&key("r"), || load(s.clone()))
                .await
                .unwrap();
        }
        assert_eq!(scope.snapshot.load(Ordering::SeqCst), 0, "still loading");

        scope.gate.notify_one();
        first.await.unwrap().unwrap();

        assert_eq!(
            scope.snapshot.load(Ordering::SeqCst),
            3,
            "the snapshot must contain every definition announced during the reload"
        );
        assert_eq!(
            scope.loads.load(Ordering::SeqCst),
            2,
            "the invalidations during the reload fold into one more load"
        );
    }

    #[tokio::test]
    async fn a_reload_of_one_scope_never_swallows_another() {
        let coordinator = Arc::new(ReloadCoordinator::default());
        let slow = Arc::new(FakeScope::default());
        slow.definitions.store(1, Ordering::SeqCst);
        let blocked = {
            let (c, s) = (coordinator.clone(), slow.clone());
            tokio::spawn(async move { c.reload(&key("a"), || load(s.clone())).await })
        };
        slow.started.notified().await;

        // Scope b loads at once although scope a's reload is still running.
        let other = Arc::new(FakeScope::default());
        other.loads.store(1, Ordering::SeqCst); // no pause for this one
        other.definitions.store(7, Ordering::SeqCst);
        let o = other.clone();
        coordinator
            .reload(&key("b"), || load(o.clone()))
            .await
            .unwrap();
        assert_eq!(other.snapshot.load(Ordering::SeqCst), 7);

        slow.gate.notify_one();
        blocked.await.unwrap().unwrap();
        assert_eq!(slow.snapshot.load(Ordering::SeqCst), 1);
        assert_eq!(coordinator.len(), 2);
    }

    #[tokio::test]
    async fn a_failed_reload_leaves_the_request_for_the_next_call() {
        let coordinator = ReloadCoordinator::default();
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let stored = Arc::new(AtomicU64::new(0));
        let attempt = |fail: Arc<std::sync::atomic::AtomicBool>, stored: Arc<AtomicU64>| async move {
            if fail.load(Ordering::SeqCst) {
                return Err(raisin_error::Error::Backend("storage down".into()));
            }
            stored.store(1, Ordering::SeqCst);
            Ok(())
        };
        assert!(coordinator
            .reload(&key("r"), || attempt(fail.clone(), stored.clone()))
            .await
            .is_err());
        fail.store(false, Ordering::SeqCst);
        coordinator
            .reload(&key("r"), || attempt(fail.clone(), stored.clone()))
            .await
            .unwrap();
        assert_eq!(stored.load(Ordering::SeqCst), 1);
    }
}

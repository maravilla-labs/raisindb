//! Thread-safe trigger registry with per-scope cached lookups
//!
//! The registry serves a multi-tenant server: trigger definitions live per
//! (tenant, repo, branch) scope, so the quick-reject cache is keyed by that
//! scope. A single global snapshot (the previous design) is incorrect here —
//! an invalidation from one repo would swap in that repo's triggers and
//! events from every other scope would be quick-rejected and silently
//! dropped (production incident: a lost agent-continuation event hung a
//! conversation forever).
//!
//! Performance: reads take one `RwLock` read lock + one `HashMap` lookup
//! (no storage I/O), so the hot event path stays O(1). Reloads are rare
//! (trigger definition changes) and only replace their own scope's entry.

use super::snapshot::TriggerRegistrySnapshot;
use raisin_error::Result;
use raisin_storage::Storage;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Cache key: (tenant_id, repo_id, branch)
pub(super) type ScopeKey = (String, String, String);

/// Default upper bound on cached scopes. Each snapshot is small (parsed
/// trigger definitions + inverted indexes), but a multi-tenant server can
/// host an unbounded number of scopes — evict beyond this bound.
const DEFAULT_MAX_SCOPES: usize = 512;

/// Storage-agnostic per-scope snapshot cache.
///
/// Semantics:
/// - A FRESH snapshot for a scope is authoritative for quick-reject.
/// - A missing or STALE (past TTL) snapshot fails OPEN: the caller must
///   enqueue evaluation and let the trigger matcher decide against storage.
pub(super) struct SnapshotCache {
    snapshots: RwLock<HashMap<ScopeKey, Arc<TriggerRegistrySnapshot>>>,
    ttl: Duration,
    max_scopes: usize,
}

impl SnapshotCache {
    pub(super) fn new(ttl: Duration, max_scopes: usize) -> Self {
        Self {
            snapshots: RwLock::new(HashMap::new()),
            ttl,
            max_scopes,
        }
    }

    /// Get the snapshot for a scope if present AND fresh.
    pub(super) fn get_fresh(&self, key: &ScopeKey) -> Option<Arc<TriggerRegistrySnapshot>> {
        let map = self.snapshots.read().unwrap_or_else(|e| e.into_inner());
        let snapshot = map.get(key)?;
        if snapshot.loaded_at.elapsed() > self.ttl {
            return None;
        }
        Some(snapshot.clone())
    }

    /// Current version for a scope (0 when never loaded).
    pub(super) fn version_for(&self, key: &ScopeKey) -> u64 {
        let map = self.snapshots.read().unwrap_or_else(|e| e.into_inner());
        map.get(key).map(|s| s.version).unwrap_or(0)
    }

    /// Insert/replace a scope's snapshot, evicting beyond the bound.
    ///
    /// Eviction prefers stale entries, then the oldest by load time. The
    /// entry being inserted is never evicted.
    pub(super) fn insert(&self, key: ScopeKey, snapshot: Arc<TriggerRegistrySnapshot>) {
        let mut map = self.snapshots.write().unwrap_or_else(|e| e.into_inner());

        if !map.contains_key(&key) && map.len() >= self.max_scopes {
            // Drop stale entries first.
            map.retain(|_, s| s.loaded_at.elapsed() <= self.ttl);
            // Still full: evict the oldest entries.
            while map.len() >= self.max_scopes {
                let oldest = map
                    .iter()
                    .min_by_key(|(_, s)| s.loaded_at)
                    .map(|(k, _)| k.clone());
                match oldest {
                    Some(k) => {
                        map.remove(&k);
                    }
                    None => break,
                }
            }
        }

        map.insert(key, snapshot);
    }

    /// Drop a scope's snapshot: its events fail open until the next load.
    pub(super) fn remove(&self, key: &ScopeKey) {
        self.snapshots
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.snapshots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    #[cfg(test)]
    pub(super) fn contains(&self, key: &ScopeKey) -> bool {
        self.snapshots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(key)
    }
}

/// Reload bookkeeping of ONE scope.
///
/// `requested` counts invalidations; `loaded` is the request count the last
/// finished reload started from. A reload that runs while new invalidations
/// arrive sees `requested` move and loads again, so a definition event is
/// never answered by a snapshot read before it.
#[derive(Default)]
pub(super) struct ScopeReload {
    requested: AtomicU64,
    loaded: AtomicU64,
    lock: Mutex<()>,
}

/// Prune idle reload entries beyond this many scopes.
const MAX_RELOAD_ENTRIES: usize = 4 * DEFAULT_MAX_SCOPES;

/// Per-scope reload coordination: one reload at a time PER SCOPE, and no
/// invalidation is lost while a reload runs.
///
/// The previous design had one `try_lock` for every scope: an invalidation
/// that arrived while any reload ran (an install sends its definition events
/// in batches) was dropped, and a new or reshaped trigger could be missing
/// from the snapshot for the whole TTL, its events quick-rejected.
#[derive(Default)]
pub(super) struct ReloadCoordinator {
    scopes: StdMutex<HashMap<ScopeKey, Arc<ScopeReload>>>,
}

impl ReloadCoordinator {
    fn entry(&self, key: &ScopeKey) -> Arc<ScopeReload> {
        let mut map = self.scopes.lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(key) && map.len() >= MAX_RELOAD_ENTRIES {
            // Clones are only taken under this lock, so a count of one means
            // nobody is reloading or waiting on the entry: safe to drop.
            map.retain(|_, r| Arc::strong_count(r) > 1);
        }
        map.entry(key.clone()).or_default().clone()
    }

    /// Record an invalidation of `key` and make sure a reload that starts
    /// AFTER it runs. `load` builds and stores one snapshot.
    ///
    /// Returns immediately when another task is reloading the scope: that
    /// task sees the new request and loads again before it lets go.
    pub(super) async fn reload<F, Fut>(&self, key: &ScopeKey, mut load: F) -> Result<()>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let scope = self.entry(key);
        scope.requested.fetch_add(1, Ordering::SeqCst);
        loop {
            let guard = match scope.lock.try_lock() {
                Ok(guard) => guard,
                // The holder re-checks `requested` after releasing the lock,
                // and our request was counted before this attempt.
                Err(_) => return Ok(()),
            };
            loop {
                let target = scope.requested.load(Ordering::SeqCst);
                load().await?;
                scope.loaded.store(target, Ordering::SeqCst);
                if scope.requested.load(Ordering::SeqCst) == target {
                    break;
                }
            }
            drop(guard);
            // A request that came between the last check and the release
            // found the lock held and returned: take it over.
            if scope.requested.load(Ordering::SeqCst) == scope.loaded.load(Ordering::SeqCst) {
                return Ok(());
            }
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.scopes.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

/// Thread-safe trigger registry with per-scope cached lookups.
pub struct TriggerRegistry<S: Storage> {
    /// Per-scope quick-reject snapshots
    pub(super) cache: SnapshotCache,
    /// Storage backend for loading triggers
    pub(super) storage: Arc<S>,
    /// Per-scope reload coordination (no stampede, no lost invalidation)
    reloads: ReloadCoordinator,
}

impl<S: Storage> TriggerRegistry<S> {
    /// Create a new trigger registry
    ///
    /// # Arguments
    ///
    /// * `storage` - Storage backend for querying triggers
    /// * `ttl` - Time-to-live for cached snapshots (default: 5 minutes)
    pub fn new(storage: Arc<S>, ttl: Duration) -> Self {
        Self {
            cache: SnapshotCache::new(ttl, DEFAULT_MAX_SCOPES),
            storage,
            reloads: ReloadCoordinator::default(),
        }
    }

    /// Scope-aware quick check: could this event possibly match any triggers?
    ///
    /// O(1) against the scope's own snapshot. Returns `false` only when the
    /// event's scope has a FRESH snapshot that definitely excludes the event
    /// shape. Unknown or stale scopes fail OPEN — the trigger matcher
    /// performs the authoritative check against storage.
    pub fn could_have_matches_for_scope(
        &self,
        tenant_id: &str,
        repo_id: &str,
        branch: &str,
        workspace: &str,
        node_type: &str,
    ) -> bool {
        let key: ScopeKey = (
            tenant_id.to_string(),
            repo_id.to_string(),
            branch.to_string(),
        );
        match self.cache.get_fresh(&key) {
            // Belt-and-braces: the snapshot also records its own scope, so a
            // snapshot stored under the wrong key can never reject foreign
            // events.
            Some(snapshot) => {
                snapshot.could_have_matches_scoped(tenant_id, repo_id, branch, workspace, node_type)
            }
            // Never loaded, or past TTL: fail open.
            None => true,
        }
    }

    /// Make sure this scope has a FRESH snapshot, loading one if needed.
    ///
    /// The quick-reject is only authoritative for a loaded scope, and nothing
    /// used to load a scope until its first trigger EDIT — so most scopes
    /// failed open forever and every write in the system paid a full trigger
    /// evaluation (two unbounded workspace scans in the matcher). This makes
    /// the load event-driven: one storage read per scope per TTL, amortized
    /// across every event in that scope. Stampede-protected per scope by
    /// `invalidate`; a failed load keeps failing open.
    pub async fn ensure_loaded(&self, tenant_id: &str, repo_id: &str, branch: &str) {
        let key: ScopeKey = (
            tenant_id.to_string(),
            repo_id.to_string(),
            branch.to_string(),
        );
        if self.cache.get_fresh(&key).is_some() {
            return;
        }
        if let Err(e) = self.invalidate(tenant_id, repo_id, branch).await {
            tracing::warn!(
                tenant_id = %tenant_id,
                repo_id = %repo_id,
                branch = %branch,
                error = %e,
                "trigger registry load failed; quick-reject stays open for this scope"
            );
        }
    }

    /// Invalidate and reload triggers for ONE (tenant, repo, branch) scope.
    ///
    /// Other scopes' snapshots and reloads are untouched. When a reload of
    /// this scope is already running, the call returns at once and that
    /// reload runs again before it finishes, so the stored snapshot always
    /// reflects every definition change that was announced.
    pub async fn invalidate(&self, tenant_id: &str, repo_id: &str, branch: &str) -> Result<()> {
        let key: ScopeKey = (
            tenant_id.to_string(),
            repo_id.to_string(),
            branch.to_string(),
        );
        self.reloads
            .reload(&key, || self.reload_scope(tenant_id, repo_id, branch))
            .await
    }

    async fn reload_scope(&self, tenant_id: &str, repo_id: &str, branch: &str) -> Result<()> {
        tracing::info!(
            tenant_id = %tenant_id,
            repo_id = %repo_id,
            branch = %branch,
            "Reloading trigger registry scope"
        );

        let key: ScopeKey = (
            tenant_id.to_string(),
            repo_id.to_string(),
            branch.to_string(),
        );

        let start = Instant::now();
        let snapshot = match self.load_snapshot(tenant_id, repo_id, branch).await {
            Ok(snapshot) => snapshot,
            Err(e) => {
                // The definitions changed and the new ones could not be read:
                // the previous snapshot may lack a trigger, so it must not
                // quick-reject anything. Fail open until a load succeeds.
                self.cache.remove(&key);
                return Err(e);
            }
        };
        let elapsed = start.elapsed();

        let trigger_count = snapshot.triggers.len();
        let new_version = snapshot.version;
        self.cache.insert(key, Arc::new(snapshot));

        tracing::info!(
            tenant_id = %tenant_id,
            repo_id = %repo_id,
            branch = %branch,
            trigger_count = trigger_count,
            new_version = new_version,
            elapsed_ms = elapsed.as_millis(),
            "Trigger registry scope reloaded"
        );
        Ok(())
    }
}

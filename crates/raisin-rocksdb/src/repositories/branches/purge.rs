//! Reclaiming a deleted branch's data.
//!
//! `delete_branch` used to remove the branch RECORD and nothing else. Every key
//! the branch owned (its nodes and each index over them, embeddings, secrets,
//! translations) stayed in RocksDB, unreachable but still occupying space, and
//! a later branch created under the same name started on top of the old one's
//! entries. Long-lived agent sandboxes that are dropped and recreated made it
//! visible: hundreds of megabytes per cycle.
//!
//! A fork PHYSICALLY copies a source branch's entries under the new branch's
//! name (see `copy.rs`), so no branch depends on another branch's keys; the
//! data of a deleted branch is exactly the keys under its own prefix. Which
//! column families carry one is the fork's own classification
//! ([`BRANCH_CF_REGISTRY`]): every `Copied` entry has the branch at key part 2,
//! so one range per column family covers it, and a column family added to the
//! registry is purged by the same code.
//!
//! Not covered, deliberately: the `SkippedOnPurpose` families (derived caches,
//! watermarks, the audit log, which must outlive the branch it describes) and
//! repository-wide ones (revisions, tags, trees, which are shared).

use std::sync::Arc;

use raisin_error::Result;
use rocksdb::{WriteBatch, DB};

use super::cf_registry::cfs_to_copy;
use crate::cf_handle;

/// The key range of everything `branch` owns in a column family whose keys
/// start `{tenant}\0{repo}\0{branch}\0`: `[prefix\0, prefix\x01)`.
///
/// Ending at `\x01` instead of using the bare name keeps a branch whose name
/// is a prefix of another's (`agent_sandbox/a` and `agent_sandbox/a/b`) out of
/// the range: the separator after the name is part of both bounds.
fn branch_range(tenant: &str, repo: &str, branch: &str) -> (Vec<u8>, Vec<u8>) {
    let mut lo = Vec::with_capacity(tenant.len() + repo.len() + branch.len() + 3);
    lo.extend_from_slice(tenant.as_bytes());
    lo.push(0);
    lo.extend_from_slice(repo.as_bytes());
    lo.push(0);
    lo.extend_from_slice(branch.as_bytes());
    let mut hi = lo.clone();
    lo.push(0);
    hi.push(1);
    (lo, hi)
}

/// Delete every key `branch` owns, in one atomic batch. Returns the column
/// families purged.
pub(crate) fn purge_branch_keys(
    db: &DB,
    tenant: &str,
    repo: &str,
    branch: &str,
) -> Result<Vec<&'static str>> {
    if tenant.is_empty() || repo.is_empty() || branch.is_empty() {
        return Ok(Vec::new());
    }
    // The range is built from the names with `\0`/`\x01` as bounds: a name
    // carrying either (or any control byte) could reach into another branch.
    raisin_storage::agent_sandbox::validate_key_name("tenant", tenant)?;
    raisin_storage::agent_sandbox::validate_key_name("repository", repo)?;
    raisin_storage::agent_sandbox::validate_key_name("branch", branch)?;
    let (lo, hi) = branch_range(tenant, repo, branch);
    let mut batch = WriteBatch::default();
    let mut purged = Vec::new();
    for (name, _) in cfs_to_copy() {
        let cf = cf_handle(db, name)?;
        batch.delete_range_cf(cf, &lo, &hi);
        purged.push(name);
    }
    db.write(batch)
        .map_err(|e| raisin_error::Error::storage(e.to_string()))?;
    Ok(purged)
}

/// Compact the purged ranges so the space is actually returned. Runs a long,
/// synchronous RocksDB job: call it from a blocking thread, never inline.
pub(crate) fn compact_branch_ranges(db: &DB, tenant: &str, repo: &str, branch: &str) {
    let (lo, hi) = branch_range(tenant, repo, branch);
    for (name, _) in cfs_to_copy() {
        if let Ok(cf) = cf_handle(db, name) {
            db.compact_range_cf(cf, Some(&lo), Some(&hi));
        }
    }
}

/// Purge now, compact in the background. A failure to purge is logged and
/// never fails the delete: the record is already gone and a retry of the
/// delete (or the next repair) finishes it.
pub(crate) fn purge_branch_in_background(db: &Arc<DB>, tenant: &str, repo: &str, branch: &str) {
    match purge_branch_keys(db, tenant, repo, branch) {
        Ok(cfs) => {
            tracing::info!(
                tenant,
                repo,
                branch,
                column_families = cfs.len(),
                "branch data purged"
            );
            let db = Arc::clone(db);
            let (t, r, b) = (tenant.to_string(), repo.to_string(), branch.to_string());
            // Fire and forget: the delete does not wait for compaction.
            drop(tokio::task::spawn_blocking(move || {
                compact_branch_ranges(&db, &t, &r, &b)
            }));
        }
        Err(e) => {
            tracing::warn!(tenant, repo, branch, error = %e, "branch data could not be purged");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cf, RocksDBConfig, RocksDBStorage};

    fn key(branch: &str, rest: &str) -> Vec<u8> {
        format!("t\0r\0{branch}\0{rest}").into_bytes()
    }

    fn count(db: &DB, cf_name: &str, branch: &str) -> usize {
        let cf = cf_handle(db, cf_name).unwrap();
        let prefix = format!("t\0r\0{branch}\0").into_bytes();
        let mut opts = rocksdb::ReadOptions::default();
        opts.set_total_order_seek(true);
        db.iterator_cf_opt(
            cf,
            opts,
            rocksdb::IteratorMode::From(&prefix, rocksdb::Direction::Forward),
        )
        .filter_map(|r| r.ok())
        .take_while(|(k, _)| k.starts_with(&prefix))
        .count()
    }

    #[test]
    fn the_range_excludes_a_branch_that_shares_a_name_prefix() {
        let (lo, hi) = branch_range("t", "r", "agent_sandbox/a");
        assert!(key("agent_sandbox/a", "x") >= lo && key("agent_sandbox/a", "x") < hi);
        assert!(!(key("agent_sandbox/a/b", "x") >= lo && key("agent_sandbox/a/b", "x") < hi));
        assert!(!(key("agent_sandbox/ab", "x") >= lo && key("agent_sandbox/ab", "x") < hi));
        assert!(!(key("main", "x") >= lo && key("main", "x") < hi));
    }

    #[test]
    fn a_purge_removes_the_branch_in_every_forked_family_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = RocksDBConfig::default();
        config.path = dir.path().to_path_buf();
        let storage = RocksDBStorage::with_config(config).unwrap();
        let db = storage.db();
        let copied: Vec<&str> = cfs_to_copy().map(|(n, _)| n).collect();
        assert!(copied.contains(&cf::NODES) && copied.contains(&cf::PROPERTY_INDEX));

        for name in &copied {
            let cf = cf_handle(db, name).unwrap();
            for branch in [
                "agent_sandbox/a",
                "agent_sandbox/a/b",
                "agent_sandbox/ab",
                "main",
            ] {
                for i in 0..3 {
                    db.put_cf(cf, key(branch, &format!("k{i}")), b"v").unwrap();
                }
            }
        }
        // A family the fork skips on purpose is not touched.
        let audit = cf_handle(db, cf::AUDIT_LOG).unwrap();
        db.put_cf(audit, key("agent_sandbox/a", "entry"), b"v")
            .unwrap();

        let purged = purge_branch_keys(db, "t", "r", "agent_sandbox/a").unwrap();
        assert_eq!(purged.len(), copied.len());
        compact_branch_ranges(db, "t", "r", "agent_sandbox/a");

        for name in &copied {
            assert_eq!(
                count(db, name, "agent_sandbox/a"),
                0,
                "{name} still holds the branch"
            );
            for other in ["agent_sandbox/a/b", "agent_sandbox/ab", "main"] {
                assert_eq!(count(db, name, other), 3, "{name} lost {other}");
            }
        }
        assert_eq!(
            count(db, cf::AUDIT_LOG, "agent_sandbox/a"),
            1,
            "the audit log outlives the branch"
        );
    }

    #[test]
    fn an_empty_name_purges_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = RocksDBConfig::default();
        config.path = dir.path().to_path_buf();
        let storage = RocksDBStorage::with_config(config).unwrap();
        assert!(purge_branch_keys(storage.db(), "t", "r", "")
            .unwrap()
            .is_empty());
        assert!(purge_branch_keys(storage.db(), "", "r", "main")
            .unwrap()
            .is_empty());
    }

    /// A name with a separator or control byte would widen the delete range
    /// into a neighbor: refused, and the neighbor survives.
    #[test]
    fn a_name_with_a_separator_purges_nothing_and_the_neighbor_survives() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = RocksDBConfig::default();
        config.path = dir.path().to_path_buf();
        let storage = RocksDBStorage::with_config(config).unwrap();
        let db = storage.db();
        let nodes = cf_handle(db, cf::NODES).unwrap();
        db.put_cf(nodes, key("main", "k"), b"v").unwrap();
        db.put_cf(nodes, key("main\0x", "k"), b"v").unwrap();

        for (t, r, b) in [
            ("t", "r", "main\0"),
            ("t", "r", "a\0b"),
            ("t", "r", "a\x01"),
            ("t\0r", "x", "main"),
            ("t", "r\0main", "x"),
        ] {
            assert!(purge_branch_keys(db, t, r, b).is_err(), "{t:?} {r:?} {b:?}");
        }
        assert_eq!(count(db, cf::NODES, "main"), 2);
    }
}

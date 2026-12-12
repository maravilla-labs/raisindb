// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! Agent sandbox branches.
//!
//! Every agent may have one long-lived branch, `agent_sandbox/<agent key>`, on
//! which its tools, helpers and functions run for real while a trial is going
//! on, without touching main. The branch name is never chosen by a caller: it
//! is derived here from the run's own agent reference, so an agent can reach
//! its own sandbox and no other branch.
//!
//! A function running on such a branch is confined to it: whatever the engine
//! cannot keep inside a branch (email, schedules, flows, identities, plugins,
//! outbound writes over HTTP) is refused. See `RaisinFunctionApi`.

/// Prefix of every agent sandbox branch name.
pub const AGENT_SANDBOX_PREFIX: &str = "agent_sandbox/";

/// Whether `branch` is an agent sandbox branch.
pub fn is_agent_sandbox(branch: &str) -> bool {
    branch.starts_with(AGENT_SANDBOX_PREFIX)
}

/// The agent key of an agent reference (`"functions:/agents/helper"`,
/// `"/agents/helper"`): the last path segment, reduced to `[A-Za-z0-9_-]`.
/// `None` when nothing usable is left.
pub fn agent_key(agent_ref: &str) -> Option<String> {
    let path = agent_ref.rsplit_once(':').map_or(agent_ref, |(_, p)| p);
    let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let key: String = last
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    (!key.is_empty()).then_some(key)
}

/// The sandbox branch of the agent `agent_ref` names.
pub fn agent_sandbox_branch(agent_ref: &str) -> Option<String> {
    agent_key(agent_ref).map(|k| format!("{AGENT_SANDBOX_PREFIX}{k}"))
}

// ---- the reset gate -------------------------------------------------------
//
// A reset replaces everything a branch holds. A tool call running on that
// branch at the same moment would read a half-copied keyspace or write into
// the range being purged. Every tool call on a sandbox holds the branch's gate
// for READING while it runs; a reset takes it for WRITING, so it waits for the
// calls in flight and keeps new ones out (a waiting writer makes
// `try_enter_branch` fail) until it is done. Per process: a reset applied on a
// replica takes the replica's own gate.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use once_cell::sync::Lazy;
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

static GATES: Lazy<Mutex<HashMap<String, Arc<RwLock<()>>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn gate(tenant: &str, repo: &str, branch: &str) -> Arc<RwLock<()>> {
    let key = format!("{tenant}\0{repo}\0{branch}");
    let mut gates = GATES.lock().unwrap_or_else(|p| p.into_inner());
    gates.entry(key).or_default().clone()
}

/// Enter a branch to run a tool call on it. `None` while a reset of the branch
/// is running or waiting to run: the caller answers "try again", it never runs
/// the call on a branch that is being replaced. Hold the guard for the whole call.
pub fn try_enter_branch(
    tenant: &str,
    repo: &str,
    branch: &str,
) -> Option<OwnedRwLockReadGuard<()>> {
    gate(tenant, repo, branch).try_read_owned().ok()
}

/// Take a branch for a reset: waits for the calls in flight to finish and keeps
/// new ones out until the guard is dropped.
pub async fn lock_branch_for_reset(
    tenant: &str,
    repo: &str,
    branch: &str,
) -> OwnedRwLockWriteGuard<()> {
    gate(tenant, repo, branch).write_owned().await
}

/// Refuse a tenant, repository or branch name that cannot safely be part of a
/// storage key. Keys are `{tenant}\0{repo}\0{branch}\0…`, and a purge deletes
/// the range `[…{branch}\0, …{branch}\x01)`: a name carrying a separator or any
/// other control byte could make that range (or a prefix scan) cover another
/// branch's keys. `kind` is only used in the message.
pub fn validate_key_name(kind: &str, name: &str) -> raisin_error::Result<()> {
    if name.is_empty() {
        return Err(raisin_error::Error::Validation(format!(
            "{kind} name must not be empty"
        )));
    }
    if let Some(bad) = name.chars().find(|c| c.is_control()) {
        return Err(raisin_error::Error::Validation(format!(
            "{kind} name contains a control character (U+{:04X}), which is not allowed",
            bad as u32
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_branch_is_derived_from_the_agent_reference() {
        assert_eq!(
            agent_sandbox_branch("functions:/agents/helper").as_deref(),
            Some("agent_sandbox/helper")
        );
        assert_eq!(
            agent_sandbox_branch("/agents/studio-builder/").as_deref(),
            Some("agent_sandbox/studio-builder")
        );
        assert_eq!(
            agent_sandbox_branch("helper").as_deref(),
            Some("agent_sandbox/helper")
        );
    }

    #[test]
    fn nothing_a_caller_writes_can_name_another_branch() {
        // Separators and dots are dropped from the key, so no reference can
        // produce `main` or a nested/other branch name.
        assert_eq!(
            agent_sandbox_branch("functions:/agents/../main").as_deref(),
            Some("agent_sandbox/main")
        );
        assert!(agent_sandbox_branch("functions:/agents/..").is_none());
        assert!(agent_sandbox_branch("").is_none());
        assert!(agent_sandbox_branch("/").is_none());
        assert!(is_agent_sandbox(&agent_sandbox_branch("a:/x/y z").unwrap()));
        assert!(!is_agent_sandbox("main"));
        assert!(!is_agent_sandbox("agent_sandbox"));
    }

    #[test]
    fn key_names_refuse_separators_and_control_bytes() {
        for bad in ["a\0b", "a\x01b", "a\nb", "\0", "a\x7fb", ""] {
            assert!(validate_key_name("branch", bad).is_err(), "{bad:?}");
        }
        for ok in ["main", "agent_sandbox/helper", "feature/x-1", "ünï"] {
            assert!(validate_key_name("branch", ok).is_ok(), "{ok:?}");
        }
    }

    #[tokio::test]
    async fn a_reset_waits_for_calls_in_flight_and_keeps_new_ones_out() {
        let call = try_enter_branch("t", "r", "agent_sandbox/g").expect("free branch");
        let reset = tokio::spawn(lock_branch_for_reset("t", "r", "agent_sandbox/g"));
        tokio::task::yield_now().await;
        // The reset is waiting on the running call: nobody new gets in.
        assert!(try_enter_branch("t", "r", "agent_sandbox/g").is_none());
        // Another branch is not affected.
        assert!(try_enter_branch("t", "r", "agent_sandbox/other").is_some());
        drop(call);
        let guard = reset.await.unwrap();
        assert!(try_enter_branch("t", "r", "agent_sandbox/g").is_none());
        drop(guard);
        assert!(try_enter_branch("t", "r", "agent_sandbox/g").is_some());
    }
}

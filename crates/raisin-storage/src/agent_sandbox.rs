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
}

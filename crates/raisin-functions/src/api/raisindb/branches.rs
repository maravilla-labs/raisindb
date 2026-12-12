// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! Branch operation implementations for RaisinFunctionApi

use raisin_error::Result;
use serde_json::Value;

use super::RaisinFunctionApi;

impl RaisinFunctionApi {
    pub(crate) async fn impl_branch_diff(&self, branch: &str, base_branch: &str) -> Result<Value> {
        let callback = self.callbacks.branch_diff.as_ref().ok_or_else(|| {
            raisin_error::Error::Validation("Branch diff callback not configured".to_string())
        })?;

        callback(branch.to_string(), base_branch.to_string()).await
    }

    pub(crate) async fn impl_branch_compare(
        &self,
        branch: &str,
        base_branch: &str,
    ) -> Result<Value> {
        let callback = self.callbacks.branch_compare.as_ref().ok_or_else(|| {
            raisin_error::Error::Validation("Branch compare callback not configured".to_string())
        })?;

        callback(branch.to_string(), base_branch.to_string()).await
    }

    /// `raisin.branches.reset(branch, fromBranch)`: discard an agent sandbox's
    /// writes (or take main's new state) by replacing its data and head with
    /// `fromBranch`'s. Only a system caller may, only an `agent_sandbox/*`
    /// branch may be the target (the management API resets any other branch),
    /// and not from inside a sandbox itself.
    pub(crate) async fn impl_branch_reset(&self, branch: &str, from_branch: &str) -> Result<Value> {
        self.refuse_on_sandbox("raisin.branches.reset")?;
        let is_system = match &self.context.auth_context {
            None => true,
            Some(a) => a.is_system,
        };
        if !is_system {
            return Err(raisin_error::Error::Forbidden(
                "raisin.branches.reset is for system callers".to_string(),
            ));
        }
        if !raisin_storage::agent_sandbox::is_agent_sandbox(branch) {
            return Err(raisin_error::Error::Forbidden(format!(
                "raisin.branches.reset only resets agent sandbox branches, not '{branch}'"
            )));
        }
        let callback = self.callbacks.branch_reset.as_ref().ok_or_else(|| {
            raisin_error::Error::Validation("Branch reset callback not configured".to_string())
        })?;

        callback(branch.to_string(), from_branch.to_string()).await
    }

    pub(crate) async fn impl_branch_copy_nodes(
        &self,
        source_branch: &str,
        target_branch: &str,
        opts: Value,
    ) -> Result<Value> {
        let callback = self.callbacks.branch_copy_nodes.as_ref().ok_or_else(|| {
            raisin_error::Error::Validation("Branch copy-nodes callback not configured".to_string())
        })?;

        callback(source_branch.to_string(), target_branch.to_string(), opts).await
    }
}

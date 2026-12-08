//! The code of a function that runs privileged is privileged.
//!
//! A function whose `execution_context` is `system` (or that may escalate to
//! admin) runs its code with those rights, so writing a node under it (its
//! entry file, a module), moving one in or out, or copying one in is running
//! code as the system. Only the system, a system administrator, or a grant
//! whose `fields` names every written key (`rls_filter::function_guard`) does.
//! Functions are loaded only from the functions workspace, so that is where
//! their code is looked for.

use raisin_core::services::function_invoke_access::FUNCTIONS_WORKSPACE;
use raisin_core::services::rls_filter;
use raisin_error::Result;
use raisin_models::auth::AuthContext;
use raisin_storage::{NodeRepository, Storage, StorageScope};

use crate::transaction::RocksDBTransaction;

/// The path of the nearest function above `path` (not `path` itself) that runs
/// privileged, if any. `None` for every other workspace and for the system.
pub(crate) async fn privileged_function_above(
    tx: &RocksDBTransaction,
    scope: (&str, &str, &str),
    workspace: &str,
    path: &str,
    auth: Option<&AuthContext>,
) -> Result<Option<String>> {
    let unrestricted =
        auth.is_some_and(|a| a.is_system || a.permissions().is_some_and(|p| p.is_system_admin));
    if workspace != FUNCTIONS_WORKSPACE || unrestricted {
        return Ok(None);
    }
    let (tenant_id, repo_id, branch) = scope;
    let mut current = path.trim_end_matches('/');
    while let Some((parent, _)) = current.rsplit_once('/') {
        if parent.is_empty() {
            break;
        }
        let node = tx
            .storage
            .nodes()
            .get_by_path(
                StorageScope::new(tenant_id, repo_id, branch, workspace),
                parent,
                None,
            )
            .await?;
        if let Some(n) = node {
            if rls_filter::is_function_type(&n.node_type, &n.effective_supertypes()) {
                return Ok(rls_filter::runs_privileged(&n).then(|| n.path.clone()));
            }
        }
        current = parent;
    }
    Ok(None)
}

/// Refuse moving or copying a node into or out of the code of a privileged
/// function, unless the caller is the system or a system administrator.
pub(crate) fn refuse_code_move(
    auth: Option<&AuthContext>,
    workspace: &str,
    branch: &str,
    function: Option<String>,
    what: &str,
) -> Result<()> {
    let Some(function) = function else {
        return Ok(());
    };
    let scope = raisin_models::permissions::PermissionScope::new(workspace, branch);
    let refused = match auth {
        Some(a) => rls_filter::privileged_code_move_refused(a, &scope, &function),
        None => true,
    };
    if refused {
        return Err(raisin_error::Error::PermissionDenied(format!(
            "Cannot {what}: '{function}' runs as the system, and its code is changed only by an administrator"
        )));
    }
    Ok(())
}

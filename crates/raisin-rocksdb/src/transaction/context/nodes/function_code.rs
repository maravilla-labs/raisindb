//! Code is restructured only by the system or a system administrator.
//!
//! In the functions workspace a move, rename or copy writes no key, but it
//! replaces code all the same (an entry file or a `../dir/` module is found by
//! its path), so it is refused to everyone else (`rls_filter::function_guard`).
//! Without an auth context only a content import does it.

use raisin_core::services::rls_filter;
use raisin_error::Result;
use raisin_models::auth::AuthContext;
use raisin_models::permissions::PermissionScope;

/// Refuse moving, renaming or copying `path` in `workspace` unless the caller
/// may restructure code there.
pub(crate) fn refuse_code_restructure(
    auth: Option<&AuthContext>,
    content_import: bool,
    workspace: &str,
    branch: &str,
    path: &str,
    what: &str,
) -> Result<()> {
    let scope = PermissionScope::new(workspace, branch);
    let refused = match auth {
        Some(a) => rls_filter::code_restructure_refused(a, &scope, path),
        None => !content_import && workspace == rls_filter::FUNCTIONS_WORKSPACE,
    };
    if refused {
        return Err(raisin_error::Error::PermissionDenied(format!(
            "Cannot {what}: the functions workspace is restructured only by an administrator"
        )));
    }
    Ok(())
}

//! What a function runs with is not an editor's to set.
//!
//! A `raisin:Function` (or any type that extends it or mixes it in) carries the
//! keys that decide its privileges: `execution_context: system` runs it as the
//! system, `requiresAdmin` lets it escalate, the policies open the network,
//! secrets, identities and mail to it. Those keys are guarded on the type in
//! every workspace, like a principal's: only the system, a system administrator
//! or a grant whose `fields` names the key sets them.
//!
//! The functions workspace is code: functions, the files and modules they load
//! (an entry file or a `../dir/` import may sit anywhere in the workspace, also
//! outside the function's own folder), the triggers that decide when they run,
//! the flows that call them, the agents that use them as tools. A function that
//! runs as the system runs whatever of that it loads, so no write there is an
//! ordinary editor's: every key of every node needs a grant whose `fields`
//! names it, and a move, rename or copy (which writes no key, but replaces code
//! all the same) is the system's or a system administrator's. The system
//! (package install, the engine) and administrators write it as before; no
//! stock or Studio role grants writes there.

use raisin_models::auth::AuthContext;
use raisin_models::nodes::properties::PropertyValue;
use raisin_models::nodes::Node;
use raisin_models::permissions::{Operation, PermissionScope};

use super::fields::shortcut;

/// The workspace functions are loaded from (and their code, triggers and flows).
pub const FUNCTIONS_WORKSPACE: &str = "functions";

/// Whether `scope` is the functions workspace.
pub(super) fn is_functions_workspace(scope: &PermissionScope) -> bool {
    scope.workspace == FUNCTIONS_WORKSPACE
}

/// The function node type.
pub const FUNCTION_TYPE: &str = "raisin:Function";

/// The keys that decide what a function may do, guarded on every function.
pub const FUNCTION_PRIVILEGE_KEYS: &[&str] = &[
    "execution_context",
    "requiresAdmin",
    "network_policy",
    "secret_policy",
    "identity_policy",
    "email_policy",
    "resource_limits",
    "mcp_proxy",
];

/// The above, and what selects the code, for a function that runs privileged.
const PRIVILEGED_FUNCTION_KEYS: &[&str] = &[
    "execution_context",
    "requiresAdmin",
    "network_policy",
    "secret_policy",
    "identity_policy",
    "email_policy",
    "resource_limits",
    "mcp_proxy",
    "entry_file",
    "language",
];

/// Whether a node of `node_type` with the membership set `supertypes` is a
/// function.
pub fn is_function_type(node_type: &str, supertypes: &[String]) -> bool {
    node_type == FUNCTION_TYPE || supertypes.iter().any(|t| t == FUNCTION_TYPE)
}

/// Whether a stored function runs with more than its caller's rights:
/// `execution_context: system`, or admin escalation allowed.
pub fn runs_privileged(node: &Node) -> bool {
    let system = matches!(
        node.properties.get("execution_context"),
        Some(PropertyValue::String(s)) if s == "system"
    );
    let escalates = matches!(
        node.properties.get("requiresAdmin"),
        Some(PropertyValue::Boolean(true))
    );
    system || escalates
}

/// The function keys guarded on a node of `node_type` / `supertypes`; `stored`
/// is the node as stored (an update), whose privilege adds the code keys.
pub(super) fn function_keys(
    node_type: &str,
    supertypes: &[String],
    stored: Option<&Node>,
) -> &'static [&'static str] {
    if !is_function_type(node_type, supertypes) {
        return &[];
    }
    match stored {
        Some(n) if runs_privileged(n) => PRIVILEGED_FUNCTION_KEYS,
        _ => FUNCTION_PRIVILEGE_KEYS,
    }
}

/// Whether the caller may NOT move, rename or copy a node at `path` in the
/// workspace of `scope`: in the functions workspace only the system and a
/// system administrator restructure code.
pub fn code_restructure_refused(auth: &AuthContext, scope: &PermissionScope, path: &str) -> bool {
    is_functions_workspace(scope) && shortcut(auth, scope, path, Operation::Update) != Some(true)
}

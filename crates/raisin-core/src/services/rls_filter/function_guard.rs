//! What a function runs with is not an editor's to set.
//!
//! A `raisin:Function` (or any type that extends it or mixes it in) carries the
//! keys that decide its privileges: `execution_context: system` runs it as the
//! system, `requiresAdmin` lets it escalate, the policies open the network,
//! secrets, identities and mail to it. Those keys are guarded on the type in
//! every workspace, like a principal's: only the system, a system administrator
//! or a grant whose `fields` names the key sets them.
//!
//! A function that runs privileged makes its code privileged too: editing its
//! `entry_file` / `language`, or writing any node under it (its code assets),
//! is running code as the system. Those writes need the same explicit grant.

use raisin_models::auth::AuthContext;
use raisin_models::nodes::properties::PropertyValue;
use raisin_models::nodes::Node;
use raisin_models::permissions::{Operation, PermissionScope};

use super::candidate_node;
use super::context::evaluate_rel_condition;
use super::fields::{create_grants, shortcut, uncovered};
use super::matching::matching_permissions;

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

/// Which of `keys` the caller may NOT write on a node under a function that
/// runs privileged (its code): every key needs a grant whose `fields` names it
/// (or the system, or a system administrator). `existing` is the stored node
/// for an update, `None` for a create (or a node moved in) at `path`.
pub fn forbidden_privileged_code_fields(
    path: &str,
    node_type: &str,
    existing: Option<&Node>,
    keys: &[String],
    auth: &AuthContext,
    scope: &PermissionScope,
) -> Vec<String> {
    if keys.is_empty() {
        return Vec::new();
    }
    let op = if existing.is_some() {
        Operation::Update
    } else {
        Operation::Create
    };
    match shortcut(auth, scope, path, op) {
        Some(true) => return Vec::new(),
        Some(false) => return keys.to_vec(),
        None => {}
    }
    let Some(perms) = auth.permissions() else {
        return keys.to_vec();
    };
    let candidate;
    let (target, grants) = match existing {
        Some(n) => (
            n,
            matching_permissions(n, &perms.permissions, scope, Operation::Update),
        ),
        None => {
            candidate = candidate_node(path, node_type);
            (
                &candidate,
                create_grants(path, node_type, &perms.permissions, scope),
            )
        }
    };
    // A graph (`RELATES`) condition is not evaluated here: it covers nothing
    // (fail closed).
    let grants: Vec<_> = grants
        .into_iter()
        .filter(|p| match &p.condition {
            Some(c) => evaluate_rel_condition(c, target, auth),
            None => true,
        })
        .collect();
    let all: Vec<&str> = keys.iter().map(String::as_str).collect();
    uncovered(keys, &grants, &all)
}

/// Whether the caller may move a node into, or out of, the code of a function
/// that runs privileged (`None`: allowed). Only the system and a system
/// administrator do: a move writes no field, but it replaces code all the same.
pub fn privileged_code_move_refused(
    auth: &AuthContext,
    scope: &PermissionScope,
    path: &str,
) -> bool {
    shortcut(auth, scope, path, Operation::Update) != Some(true)
}

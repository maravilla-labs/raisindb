//! Field-level limits on WRITES.
//!
//! A grant's `fields` / `except_fields` used to apply to reads only: a role
//! that could update a node could change every property of it, whatever its
//! grant listed. These functions apply the same lists to the properties a write
//! CHANGES:
//!
//! * an UPDATE may change a property only when a grant that admits the update
//!   (operation, scope, path, node type, condition true on the STORED node)
//!   covers it. Grants are additive here as everywhere: the properties covered
//!   by two grants are the union of both, and one grant without `fields` /
//!   `except_fields` covers every property (no change for such grants);
//! * a CREATE may set a property only when a grant that admits the create
//!   (same rule, condition evaluated on the candidate node of
//!   [`super::can_create_at_path`]) covers it.
//!
//! Only CHANGED properties are judged: a client that echoes back a property
//! it may not write, unchanged, is not refused. Reserved `$` keys are judged
//! like any other key, except the ones the engine itself stamps on every write
//! AFTER this check ([`SERVER_STAMPED_KEYS`]: the membership sets). The write
//! paths strip client-supplied reserved keys before the check (they never reach
//! storage), so a `$` key that appears here is a stored one being removed. The
//! system context, a system administrator and the visitor zone decide as for
//! the operation itself.
//!
//! PRINCIPAL KEYS. The permission service reads a signed-in user's rights from
//! the `roles` / `groups` of their own `raisin:User` node, a group's roles from
//! the group node and a role's grants from the role node, all in
//! `raisin:access_control` ([`PRINCIPAL_KEYS`]). A grant WITHOUT a field list
//! does not cover those keys there: only a grant whose `fields` names the key
//! (a deliberate delegation), the system context or a system administrator may
//! write them. Without this the stock "update your own user node" grant let
//! every user add themselves to any group.
//!
//! These answer WHICH keys are refused; the caller has already decided that the
//! operation itself is allowed (`can_perform` / `can_create_at_path`).

use std::collections::{BTreeSet, HashMap};

use raisin_models::auth::AuthContext;
use raisin_models::nodes::properties::PropertyValue;
use raisin_models::nodes::{Node, RESERVED_MIXINS_KEY, RESERVED_SUPERTYPES_KEY};
use raisin_models::permissions::{Operation, Permission, PermissionScope};
use raisin_models::StorageTimestamp;
use raisin_rel::eval::RelationResolver;

use super::context::{evaluate_rel_condition, evaluate_rel_condition_async};
use super::matching::matching_permissions;
use super::{candidate_node, visitor_zone};

/// The reserved keys the engine stamps on every write after the field check
/// (`set_effective_types`): never the caller's, never judged.
pub const SERVER_STAMPED_KEYS: [&str; 2] = [RESERVED_MIXINS_KEY, RESERVED_SUPERTYPES_KEY];

fn server_stamped(key: &str) -> bool {
    SERVER_STAMPED_KEYS.contains(&key)
}

/// The property keys a write changes: added, removed, or holding a different
/// value ([`same_value`]: the same value in another representation is not a
/// change). Sorted; only the [`SERVER_STAMPED_KEYS`] are left out.
pub fn changed_property_keys(
    before: &HashMap<String, PropertyValue>,
    after: &HashMap<String, PropertyValue>,
) -> Vec<String> {
    let mut keys: BTreeSet<&String> = BTreeSet::new();
    for (k, v) in after {
        match before.get(k) {
            Some(stored) if same_value(stored, v) => {}
            _ => {
                keys.insert(k);
            }
        }
    }
    for k in before.keys() {
        if !after.contains_key(k) {
            keys.insert(k);
        }
    }
    keys.into_iter()
        .filter(|k| !server_stamped(k))
        .cloned()
        .collect()
}

/// Whether a written value is the stored one, possibly in another
/// representation.
///
/// The write paths do not all build values alike: a value written through the
/// typed deserializer (node API, functions) holds an RFC3339 string as `Date`
/// and a list as `Vector`, while SQL DML (`SET properties = properties ||
/// $1::jsonb`) renders the stored bag to JSON and reads it back with
/// `PropertyValue::from_json`, which keeps strings and arrays as they are.
/// Compared with `!=`, a write that echoed an untouched `Date` (now a `String`)
/// or an empty `Vector` (now an `Array`) "changed" it, and a field-limited
/// grant refused a write that changed nothing.
///
/// One-sided on purpose: the STORED value is the reference. The written value
/// is the same when it equals the stored one; when the stored value is a
/// `Date` and the written one a string naming that instant; or when it equals
/// the stored value's JSON round trip (`PropertyValue::into_json_round_trip`,
/// the very conversion the SQL path applies to the stored value). The written
/// value is never round-tripped. Anything else is a change: another instant,
/// another element, `null` in place of a value, a number of another kind, a
/// string for a number, a `Date` written over a stored string.
///
/// Equivalence only ever KEEPS what is stored: the write path puts the stored
/// value back for every key judged the same that the caller may not change
/// ([`representation_only_keys`]), so another representation is never
/// persisted through a field the caller has no grant on.
pub fn same_value(stored: &PropertyValue, written: &PropertyValue) -> bool {
    if stored == written {
        return true;
    }
    if let (PropertyValue::Date(d), PropertyValue::String(s)) = (stored, written) {
        return serde_json::from_value::<StorageTimestamp>(serde_json::Value::String(s.clone()))
            .is_ok_and(|t| &t == d);
    }
    *written == stored.clone().into_json_round_trip()
}

/// The keys a write holds in another representation than the stored one, the
/// value unchanged ([`same_value`] but not equal): sorted, without the
/// [`SERVER_STAMPED_KEYS`]. Not in [`changed_property_keys`]; the write path
/// restores the stored value of those the caller may not change.
pub fn representation_only_keys(
    before: &HashMap<String, PropertyValue>,
    after: &HashMap<String, PropertyValue>,
) -> Vec<String> {
    let mut keys: Vec<String> = after
        .iter()
        .filter(|(k, v)| {
            !server_stamped(k)
                && before
                    .get(*k)
                    .is_some_and(|stored| stored != *v && same_value(stored, v))
        })
        .map(|(k, _)| k.clone())
        .collect();
    keys.sort();
    keys
}

/// Put the stored value back for `keys` (those of [`representation_only_keys`]
/// the caller may not change), so the write persists exactly what was stored.
/// A key missing on either side is left alone.
pub fn keep_stored_values(
    stored: &HashMap<String, PropertyValue>,
    written: &mut HashMap<String, PropertyValue>,
    keys: &[String],
) {
    for key in keys {
        if let (Some(value), Some(slot)) = (stored.get(key), written.get_mut(key)) {
            *slot = value.clone();
        }
    }
}

/// The top-level property keys a write of `property_path` may change
/// (`NodeService::update_property_by_path`), under EVERY interpretation a
/// storage backend gives the path: RocksDB stores the path literally as one
/// key (`"status.x"` is a key of its own), the in-memory store walks it
/// (split on `.`, empty segments skipped, `[n]` an index), so its first field
/// is the key it changes. Both are returned (sorted, unique) and both must be
/// covered. Reserved `$` keys are NOT left out: here the caller names the key,
/// nothing server-stamps it. An empty path is returned as the empty key, which
/// no field list covers.
pub fn property_path_write_keys(property_path: &str) -> Vec<String> {
    let mut keys: BTreeSet<String> = BTreeSet::new();
    keys.insert(property_path.to_string());
    let walked = property_path
        .split('.')
        .map(|seg| seg.split('[').next().unwrap_or_default())
        .find(|f| !f.is_empty());
    if let Some(f) = walked {
        keys.insert(f.to_string());
    }
    keys.into_iter().collect()
}

/// Every key a new node sets, sorted; only the [`SERVER_STAMPED_KEYS`] are left out.
pub fn set_property_keys(properties: &HashMap<String, PropertyValue>) -> Vec<String> {
    let mut keys: Vec<String> = properties
        .keys()
        .filter(|k| !server_stamped(k))
        .cloned()
        .collect();
    keys.sort();
    keys
}

/// The workspace the permission service reads principals from.
const ACL_WORKSPACE: &str = "raisin:access_control";

/// Per principal node type, the keys that decide someone's rights (or who a
/// node is): `user_id` / `email` pick the user node a sign-in resolves to,
/// `status` / `can_login` / `birth_date` gate the account, `groups` / `roles`
/// / `inherits` / `permissions` are the rights themselves, `role_id` /
/// `group_id` are what a role or group is found by.
pub const PRINCIPAL_KEYS: &[(&str, &[&str])] = &[
    (
        "raisin:User",
        &[
            "user_id",
            "email",
            "status",
            "can_login",
            "birth_date",
            "groups",
            "roles",
        ],
    ),
    ("raisin:Group", &["group_id", "roles"]),
    ("raisin:Role", &["role_id", "inherits", "permissions"]),
    // An agent is a principal too (`agent_auth`): its `roles` / `groups` are
    // what it runs under (`execution_context: "agent"`), `anonymous` holds the
    // roles its tools get for a visitor, and `execution_context` says whether
    // its tools run as the system. It extends raisin:User, so the user keys
    // come with it.
    (
        "raisin:Agent",
        &[
            "user_id",
            "email",
            "status",
            "can_login",
            "birth_date",
            "groups",
            "roles",
            "anonymous",
            "execution_context",
        ],
    ),
];

/// The configured agent (`raisin:AIAgent`, from the ai-tools package, in
/// `functions`): the node `agent_auth::resolve_agent_context` reads. Its
/// `allow_anonymous` / `anonymous` decide what an anonymous visitor's tools
/// may do.
const AI_AGENT_KEYS: &[&str] = &[
    "roles",
    "groups",
    "allow_anonymous",
    "anonymous",
    "execution_context",
];

/// Every agent node type: a node that is one of these (its own type, an
/// `extends` ancestor or a mixin, see [`Node::is_a`]) is an agent, and only an
/// agent is run as one (`agent_auth`).
pub const AGENT_TYPES: &[&str] = &["raisin:Agent", "raisin:AIAgent"];

/// Principal types whose keys are protected in EVERY workspace: an agent is
/// resolved from whatever workspace it is configured in, not only from
/// `raisin:access_control`.
const PRINCIPAL_ANYWHERE: &[&str] = AGENT_TYPES;

/// Whether `node` is an agent (by type, supertype or mixin).
pub fn is_agent(node: &Node) -> bool {
    AGENT_TYPES.iter().any(|t| node.is_a(t))
}

/// The principal type a node of `node_type` with the membership set
/// `supertypes` (its `extends` ancestors and mixins) is: the most specific
/// first, so a `raisin:Agent` (which extends `raisin:User`) is an agent.
fn principal_type_of(node_type: &str, supertypes: &[String]) -> Option<&'static str> {
    let is = |t: &str| node_type == t || supertypes.iter().any(|s| s == t);
    [
        "raisin:AIAgent",
        "raisin:Agent",
        "raisin:User",
        "raisin:Group",
        "raisin:Role",
    ]
    .into_iter()
    .find(|t| is(t))
}

/// The principal keys of a node of `node_type` with the membership set
/// `supertypes`, in the workspace of `scope` (empty for any other type, and
/// outside `raisin:access_control` for every type but an agent). A subtype
/// or a type that mixes a principal type in has its keys.
pub fn principal_keys_of(
    scope: &PermissionScope,
    node_type: &str,
    supertypes: &[String],
) -> &'static [&'static str] {
    let Some(kind) = principal_type_of(node_type, supertypes) else {
        return &[];
    };
    if scope.workspace != ACL_WORKSPACE && !PRINCIPAL_ANYWHERE.contains(&kind) {
        return &[];
    }
    if kind == "raisin:AIAgent" {
        return AI_AGENT_KEYS;
    }
    PRINCIPAL_KEYS
        .iter()
        .find(|(t, _)| *t == kind)
        .map(|(_, k)| *k)
        .unwrap_or(&[])
}

/// [`principal_keys_of`] by the type name alone (no supertypes known).
pub fn principal_keys(scope: &PermissionScope, node_type: &str) -> &'static [&'static str] {
    principal_keys_of(scope, node_type, &[])
}

/// The principal keys of a stored node (its stamped membership set).
fn node_principal_keys(scope: &PermissionScope, node: &Node) -> &'static [&'static str] {
    principal_keys_of(scope, &node.node_type, &node.effective_supertypes())
}

/// The keys only an explicit field grant (one whose `fields` names the key)
/// covers on a write.
#[derive(Clone, Copy)]
pub(super) enum Guard {
    /// These keys (a principal's, a function's privilege keys).
    Keys(&'static [&'static str]),
    /// Every key: a node of the functions workspace (`function_guard`).
    All,
}

impl Guard {
    fn covers(self, key: &str) -> bool {
        match self {
            Guard::Keys(k) => k.contains(&key),
            Guard::All => true,
        }
    }
}

/// What a write of a node of `node_type` / `supertypes` in `scope` guards:
/// in the functions workspace every key of every node (code, triggers, flows,
/// functions and agents all decide what runs, and how); elsewhere a
/// principal's keys or a function's privilege keys (by type, see
/// `function_guard`). `stored` is the node as stored, for an update.
fn guarded_keys(
    scope: &PermissionScope,
    node_type: &str,
    supertypes: &[String],
    stored: Option<&Node>,
) -> Guard {
    if super::function_guard::is_functions_workspace(scope) {
        return Guard::All;
    }
    match principal_keys_of(scope, node_type, supertypes) {
        [] => Guard::Keys(super::function_guard::function_keys(
            node_type, supertypes, stored,
        )),
        keys => Guard::Keys(keys),
    }
}

/// Whether a write that changes a node's type from `old_type` to `new_type`
/// turns a node into a principal or a function, or one into something else,
/// by a caller who is neither the system nor a system administrator. Such a change
/// would set or drop every principal key at once.
pub fn principal_type_change_refused(
    auth: &AuthContext,
    scope: &PermissionScope,
    path: &str,
    old: (&str, &[String]),
    new: (&str, &[String]),
) -> bool {
    if old.0 == new.0 {
        return false;
    }
    let function = |t: (&str, &[String])| super::function_guard::is_function_type(t.0, t.1);
    // In the functions workspace a type decides what runs (a trigger, a flow,
    // an asset): any type change there is an administrator's.
    if !super::function_guard::is_functions_workspace(scope)
        && principal_keys_of(scope, old.0, old.1).is_empty()
        && principal_keys_of(scope, new.0, new.1).is_empty()
        && !function(old)
        && !function(new)
    {
        return false;
    }
    shortcut(auth, scope, path, Operation::Update) != Some(true)
}

/// Whether `nodes` (a subtree a copy would create) hold a principal node the
/// caller may not create as a copy: the path of the first one. A copy writes a
/// node's every key at once, so only the system and a system administrator
/// copy principals.
pub fn principal_copy_refused<'a>(
    auth: &AuthContext,
    scope: &PermissionScope,
    nodes: impl IntoIterator<Item = &'a Node>,
) -> Option<String> {
    first_principal(auth, scope, nodes, Operation::Create)
}

/// Whether `nodes` (a subtree a move or rename would re-path) hold a principal
/// node the caller may not move: the path of the first one. A principal's path
/// is part of who it is (a user's home is the root of every `auth.home`
/// condition), so only the system and a system administrator move one, also
/// when a grant lets the caller update it.
pub fn principal_move_refused<'a>(
    auth: &AuthContext,
    scope: &PermissionScope,
    nodes: impl IntoIterator<Item = &'a Node>,
) -> Option<String> {
    first_principal(auth, scope, nodes, Operation::Update)
}

fn first_principal<'a>(
    auth: &AuthContext,
    scope: &PermissionScope,
    nodes: impl IntoIterator<Item = &'a Node>,
    op: Operation,
) -> Option<String> {
    nodes
        .into_iter()
        .find(|n| {
            !node_principal_keys(scope, n).is_empty()
                && shortcut(auth, scope, &n.path, op) != Some(true)
        })
        .map(|n| n.path.clone())
}

/// The unrestricted verdict, or `None` when the grants must be read.
pub(super) fn shortcut(
    auth: &AuthContext,
    scope: &PermissionScope,
    path: &str,
    op: Operation,
) -> Option<bool> {
    if auth.is_system {
        return Some(true);
    }
    if let Some(allowed) = visitor_zone(auth, scope, path, op) {
        return Some(allowed);
    }
    match auth.permissions() {
        None => Some(false),
        Some(p) if p.is_system_admin => Some(true),
        Some(_) => None,
    }
}

/// The keys of `keys` that none of `grants` covers. A grant without a field
/// list covers all of them, except the `principal` keys: one of those is
/// covered only by a grant whose `fields` names it.
pub(super) fn uncovered(keys: &[String], grants: &[&Permission], principal: Guard) -> Vec<String> {
    keys.iter()
        .filter(|k| {
            if principal.covers(k) {
                !grants
                    .iter()
                    .any(|g| g.fields.as_ref().is_some_and(|f| f.iter().any(|f| f == *k)))
            } else {
                !grants
                    .iter()
                    .any(|g| !g.restricts_fields() || g.allows_field(k))
            }
        })
        .cloned()
        .collect()
}

/// Which of the changed `keys` the caller may NOT change on the stored node
/// `existing` (an update). Empty: the write may go ahead.
pub fn forbidden_update_fields(
    existing: &Node,
    keys: &[String],
    auth: &AuthContext,
    scope: &PermissionScope,
) -> Vec<String> {
    if keys.is_empty() {
        return Vec::new();
    }
    match shortcut(auth, scope, &existing.path, Operation::Update) {
        Some(true) => return Vec::new(),
        Some(false) => return keys.to_vec(),
        None => {}
    }
    let Some(perms) = auth.permissions() else {
        return keys.to_vec();
    };
    let grants: Vec<&Permission> =
        matching_permissions(existing, &perms.permissions, scope, Operation::Update)
            .into_iter()
            .filter(|p| match &p.condition {
                Some(c) => evaluate_rel_condition(c, existing, auth),
                None => true,
            })
            .collect();
    uncovered(
        keys,
        &grants,
        guarded_keys(
            scope,
            &existing.node_type,
            &existing.effective_supertypes(),
            Some(existing),
        ),
    )
}

/// Async counterpart to [`forbidden_update_fields`] (graph `RELATES`
/// conditions through `resolver`; without one they fail closed).
pub async fn forbidden_update_fields_async(
    existing: &Node,
    keys: &[String],
    auth: &AuthContext,
    scope: &PermissionScope,
    resolver: Option<&dyn RelationResolver>,
) -> Vec<String> {
    if keys.is_empty() {
        return Vec::new();
    }
    match shortcut(auth, scope, &existing.path, Operation::Update) {
        Some(true) => return Vec::new(),
        Some(false) => return keys.to_vec(),
        None => {}
    }
    let Some(perms) = auth.permissions() else {
        return keys.to_vec();
    };
    let mut grants: Vec<&Permission> = Vec::new();
    for p in matching_permissions(existing, &perms.permissions, scope, Operation::Update) {
        let ok = match &p.condition {
            Some(c) => evaluate_rel_condition_async(c, existing, auth, resolver).await,
            None => true,
        };
        if ok {
            grants.push(p);
        }
    }
    uncovered(
        keys,
        &grants,
        guarded_keys(
            scope,
            &existing.node_type,
            &existing.effective_supertypes(),
            Some(existing),
        ),
    )
}

/// The create grants that admit a node of `node_type` at `path`, conditions
/// evaluated on the candidate node (the rule of `can_create_at_path`).
fn create_grants<'a>(
    path: &str,
    node_type: &str,
    perms: &'a [Permission],
    scope: &PermissionScope,
) -> Vec<&'a Permission> {
    perms
        .iter()
        .filter(|p| {
            p.applies_to_scope(scope)
                && p.matches_path(path)
                && p.operations.contains(&Operation::Create)
                && p.node_types
                    .as_ref()
                    .is_none_or(|t| t.iter().any(|t| t == node_type))
        })
        .collect()
}

/// Which of `keys` a new node of `node_type` at `path` may NOT set (a create),
/// by the type name alone. Prefer [`forbidden_create_fields_for`] wherever the
/// type's membership set is known: a subtype of a principal type is one.
pub fn forbidden_create_fields(
    path: &str,
    node_type: &str,
    keys: &[String],
    auth: &AuthContext,
    scope: &PermissionScope,
) -> Vec<String> {
    forbidden_create_fields_for(path, node_type, &[], keys, auth, scope)
}

/// [`forbidden_create_fields`] for a type whose membership set (`extends`
/// ancestors and mixins) is `supertypes`.
pub fn forbidden_create_fields_for(
    path: &str,
    node_type: &str,
    supertypes: &[String],
    keys: &[String],
    auth: &AuthContext,
    scope: &PermissionScope,
) -> Vec<String> {
    if keys.is_empty() {
        return Vec::new();
    }
    match shortcut(auth, scope, path, Operation::Create) {
        Some(true) => return Vec::new(),
        Some(false) => return keys.to_vec(),
        None => {}
    }
    let Some(perms) = auth.permissions() else {
        return keys.to_vec();
    };
    let candidate = candidate_node(path, node_type);
    let grants: Vec<&Permission> = create_grants(path, node_type, &perms.permissions, scope)
        .into_iter()
        .filter(|p| match &p.condition {
            Some(c) => evaluate_rel_condition(c, &candidate, auth),
            None => true,
        })
        .collect();
    uncovered(
        keys,
        &grants,
        guarded_keys(scope, node_type, supertypes, None),
    )
}

/// Async counterpart to [`forbidden_create_fields`].
pub async fn forbidden_create_fields_async(
    path: &str,
    node_type: &str,
    keys: &[String],
    auth: &AuthContext,
    scope: &PermissionScope,
    resolver: Option<&dyn RelationResolver>,
) -> Vec<String> {
    forbidden_create_fields_for_async(path, node_type, &[], keys, auth, scope, resolver).await
}

/// Async counterpart to [`forbidden_create_fields_for`].
pub async fn forbidden_create_fields_for_async(
    path: &str,
    node_type: &str,
    supertypes: &[String],
    keys: &[String],
    auth: &AuthContext,
    scope: &PermissionScope,
    resolver: Option<&dyn RelationResolver>,
) -> Vec<String> {
    if keys.is_empty() {
        return Vec::new();
    }
    match shortcut(auth, scope, path, Operation::Create) {
        Some(true) => return Vec::new(),
        Some(false) => return keys.to_vec(),
        None => {}
    }
    let Some(perms) = auth.permissions() else {
        return keys.to_vec();
    };
    let candidate = candidate_node(path, node_type);
    let mut grants: Vec<&Permission> = Vec::new();
    for p in create_grants(path, node_type, &perms.permissions, scope) {
        let ok = match &p.condition {
            Some(c) => evaluate_rel_condition_async(c, &candidate, auth, resolver).await,
            None => true,
        };
        if ok {
            grants.push(p);
        }
    }
    uncovered(
        keys,
        &grants,
        guarded_keys(scope, node_type, supertypes, None),
    )
}

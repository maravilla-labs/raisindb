// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file at the root of this repository.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

//! Authentication context for request handling.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::permissions::ResolvedPermissions;

/// Authentication and authorization context for a request.
///
/// This struct carries identity and permission information through the system,
/// from HTTP handlers down to the storage layer.
///
/// # User Types
///
/// RaisinDB distinguishes between two types of users:
///
/// 1. **Admin Users** - Operators with backend authentication (JWT)
///    - Access admin console, CLI, API, pgwire
///    - Stored in `admin_user_store.rs`
///    - Can impersonate regular users for testing
///
/// 2. **Regular Users** - Application end-users (`raisin:User` nodes)
///    - Stored in `raisin:access_control` workspace
///    - Have roles, groups, permissions
///    - Identity provided by external auth or API caller
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthContext {
    /// The user ID - global identity_id from JWT sub claim
    /// Used for ownership checks like `created_by == $auth.user_id`
    pub user_id: Option<String>,

    /// The local raisin:User node ID (workspace-specific UUID)
    /// Available as `$auth.local_user_id` in permission conditions
    pub local_user_id: Option<String>,

    /// User's email (for condition variable resolution)
    pub email: Option<String>,

    /// Effective role IDs
    pub roles: Vec<String>,

    /// Group IDs the user belongs to
    pub groups: Vec<String>,

    /// Whether this is a system operation (bypasses RLS)
    /// Only used for migrations and bootstrap operations
    pub is_system: bool,

    /// Whether this is an anonymous (unauthenticated) request
    pub is_anonymous: bool,

    /// Resolved permissions (lazily loaded and cached)
    #[serde(skip)]
    pub resolved_permissions: Option<Arc<ResolvedPermissions>>,

    /// If this context is impersonated, the admin user ID who is impersonating
    pub impersonated_by: Option<String>,

    /// If acting as a steward, the ward's user ID
    pub acting_as_ward: Option<String>,

    /// Active stewardship source (relation type or override ID)
    pub active_stewardship_source: Option<String>,

    /// User's home path in the repository (the raisin:User node path)
    /// Available as `$auth.home` in REL permission conditions
    /// Used for path-based access control (e.g., `node.path.descendantOf($auth.home)`)
    pub home: Option<String>,

    /// The non-human principal that *initiated* this request, if any — e.g.
    /// `mcp:<server-slug>` for a call arriving over an MCP tool, or
    /// `agent:<agent-node-path>` for an AI-agent-driven write, optionally
    /// composed with its origin (`agent:/a@trigger:/t`). The full vocabulary
    /// lives in [`crate::auth::agent_identity`].
    ///
    /// Set independently of [`Self::user_id`]: an autonomous workflow or AI
    /// agent legitimately populates this while no human is involved at all.
    ///
    /// Purely provenance: it carries to the audit log (as `AuditLog::agent`) and
    /// grants nothing. It is deliberately NOT folded into [`Self::actor_id`] —
    /// the human stays the human, so `user_id` remains a queryable key — and it
    /// is deliberately NOT `is_system`, which means "bypass RLS".
    ///
    /// Optional + defaulted so contexts serialized before this field existed
    /// still deserialize.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,

    /// The visitor-session home an ANONYMOUS session is bound to, if any
    /// (`/visitors/<key>` in `raisin:access_control`).
    ///
    /// Set by the WebSocket transport once an anonymous session has proven its
    /// session secret. It lets that session, and only that session, read its
    /// own home (see [`crate::auth::visitor`]). It is deliberately NOT
    /// [`Self::home`]: role conditions such as `node.path.startsWith(auth.home)`
    /// were written for users and must never start matching for visitors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visitor_home: Option<String>,

    /// The path of the `raisin:User` node the permissions were resolved from
    /// in THIS request's repository (from [`ResolvedPermissions::home`]).
    /// Unlike [`Self::home`], which comes from the token, it is never taken
    /// from a claim; [`Self::user_key`] reads only this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_home: Option<String>,

    /// The ONE repository a scoped API key works in (its `scope.repo`), set by
    /// the scoped-key resolver; `None` for every other caller.
    ///
    /// A route that names its repository in the path is refused for any other
    /// one at the edge. A route that names it in the BODY (the upload routes)
    /// must compare against this before it resolves or checks anything: the
    /// key's roles are roles of this repository and mean nothing in another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoped_repo: Option<String>,

    /// The request carries the platform's superadmin bearer
    /// (`RAISIN_SUPERADMIN_TOKEN`). An admin login is NOT the operator: admin
    /// users belong to one tenant. It is a stronger claim than
    /// [`Self::is_system`], which engine internals and functions with
    /// `execution_context: system` also hold: the few settings that decide who
    /// can sign in (`trusted_token_issuers`) answer to the operator alone.
    ///
    /// Never serialized or deserialized, so no payload can set it; only
    /// [`Self::as_operator`] does, at the door.
    #[serde(skip)]
    pub operator: bool,
}

impl Default for AuthContext {
    fn default() -> Self {
        Self::anonymous()
    }
}

impl AuthContext {
    /// Create an anonymous (unauthenticated) context.
    ///
    /// Anonymous users have no identity and only get permissions
    /// from the `anonymous` role (if configured).
    pub fn anonymous() -> Self {
        AuthContext {
            user_id: None,
            local_user_id: None,
            email: None,
            roles: vec![],
            groups: vec![],
            is_system: false,
            is_anonymous: true,
            resolved_permissions: None,
            impersonated_by: None,
            acting_as_ward: None,
            active_stewardship_source: None,
            home: None,
            agent: None,
            visitor_home: None,
            resolved_home: None,
            scoped_repo: None,
            operator: false,
        }
    }

    /// Create a system context that bypasses all permission checks.
    ///
    /// Only use for:
    /// - Database migrations
    /// - Initial bootstrap operations
    /// - Internal system operations
    ///
    /// **WARNING**: This context has full access to everything.
    pub fn system() -> Self {
        AuthContext {
            user_id: Some("system".to_string()),
            local_user_id: None,
            email: None,
            roles: vec!["system_admin".to_string()],
            groups: vec![],
            is_system: true,
            is_anonymous: false,
            resolved_permissions: Some(Arc::new(ResolvedPermissions::system_admin())),
            impersonated_by: None,
            acting_as_ward: None,
            active_stewardship_source: None,
            home: None,
            agent: None,
            visitor_home: None,
            resolved_home: None,
            scoped_repo: None,
            operator: false,
        }
    }

    /// Mark a context as arriving through an operator door (see
    /// [`Self::operator`]). Only the HTTP edge calls this.
    pub fn as_operator(mut self) -> Self {
        self.operator = true;
        self
    }

    /// Create a system context that acts under a named non-human actor.
    ///
    /// Identical to [`Self::system`] — `is_system` bypasses RLS and the resolved
    /// permissions are `system_admin` — except that [`Self::actor_id`] returns
    /// `actor` instead of `"system"`.
    ///
    /// Every write path stamps `created_by` / `updated_by` from `actor_id()`,
    /// and the auth context wins over the transaction's raw actor there (see
    /// `transaction/context/nodes/create/core/put_node.rs`). So an engine that
    /// writes on its own behalf — the virtual-mount sync, for instance — can be
    /// honest about *who* wrote without giving up its privileges. Privilege
    /// decisions all key on `is_system`, never on the user id string.
    pub fn system_as(actor: impl Into<String>) -> Self {
        AuthContext {
            user_id: Some(actor.into()),
            ..Self::system()
        }
    }

    /// Create a context that denies all access.
    ///
    /// Use when:
    /// - Anonymous access is disabled and no auth token is provided
    /// - Default deny-by-default behavior is needed
    ///
    /// This context has no permissions and RLS filter will deny all operations.
    pub fn deny_all() -> Self {
        AuthContext {
            user_id: None,
            local_user_id: None,
            email: None,
            roles: vec![],
            groups: vec![],
            is_system: false,
            is_anonymous: false, // Not anonymous - explicitly denied
            resolved_permissions: Some(Arc::new(ResolvedPermissions::deny_all())),
            impersonated_by: None,
            acting_as_ward: None,
            active_stewardship_source: None,
            home: None,
            agent: None,
            visitor_home: None,
            resolved_home: None,
            scoped_repo: None,
            operator: false,
        }
    }

    /// Create a context for a regular user.
    ///
    /// The user's permissions should be resolved separately and attached
    /// using `with_permissions()`.
    pub fn for_user(user_id: impl Into<String>) -> Self {
        AuthContext {
            user_id: Some(user_id.into()),
            local_user_id: None,
            email: None,
            roles: vec![],
            groups: vec![],
            is_system: false,
            is_anonymous: false,
            resolved_permissions: None,
            impersonated_by: None,
            acting_as_ward: None,
            active_stewardship_source: None,
            home: None,
            agent: None,
            visitor_home: None,
            resolved_home: None,
            scoped_repo: None,
            operator: false,
        }
    }

    /// Create a context for the *physical* anonymous user.
    ///
    /// When anonymous access is enabled, unauthenticated callers run as the
    /// `raisin:User` node at `/users/system/anonymous`, which carries real
    /// resolved permissions (attach them with `with_permissions()`). Unlike
    /// [`Self::for_user`] this keeps `is_anonymous` set, so gates that refuse
    /// anonymous callers (lock and inventory operations, ACL DDL, secret
    /// management) still refuse them. [`Self::anonymous`] is the permission-less
    /// variant used when no such user exists.
    pub fn anonymous_user(user_id: impl Into<String>) -> Self {
        AuthContext {
            is_anonymous: true,
            ..Self::for_user(user_id)
        }
    }

    /// Create an impersonated context.
    ///
    /// Used when an admin user wants to test permissions as another user.
    pub fn impersonated(user_id: impl Into<String>, admin_user_id: impl Into<String>) -> Self {
        AuthContext {
            user_id: Some(user_id.into()),
            local_user_id: None,
            email: None,
            roles: vec![],
            groups: vec![],
            is_system: false,
            is_anonymous: false,
            resolved_permissions: None,
            impersonated_by: Some(admin_user_id.into()),
            acting_as_ward: None,
            active_stewardship_source: None,
            home: None,
            agent: None,
            visitor_home: None,
            resolved_home: None,
            scoped_repo: None,
            operator: false,
        }
    }

    /// Set the user's email
    pub fn with_email(mut self, email: impl Into<String>) -> Self {
        self.email = Some(email.into());
        self
    }

    /// Set the user's roles
    pub fn with_roles(mut self, roles: Vec<String>) -> Self {
        self.roles = roles;
        self
    }

    /// Set the user's groups
    pub fn with_groups(mut self, groups: Vec<String>) -> Self {
        self.groups = groups;
        self
    }

    /// Set the local user node ID (workspace-specific)
    pub fn with_local_user_id(mut self, local_user_id: impl Into<String>) -> Self {
        self.local_user_id = Some(local_user_id.into());
        self
    }

    /// Bind this (anonymous) context to a visitor-session home.
    pub fn with_visitor_home(mut self, home: impl Into<String>) -> Self {
        self.visitor_home = Some(home.into());
        self
    }

    /// Set the user's home path (the raisin:User node path)
    /// Used for path-based access control in REL conditions
    pub fn with_home(mut self, home: impl Into<String>) -> Self {
        self.home = Some(home.into());
        self
    }

    /// Attach resolved permissions
    ///
    /// This also captures the local raisin:User node ID from the resolved permissions.
    pub fn with_permissions(mut self, permissions: ResolvedPermissions) -> Self {
        // Also sync roles and groups from resolved permissions
        self.roles = permissions.effective_roles.clone();
        self.groups = permissions.groups.clone();
        self.email = permissions.email.clone();
        // Capture the local user node ID (workspace-specific)
        self.local_user_id = Some(permissions.user_id.clone());
        // The home resolved in this repository: the only source of user_key,
        // and it replaces whatever home a token claimed.
        self.resolved_home = permissions.home.clone();
        if let Some(home) = &permissions.home {
            self.home = Some(home.clone());
        }
        self.resolved_permissions = Some(Arc::new(permissions));
        self
    }

    /// The user's stable person key: the key of [`Self::resolved_home`] when
    /// it is exactly `/users/internal/<key>` (see [`crate::auth::user_key`]).
    ///
    /// Derived from the user node resolved for THIS request's repository, never
    /// from the token's `home` claim (a token for one repository used against
    /// another yields no key). `None` for anonymous and system contexts, for
    /// visitors, and for users whose home predates keyed homes. Exposed to
    /// permission conditions as `auth.user_key`.
    pub fn user_key(&self) -> Option<&str> {
        self.resolved_home
            .as_deref()
            .and_then(crate::auth::user_key::user_key_from_home)
    }

    /// Check if this context has been fully resolved (permissions loaded)
    pub fn is_resolved(&self) -> bool {
        self.is_system || self.resolved_permissions.is_some()
    }

    /// Check if this context bypasses permission checks
    pub fn bypasses_rls(&self) -> bool {
        self.is_system
    }

    /// Check if this context is impersonated
    pub fn is_impersonated(&self) -> bool {
        self.impersonated_by.is_some()
    }

    /// Get the resolved permissions (if available)
    pub fn permissions(&self) -> Option<&ResolvedPermissions> {
        self.resolved_permissions.as_deref()
    }

    /// Whether any resolved permission carries a graph-relationship
    /// (`RELATES … VIA`) condition.
    ///
    /// Used as a cheap hot-path guard: when this is false, row-level-security
    /// evaluation needs no graph resolver and can take the synchronous path,
    /// avoiding per-operation resolver construction. `RELATES` is the REL
    /// keyword for graph traversal, so its presence in a condition string is a
    /// conservative, allocation-free signal.
    pub fn uses_graph_rls(&self) -> bool {
        self.resolved_permissions.as_deref().is_some_and(|p| {
            p.permissions.iter().any(|perm| {
                perm.condition
                    .as_deref()
                    .is_some_and(|c| c.contains("RELATES"))
            })
        })
    }

    /// Check if the user has a specific role
    pub fn has_role(&self, role_id: &str) -> bool {
        if self.is_system {
            return true;
        }
        self.roles.iter().any(|r| r == role_id)
    }

    /// Check if the user is in a specific group
    pub fn in_group(&self, group_id: &str) -> bool {
        if self.is_system {
            return true;
        }
        self.groups.iter().any(|g| g == group_id)
    }

    /// Mark this context as acting through a non-human principal.
    ///
    /// `agent` is a namespaced provenance string (`mcp:<slug>`,
    /// `agent:<node-path>`, …). It rides to the audit log alongside — never
    /// instead of — the human actor, and confers no privilege.
    pub fn with_agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }

    /// The non-human principal this request is acting through, if any.
    pub fn agent_id(&self) -> Option<&str> {
        self.agent.as_deref()
    }

    /// WHO this context is, when it is anybody at all.
    ///
    /// A human first, then the non-human principal — an agent, a flow, a
    /// trigger, in the `auth::agent_identity` vocabulary. `None` when the
    /// context names neither, which is the only case a caller-supplied literal
    /// ("sql-update", "system") should still win.
    ///
    /// This exists because "who touched this node" had two different answers:
    /// the audit log and the replicated operation resolved the real principal,
    /// while the NODE recorded whatever literal the write path happened to pass
    /// — so an automation's work showed up as `system` on the one field every
    /// UI reads. Attribution that disagrees with itself is worse than none.
    pub fn principal_id(&self) -> Option<String> {
        if self.acting_as_ward.is_some() || self.impersonated_by.is_some() {
            return Some(self.actor_id());
        }
        // A REAL user outranks everything: a function called on behalf of a
        // person is that person's write.
        if let Some(user_id) = self.user_id.as_deref().filter(|id| *id != "system") {
            return Some(user_id.to_string());
        }
        // Otherwise the non-human principal, if this context names one. The
        // literal "system" user that `AuthContext::system()` carries is a
        // privilege level, not an identity — an agent, flow or trigger marker
        // says strictly more, and saying "system" instead is what made every
        // automation's work anonymous on the node it wrote.
        let agent = self
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|marker| !marker.is_empty())
            .map(str::to_string);
        agent.or_else(|| self.user_id.clone())
    }

    /// Whether this context represents an UNAUTHENTICATED caller.
    ///
    /// Prefer this over reading [`Self::is_anonymous`] directly when gating an
    /// operation on "a real principal did this". The flag alone is not enough:
    /// the HTTP and WebSocket middleware resolve an unauthenticated request
    /// onto the *physical* anonymous `raisin:User` node and build the context
    /// with [`Self::for_user`], which leaves `is_anonymous` FALSE and hands the
    /// context a real user id. A deny-all context is likewise not flagged. Both
    /// used to sail straight through `!ctx.is_anonymous` gates.
    ///
    /// A system context is never anonymous, whatever else it carries.
    pub fn is_anonymous_principal(&self) -> bool {
        if self.is_system {
            return false;
        }
        if self.is_anonymous {
            return true;
        }
        match self.user_id.as_deref() {
            // Deny-all, or a context whose principal was never resolved.
            None => true,
            Some("anonymous") | Some("$deny") => true,
            Some(_) => self
                .resolved_permissions
                .as_ref()
                .is_some_and(|p| p.is_anonymous_principal()),
        }
    }

    /// Get the user ID for audit logging
    pub fn actor_id(&self) -> String {
        if let Some(ward_id) = &self.acting_as_ward {
            format!(
                "{}:acting_as:{}",
                self.user_id.as_deref().unwrap_or("unknown"),
                ward_id
            )
        } else if let Some(impersonator) = &self.impersonated_by {
            format!(
                "{}:impersonating:{}",
                impersonator,
                self.user_id.as_deref().unwrap_or("unknown")
            )
        } else if let Some(user_id) = &self.user_id {
            user_id.clone()
        } else if let Some(agent) = self
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|marker| !marker.is_empty())
        {
            // No human, but a named non-human principal: an agent, a flow or a
            // trigger is a better answer than "unknown" for every reader.
            agent.to_string()
        } else if self.is_anonymous {
            "anonymous".to_string()
        } else {
            "unknown".to_string()
        }
    }

    /// Set the ward this user is acting on behalf of
    pub fn acting_as(
        mut self,
        ward_id: impl Into<String>,
        stewardship_source: impl Into<String>,
    ) -> Self {
        self.acting_as_ward = Some(ward_id.into());
        self.active_stewardship_source = Some(stewardship_source.into());
        self
    }

    /// Check if this context is acting as a steward for a ward
    pub fn is_acting_as_steward(&self) -> bool {
        self.acting_as_ward.is_some()
    }

    /// Get the ward ID if acting as steward
    pub fn ward_id(&self) -> Option<&str> {
        self.acting_as_ward.as_deref()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn anonymous_user_keeps_is_anonymous_with_permissions() {
        use super::*;
        let resolved = ResolvedPermissions::anonymous(vec![]);
        let ctx = AuthContext::anonymous_user("anon-node-id").with_permissions(resolved);
        assert!(
            ctx.is_anonymous,
            "physical anonymous user must stay anonymous"
        );
        assert!(!ctx.is_system);
        assert_eq!(ctx.user_id.as_deref(), Some("anon-node-id"));
        assert!(ctx.is_resolved());
        // for_user() is the authenticated variant and must be unchanged
        assert!(!AuthContext::for_user("u").is_anonymous);
    }

    use super::*;

    #[test]
    fn test_anonymous_context() {
        let ctx = AuthContext::anonymous();
        assert!(ctx.is_anonymous);
        assert!(!ctx.is_system);
        assert!(!ctx.bypasses_rls());
        assert_eq!(ctx.actor_id(), "anonymous");
    }

    #[test]
    fn test_system_context() {
        let ctx = AuthContext::system();
        assert!(ctx.is_system);
        assert!(ctx.bypasses_rls());
        assert!(ctx.has_role("anything"));
        assert!(ctx.in_group("anything"));
    }

    #[test]
    fn test_system_as_keeps_privileges_but_renames_the_actor() {
        let ctx = AuthContext::system_as("virtual-mount-sync");
        assert_eq!(ctx.actor_id(), "virtual-mount-sync");
        assert!(ctx.is_system);
        assert!(ctx.bypasses_rls());
        assert!(ctx.is_resolved());
        assert!(ctx.has_role("anything"));
        assert!(ctx.in_group("anything"));
        assert!(!ctx.is_anonymous);
    }

    #[test]
    fn test_user_context() {
        let ctx = AuthContext::for_user("user123")
            .with_email("user@example.com")
            .with_roles(vec!["editor".to_string()])
            .with_groups(vec!["team-a".to_string()]);

        assert!(!ctx.is_anonymous);
        assert!(!ctx.is_system);
        assert!(ctx.has_role("editor"));
        assert!(!ctx.has_role("admin"));
        assert!(ctx.in_group("team-a"));
        assert_eq!(ctx.actor_id(), "user123");
    }

    #[test]
    fn user_key_comes_only_from_the_home_resolved_for_this_repository() {
        use crate::permissions::ResolvedPermissions;
        let key = "u_0123456789abcdefABCDEF";
        let resolved = |home: &str| {
            let mut p = ResolvedPermissions::empty("node-1");
            p.home = Some(home.to_string());
            AuthContext::for_user("u1").with_permissions(p)
        };
        assert_eq!(
            resolved(&format!("/users/internal/{key}")).user_key(),
            Some(key)
        );

        // The token's home claim alone (e.g. a token for repo A used against
        // repo B, where no user node was resolved) yields no key.
        let claim_only = AuthContext::for_user("u1").with_home(format!("/users/internal/{key}"));
        assert_eq!(claim_only.user_key(), None);

        // The resolved home replaces a claimed one.
        let mut p = ResolvedPermissions::empty("node-1");
        p.home = Some(format!("/users/internal/{key}"));
        let ctx = AuthContext::for_user("u1")
            .with_home("/users/internal/someone-else")
            .with_permissions(p);
        assert_eq!(
            ctx.home.as_deref(),
            Some(format!("/users/internal/{key}").as_str())
        );

        // Only the exact keyed shape.
        for home in [
            format!("/users/internal/x/{key}"),
            format!("/users/{key}"),
            format!("/people/internal/{key}"),
            "/users/internal/alice-at-x-com".to_string(),
        ] {
            assert_eq!(resolved(&home).user_key(), None, "{home}");
        }
        assert_eq!(AuthContext::system().user_key(), None);
        let visitor = AuthContext::anonymous().with_visitor_home(format!("/visitors/{key}"));
        assert_eq!(visitor.user_key(), None);
    }

    #[test]
    fn test_impersonated_context() {
        let ctx = AuthContext::impersonated("target_user", "admin_user");

        assert!(ctx.is_impersonated());
        assert_eq!(ctx.actor_id(), "admin_user:impersonating:target_user");
    }

    /// The regression: an unauthenticated HTTP or WebSocket request is resolved
    /// onto the physical anonymous `raisin:User` node and its context is built
    /// with `for_user`, so `is_anonymous` is FALSE. Every gate written as
    /// `!ctx.is_anonymous` therefore let anonymous callers through — which is
    /// how anonymous callers were taking locks.
    #[test]
    fn the_resolved_anonymous_user_is_still_an_anonymous_principal() {
        use crate::permissions::ResolvedPermissions;

        let mut resolved = ResolvedPermissions::empty("anon-node-id");
        resolved.direct_roles = vec!["anonymous".to_string()];
        resolved.effective_roles = vec!["anonymous".to_string()];

        let ctx = AuthContext::for_user("anon-node-id").with_permissions(resolved);

        assert!(!ctx.is_anonymous, "this is the flag that misled every gate");
        assert!(
            ctx.is_anonymous_principal(),
            "the resolved anonymous user must still read as anonymous"
        );
    }

    #[test]
    fn deny_all_is_an_anonymous_principal() {
        let ctx = AuthContext::deny_all();
        assert!(!ctx.is_anonymous);
        assert!(ctx.is_anonymous_principal());
    }

    #[test]
    fn a_real_user_and_the_system_are_not_anonymous_principals() {
        use crate::permissions::ResolvedPermissions;

        let mut resolved = ResolvedPermissions::empty("user-1");
        resolved.direct_roles = vec!["editor".to_string()];
        resolved.effective_roles = vec!["editor".to_string()];

        assert!(!AuthContext::for_user("user-1")
            .with_permissions(resolved)
            .is_anonymous_principal());
        assert!(!AuthContext::for_user("user-1").is_anonymous_principal());
        assert!(!AuthContext::system().is_anonymous_principal());
    }

    #[test]
    fn the_bare_anonymous_context_is_an_anonymous_principal() {
        assert!(AuthContext::anonymous().is_anonymous_principal());
    }
}

// SPDX-License-Identifier: BSL-1.1
//! The actor a write commit is recorded under.
//!
//! Commands that commit (`commit`, `save`, `create`, `delete`, and the
//! transaction mode of `rename` / `move` / `copy` / `copy_tree` / `reorder`)
//! take an `actor` from the request body. That name is attribution AND a
//! capability: the engine-owned property shield lets the sync and extraction
//! actors write keys nobody else may (`is_engine_write_actor`). So a caller
//! is recorded as who it is. Only the system, the operator and a system
//! administrator may name another actor (imports, tooling that commits on
//! someone's behalf); anyone else naming an actor other than their own is
//! refused. Without an auth context the request's actor is kept: such a
//! transaction has no auth context either and every write in it is refused.

use axum::http::StatusCode;
use raisin_models::auth::AuthContext;

use crate::error::ApiError;

fn may_name_actor(auth: &AuthContext) -> bool {
    auth.is_system || auth.operator || auth.permissions().is_some_and(|p| p.is_system_admin)
}

/// The actor for a commit by `auth` that asked to be recorded as `requested`.
pub(crate) fn commit_actor(
    auth: Option<&AuthContext>,
    requested: Option<&str>,
) -> Result<String, ApiError> {
    let requested = requested.map(str::trim).filter(|a| !a.is_empty());
    let Some(auth) = auth else {
        return Ok(requested.unwrap_or("system").to_string());
    };
    let own = auth.actor_id();
    match requested {
        Some(a) if a != own && !may_name_actor(auth) => Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "ACTOR_MISMATCH",
            format!("a commit is recorded under its caller ('{own}'), not '{a}'"),
        )),
        Some(a) => Ok(a.to_string()),
        None => Ok(own),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use raisin_models::permissions::ResolvedPermissions;

    fn user(admin: bool) -> AuthContext {
        AuthContext::for_user("alice").with_permissions(ResolvedPermissions {
            user_id: "alice-node".into(),
            email: None,
            direct_roles: vec![],
            group_roles: vec![],
            effective_roles: vec![],
            groups: vec![],
            permissions: vec![],
            is_system_admin: admin,
            home: None,
            resolved_at: None,
        })
    }

    #[test]
    fn a_user_is_recorded_as_themselves() {
        let u = user(false);
        assert_eq!(commit_actor(Some(&u), None).unwrap(), "alice");
        assert_eq!(commit_actor(Some(&u), Some("alice")).unwrap(), "alice");
        assert_eq!(commit_actor(Some(&u), Some(" ")).unwrap(), "alice");
    }

    #[test]
    fn a_user_cannot_claim_another_actor() {
        let u = user(false);
        for other in ["bob", "system", raisin_models::nodes::SYNC_ACTOR] {
            let err = commit_actor(Some(&u), Some(other)).unwrap_err();
            assert_eq!(err.into_inner().status, StatusCode::FORBIDDEN, "{other}");
        }
    }

    #[test]
    fn system_operator_and_admin_name_the_actor() {
        assert_eq!(
            commit_actor(Some(&AuthContext::system()), Some("importer")).unwrap(),
            "importer"
        );
        assert_eq!(
            commit_actor(Some(&user(true)), Some("admin")).unwrap(),
            "admin"
        );
    }
}

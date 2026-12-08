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

/// The commit metadata of a schema write (node types, archetypes, element
/// types) by `auth`: the actor as [`commit_actor`] decides it, and the
/// `is_system` mark (which hides a commit as the engine's own) only for a
/// caller who may name the actor. Without a payload the commit is the
/// caller's; without an auth context it is the system's, as before.
pub(crate) fn schema_commit(
    auth: Option<&AuthContext>,
    payload: Option<(String, Option<String>, Option<bool>)>,
    fallback: String,
) -> Result<raisin_storage::CommitMetadata, ApiError> {
    let privileged = auth.is_none_or(may_name_actor);
    Ok(match payload {
        Some((message, actor, is_system)) => raisin_storage::CommitMetadata {
            message,
            actor: commit_actor(auth, actor.as_deref())?,
            is_system: privileged && is_system.unwrap_or(false),
        },
        None => raisin_storage::CommitMetadata {
            message: fallback,
            actor: commit_actor(auth, None)?,
            is_system: privileged,
        },
    })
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

    #[test]
    fn a_schema_commit_is_the_caller_s() {
        let u = user(false);
        let c = schema_commit(Some(&u), Some(("m".into(), None, Some(true))), "f".into()).unwrap();
        assert_eq!(c.actor, "alice");
        assert!(
            !c.is_system,
            "only a privileged caller marks a commit as the system's"
        );
        assert!(schema_commit(
            Some(&u),
            Some(("m".into(), Some("system".into()), None)),
            "f".into()
        )
        .is_err());
        let c = schema_commit(Some(&u), None, "f".into()).unwrap();
        assert_eq!((c.actor.as_str(), c.is_system), ("alice", false));
        let c = schema_commit(
            Some(&AuthContext::system()),
            Some(("m".into(), Some("pkg".into()), Some(true))),
            "f".into(),
        )
        .unwrap();
        assert_eq!((c.actor.as_str(), c.is_system), ("pkg", true));
    }
}

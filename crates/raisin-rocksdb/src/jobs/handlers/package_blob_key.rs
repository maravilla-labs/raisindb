//! The package archive a package job may read.

use raisin_error::{Error, Result};
use raisin_storage::jobs::JobContext;

/// The `resource_key` of a package process or install job, if the job's
/// tenant may read it.
///
/// The key comes from the package node's resource, which is node content, so
/// it can name any blob, including another tenant's. A key outside the job's
/// tenant is refused (and logged by [`raisin_core::readable_blob_key`]) before
/// anything is read.
pub(crate) fn package_resource_key(context: &JobContext, reader: &str) -> Result<String> {
    let key = context
        .metadata
        .get("resource_key")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::Validation("Missing resource_key in job context".to_string()))?;
    if !raisin_core::readable_blob_key(&context.tenant_id, key, reader) {
        return Err(Error::Validation(
            "The package archive is not stored for this tenant".to_string(),
        ));
    }
    Ok(key.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn context(key: Option<&str>) -> JobContext {
        let mut metadata = HashMap::new();
        if let Some(key) = key {
            metadata.insert("resource_key".to_string(), serde_json::json!(key));
        }
        JobContext {
            tenant_id: "acme".into(),
            repo_id: "site".into(),
            branch: "main".into(),
            workspace_id: "packages".into(),
            revision: raisin_hlc::HLC::now(),
            metadata,
        }
    }

    #[test]
    fn the_tenants_own_archive_is_read() {
        for reader in ["package_install", "package_process"] {
            assert_eq!(
                package_resource_key(&context(Some("acme/2026/01/02/p.rap")), reader).unwrap(),
                "acme/2026/01/02/p.rap"
            );
            // Archives stored without a tenant prefix (package installs).
            assert_eq!(
                package_resource_key(&context(Some("2026/01/02/p.rap")), reader).unwrap(),
                "2026/01/02/p.rap"
            );
        }
    }

    #[test]
    fn another_tenants_archive_is_refused() {
        for reader in ["package_install", "package_process"] {
            for foreign in [
                "other/2026/01/02/p.rap",
                "acme-x/2026/01/02/p.rap",
                "../x",
                "k",
            ] {
                assert!(
                    package_resource_key(&context(Some(foreign)), reader).is_err(),
                    "{reader} read {foreign}"
                );
            }
            assert!(package_resource_key(&context(None), reader).is_err());
        }
    }
}

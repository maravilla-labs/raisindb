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

//! Function code loading from storage and binary storage.
//!
//! This module handles loading function definitions and their code from
//! the storage system and binary storage.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use raisin_binary::BinaryStorage;
use raisin_error::Result;
use raisin_models::nodes::properties::PropertyValue;
use raisin_models::nodes::Node;
use raisin_storage::{ListOptions, NodeRepository, Storage, StorageScope};

use crate::types::{
    language_for_file_name, EmailPolicy, FunctionCode, FunctionLanguage, FunctionMetadata,
    IdentityPolicy, NetworkPolicy, ResourceLimits, SecretPolicy,
};

/// `entry_file` resolution lives in [`super::entry_file`] — ONE implementation,
/// re-exported here because this module is where every caller already looks.
pub use super::entry_file::{default_handler_name, resolve_entry_file};

/// Load a function node from the functions workspace by exact path.
pub async fn load_function_node<S>(
    storage: &S,
    tenant_id: &str,
    repo_id: &str,
    branch: &str,
    functions_workspace: &str,
    function_path: &str,
) -> Result<Node>
where
    S: Storage,
{
    storage
        .nodes()
        .get_by_path(
            StorageScope::new(tenant_id, repo_id, branch, functions_workspace),
            function_path,
            None,
        )
        .await?
        .ok_or_else(|| {
            raisin_error::Error::NotFound(format!("Function not found: {}", function_path))
        })
        .and_then(|node| {
            // Only a function runs as one: another node at the path (an asset,
            // a folder) carries no privileges an editor could not write.
            if raisin_core::services::rls_filter::is_function_type(
                &node.node_type,
                &node.effective_supertypes(),
            ) {
                Ok(node)
            } else {
                Err(raisin_error::Error::PermissionDenied(format!(
                    "'{}' is a {} node, not a function",
                    function_path, node.node_type
                )))
            }
        })
}

/// Find a function node by name or path.
///
/// Tries direct `get_by_path` first (fast, O(1) lookup), then falls back to
/// `list_by_type("raisin:Function")` + filter by name/path (slower, scans all functions).
pub async fn find_function<S>(
    storage: &S,
    tenant_id: &str,
    repo_id: &str,
    branch: &str,
    functions_workspace: &str,
    name_or_path: &str,
) -> Result<Node>
where
    S: Storage,
{
    let scope = StorageScope::new(tenant_id, repo_id, branch, functions_workspace);

    // Fast path: try direct lookup by path
    if name_or_path.starts_with('/') {
        if let Some(node) = storage
            .nodes()
            .get_by_path(scope, name_or_path, None)
            .await?
        {
            if node.node_type == "raisin:Function" {
                return Ok(node);
            }
        }
    }

    // Slow path: list all functions and filter
    let nodes = storage
        .nodes()
        .list_by_type(scope, "raisin:Function", Default::default())
        .await?;

    nodes
        .into_iter()
        .find(|n| {
            n.path == name_or_path
                || n.name == name_or_path
                || n.properties
                    .get("name")
                    .and_then(|v| match v {
                        PropertyValue::String(s) => Some(s.as_str()),
                        _ => None,
                    })
                    .map(|p| p == name_or_path)
                    .unwrap_or(false)
        })
        .ok_or_else(|| {
            raisin_error::Error::NotFound(format!("Function '{}' not found", name_or_path))
        })
}

/// Load function code and metadata from a function node.
///
/// This function:
/// 1. Extracts the entry_file property from the function node
/// 2. Resolves the asset path relative to the function path
/// 3. Loads the asset node containing the code
/// 4. Extracts the code from inline property or binary storage
/// 5. Returns the code and function metadata
///
/// A `wasm` function yields [`FunctionCode::Bytes`] — its entry file is a
/// compiled component, not source — and is size-capped here so a runaway
/// artifact is refused before it reaches a compiler. Every other language
/// yields [`FunctionCode::Text`].
#[allow(clippy::too_many_arguments)]
pub async fn load_function_code<S, B>(
    storage: &S,
    binary_storage: &B,
    tenant_id: &str,
    repo_id: &str,
    branch: &str,
    functions_workspace: &str,
    func_node: &Node,
    function_path: &str,
) -> Result<(FunctionCode, FunctionMetadata)>
where
    S: Storage,
    B: BinaryStorage,
{
    // Extract function properties
    let name = extract_name(func_node)?;
    let language = extract_language(func_node)?;
    let entry_file = extract_entry_file(func_node)?;
    let network_policy = extract_network_policy(func_node);
    let secret_policy = extract_secret_policy(func_node);
    let email_policy = extract_email_policy(func_node);
    let identity_policy = extract_identity_policy(func_node);
    let resource_limits = extract_resource_limits(func_node);

    // Resolve entry file path. Refuses a path that would climb out of the
    // functions workspace; a parent-relative one (`../shared/main.wasm`) is
    // deliberately allowed, so several Function nodes can share one artifact.
    let (asset_path, handler_name) = resolve_entry_file(function_path, &entry_file, language)?;

    // Load asset node
    let asset_node = storage
        .nodes()
        .get_by_path(
            StorageScope::new(tenant_id, repo_id, branch, functions_workspace),
            &asset_path,
            None,
        )
        .await?
        .ok_or_else(|| {
            raisin_error::Error::NotFound(format!("Entry file not found: {}", asset_path))
        })?;

    // Load code from asset. Bytes for wasm, text for everything else — the
    // UTF-8 decode that used to be unconditional is what made a `.wasm` entry
    // file fail with "Code is not valid UTF-8".
    let code = if language == FunctionLanguage::Wasm {
        let bytes = extract_code_bytes_from_asset(&asset_node, tenant_id, binary_storage).await?;
        // The cap is the CONFIGURED one (`[functions.wasm] max_artifact_bytes`),
        // read through the single accessor every acceptance point uses. Comparing
        // against the compiled-in default here instead is how an operator who
        // raised the limit would find loads still refused at 32 MiB.
        let max = crate::runtime::max_wasm_artifact_bytes();
        if bytes.len() > max {
            return Err(raisin_error::Error::Validation(format!(
                "wasm artifact {} is {} bytes, over the {} byte limit",
                asset_path,
                bytes.len(),
                max
            )));
        }
        FunctionCode::Bytes(bytes)
    } else {
        FunctionCode::Text(extract_code_from_asset(&asset_node, tenant_id, binary_storage).await?)
    };

    // Build metadata with network_policy and resource_limits from function node
    let mut metadata = FunctionMetadata::new(name, language).with_entry_file(handler_name);
    metadata.network_policy = network_policy;
    metadata.secret_policy = secret_policy;
    metadata.email_policy = email_policy;
    metadata.identity_policy = identity_policy;
    metadata.resource_limits = resource_limits;
    metadata.execution_context = extract_execution_context(func_node);
    metadata.isolated = extract_isolated(func_node);

    Ok((code, metadata))
}

/// Extract function name from node properties.
pub fn extract_name(node: &Node) -> Result<String> {
    node.properties
        .get("name")
        .and_then(|v| match v {
            PropertyValue::String(s) => Some(s.clone()),
            _ => None,
        })
        .or_else(|| Some(node.name.clone()))
        .ok_or_else(|| {
            raisin_error::Error::Validation("Function node missing 'name' property".to_string())
        })
}

/// Extract function language from node properties.
///
/// Delegates to [`FunctionLanguage`]'s `FromStr` rather than matching here.
/// The hand-rolled match this replaces accepted only `javascript`/`js`/
/// `starlark`/`python` and rejected `sql` — a language every OTHER reader of
/// this property (`parse_language` in the HTTP helpers, the WS handlers, the
/// backup callbacks) accepts. Two spellings of the same question is the
/// mirrored-path bug class; there is now one table, in `FromStr`.
pub fn extract_language(node: &Node) -> Result<FunctionLanguage> {
    let lang_str = node
        .properties
        .get("language")
        .and_then(|v| match v {
            PropertyValue::String(s) => Some(s.as_str()),
            _ => None,
        })
        .unwrap_or("JavaScript");

    lang_str.parse().map_err(|_| {
        raisin_error::Error::Validation(format!("Unsupported function language: {}", lang_str))
    })
}

/// Extract entry_file from node properties.
pub fn extract_entry_file(node: &Node) -> Result<String> {
    node.properties
        .get("entry_file")
        .and_then(|v| match v {
            PropertyValue::String(s) => Some(s.clone()),
            _ => None,
        })
        .ok_or_else(|| {
            raisin_error::Error::Validation(
                "Function node missing 'entry_file' property".to_string(),
            )
        })
}

/// Extract network_policy from node properties.
///
/// Returns the function's network policy settings including http_enabled and allowed_urls.
/// If not specified, returns default (restrictive) policy.
pub fn extract_network_policy(node: &Node) -> NetworkPolicy {
    node.properties
        .get("network_policy")
        .and_then(|v| serde_json::to_value(v).ok())
        .and_then(|v| serde_json::from_value::<NetworkPolicy>(v).ok())
        .unwrap_or_default()
}

/// Extract secret_policy from node properties.
///
/// Returns the function's `raisin.secrets.*` policy. An absent or malformed
/// block yields the DEFAULT, which denies everything — a function that never
/// declared `secret_policy` must not be able to read a single secret. See
/// [`SecretPolicy`] for why that default is load-bearing rather than merely
/// tidy.
///
/// # A malformed block is loud
///
/// Denying is the right *behaviour* for a block that will not parse, but it is
/// a terrible *diagnostic*: the resulting denial says "this function has no
/// secret_policy" to an author who is looking straight at the block they wrote.
/// `SecretPolicy` is `deny_unknown_fields`, so a misspelled key (`allow:`
/// instead of `allowed_names:`) fails to parse rather than being dropped, and
/// this warns with the serde error naming the offending key. The safe default
/// still applies — the log is what makes it debuggable.
pub fn extract_secret_policy(node: &Node) -> SecretPolicy {
    let Some(raw) = node.properties.get("secret_policy") else {
        return SecretPolicy::default();
    };
    match serde_json::to_value(raw) {
        Ok(v) => SecretPolicy::parse_or_deny(v, &node.path),
        Err(e) => {
            tracing::warn!(
                function_path = %node.path,
                error = %e,
                "secret_policy could not be read from the node and was ignored; \
                 this function has NO secret access."
            );
            SecretPolicy::default()
        }
    }
}

/// Extract email_policy from node properties.
///
/// Returns the function's `raisin.email.*` policy. An absent or malformed block
/// yields the DEFAULT, which denies everything — a function that never declared
/// `email_policy` must not be able to send a single message under the tenant's
/// verified sending domain. See [`EmailPolicy`] for why that default is
/// load-bearing.
///
/// Malformed is loud for the same reason it is in [`extract_secret_policy`]:
/// denying is the right behaviour but a terrible diagnostic, so the serde error
/// (which names the offending key, `EmailPolicy` being `deny_unknown_fields`)
/// is warned rather than swallowed.
pub fn extract_email_policy(node: &Node) -> EmailPolicy {
    let Some(raw) = node.properties.get("email_policy") else {
        return EmailPolicy::default();
    };
    match serde_json::to_value(raw) {
        Ok(v) => EmailPolicy::parse_or_deny(v, &node.path),
        Err(e) => {
            tracing::warn!(
                function_path = %node.path,
                error = %e,
                "email_policy could not be read from the node and was ignored; \
                 this function CANNOT send email."
            );
            EmailPolicy::default()
        }
    }
}

/// Extract identity_policy from node properties.
///
/// Returns the function's `raisin.identities.*` policy. An absent or malformed
/// block yields the DEFAULT, which denies everything — a function that never
/// declared `identity_policy` must not be able to rename or re-password a
/// single account. Malformed is loud for the same reason it is in
/// [`extract_secret_policy`].
pub fn extract_identity_policy(node: &Node) -> IdentityPolicy {
    let Some(raw) = node.properties.get("identity_policy") else {
        return IdentityPolicy::default();
    };
    match serde_json::to_value(raw) {
        Ok(v) => IdentityPolicy::parse_or_deny(v, &node.path),
        Err(e) => {
            tracing::warn!(
                function_path = %node.path,
                error = %e,
                "identity_policy could not be read from the node and was ignored; \
                 this function has NO identity access."
            );
            IdentityPolicy::default()
        }
    }
}

/// Whether a function node is marked `execution: isolated`.
pub fn extract_isolated(node: &Node) -> bool {
    matches!(
        node.properties.get("execution"),
        Some(PropertyValue::String(v)) if v == "isolated"
    )
}

/// Extract execution_context from node properties.
///
/// Defaults to `User` (the least-privileged variant) on an absent or
/// unrecognised value — see [`FunctionExecutionContext::from_str`]'s doc for
/// why this must never silently fall back to `System`.
pub fn extract_execution_context(node: &Node) -> crate::types::FunctionExecutionContext {
    use std::str::FromStr;

    let Some(PropertyValue::String(raw)) = node.properties.get("execution_context") else {
        return crate::types::FunctionExecutionContext::default();
    };

    crate::types::FunctionExecutionContext::from_str(raw).unwrap_or_else(|_| {
        tracing::warn!(
            function_path = %node.path,
            value = %raw,
            "execution_context could not be parsed and was ignored; \
             this function runs as the invoking caller (User), not System."
        );
        crate::types::FunctionExecutionContext::default()
    })
}

/// Extract resource_limits from node properties.
///
/// Returns the function's resource limits including timeout_ms, max_memory_bytes, etc.
/// If not specified, returns default limits.
pub fn extract_resource_limits(node: &Node) -> ResourceLimits {
    node.properties
        .get("resource_limits")
        .and_then(|v| serde_json::to_value(v).ok())
        .and_then(|v| serde_json::from_value::<ResourceLimits>(v).ok())
        .unwrap_or_default()
}

/// Extract an asset node's raw payload.
///
/// Tries the inline `code` property first (its UTF-8 encoding), then the `file`
/// Resource's blob in binary storage. THE one place that answers "where do an
/// asset's bytes live"; [`extract_code_from_asset`] is a UTF-8 decode over it,
/// and a wasm artifact takes the bytes as they are.
pub async fn extract_code_bytes_from_asset<B>(
    node: &Node,
    tenant_id: &str,
    binary_storage: &B,
) -> Result<Arc<[u8]>>
where
    B: BinaryStorage,
{
    // Try inline code property first
    if let Some(PropertyValue::String(code)) = node.properties.get("code") {
        return Ok(Arc::from(code.as_bytes()));
    }

    // Try binary storage via "file" resource property
    if let Some(PropertyValue::Resource(res)) = node.properties.get("file") {
        if let Some(meta) = &res.metadata {
            if let Some(PropertyValue::String(storage_key)) = meta.get("storage_key") {
                // The key is node content and could name another tenant's
                // blob, which would then run (or be imported) as this
                // tenant's code. Refused and logged, never read.
                if !raisin_core::readable_blob_key(tenant_id, storage_key, "function_code") {
                    return Err(raisin_error::Error::Validation(format!(
                        "Asset node '{}' names code stored outside this tenant",
                        node.path
                    )));
                }
                let bytes = binary_storage.get(storage_key).await.map_err(|e| {
                    raisin_error::Error::storage(format!(
                        "Failed to load code from binary storage (key={}): {}",
                        storage_key, e
                    ))
                })?;

                return Ok(Arc::from(bytes.as_ref()));
            }
        }
    }

    Err(raisin_error::Error::Validation(
        "Asset node has neither 'code' property nor 'file' resource with storage_key".to_string(),
    ))
}

/// Extract code from an asset node as UTF-8 text.
///
/// Tries inline "code" property first, then falls back to binary storage.
pub async fn extract_code_from_asset<B>(
    node: &Node,
    tenant_id: &str,
    binary_storage: &B,
) -> Result<String>
where
    B: BinaryStorage,
{
    let bytes = extract_code_bytes_from_asset(node, tenant_id, binary_storage).await?;
    String::from_utf8(bytes.to_vec())
        .map_err(|e| raisin_error::Error::Validation(format!("Code is not valid UTF-8: {}", e)))
}

/// Load sibling files for module resolution.
///
/// Lists children of the function node directory and loads code-like sibling files
/// other than the entry file. Used by:
/// - QuickJS ES modules (`.js`, `.mjs`)
/// - Starlark load() (`.py`, `.star`, `.bzl`)
///
/// Returns a map of relative filename to source code.
#[allow(clippy::too_many_arguments)]
pub async fn load_sibling_files<S, B>(
    storage: &S,
    binary_storage: &B,
    tenant_id: &str,
    repo_id: &str,
    branch: &str,
    functions_workspace: &str,
    function_path: &str,
    entry_file_name: &str,
) -> Result<HashMap<String, String>>
where
    S: Storage,
    B: BinaryStorage,
{
    let path_prefix = if function_path.ends_with('/') {
        function_path.to_string()
    } else {
        format!("{}/", function_path)
    };

    let descendants = storage
        .nodes()
        .scan_by_path_prefix(
            StorageScope::new(tenant_id, repo_id, branch, functions_workspace),
            &path_prefix,
            ListOptions::default(),
        )
        .await?;

    let mut files = HashMap::new();

    for child in &descendants {
        let relative_path = child
            .path
            .strip_prefix(&path_prefix)
            .unwrap_or(child.name.as_str())
            .to_string();

        let name = relative_path.as_str();

        // Skip the entry file itself
        if name == entry_file_name {
            continue;
        }

        // Only load known module-capable code files. The extension table is
        // `language_for_file_name`'s, not a fourth copy of it: a binary
        // artifact (`.wasm`) and a SQL file are not importable modules, and
        // reading a `.wasm` sibling as text would fail the UTF-8 decode on
        // every invocation.
        if !matches!(
            language_for_file_name(name),
            Some(FunctionLanguage::JavaScript) | Some(FunctionLanguage::Starlark)
        ) {
            continue;
        }

        // Load the code from the child asset node
        match extract_code_from_asset(child, tenant_id, binary_storage).await {
            Ok(code) => {
                files.insert(relative_path, code);
            }
            Err(e) => {
                tracing::warn!(
                    file = %name,
                    error = %e,
                    "Failed to load sibling file, skipping"
                );
            }
        }
    }

    Ok(files)
}

/// Extract unique directory names referenced via `../` relative imports in JS code.
///
/// Scans import statements for patterns like `from '../dir-name/...'` and returns
/// the first path component after `../` (the directory name).
///
/// **`export … from` counts.** A re-export is an import — it makes the module
/// a dependency exactly as `import` does — and missing it produced a failure
/// with no obvious cause: a shared library that re-exported one helper from a
/// sibling library (`export { refPathOf } from '../refs/ref-shared/refs.js'`)
/// resolved fine when a FUNCTION imported that path directly, and died with
/// `Error resolving module '../refs/ref-shared/refs.js' from
/// 'studio-mcp-shared/refs.js'` when the same line sat one level in. The
/// resolver and the key format already agreed; only discovery did not.
fn collect_external_import_dirs(code: &str) -> Vec<String> {
    collect_external_import_dirs_from(code, &[SELF_DIR])
}

/// The importing module's own directory, for code that sits in the FUNCTION's
/// directory (the entry and its siblings). A `../x/…` from there names the
/// sibling directory `x`, exactly as before.
const SELF_DIR: &str = "\u{0}self";

/// The sibling directory a `../` specifier lands in, resolved against the
/// IMPORTING module's own directory (`base`, as path segments below the
/// function's parent) — the same normalization the module resolver applies to
/// the key. `None` when it does not land in a sibling directory.
///
/// Multi-level specifiers are why this resolves rather than slicing: a shared
/// library at `library/update-node/index.js` importing
/// `'../../verify-automation/index.js'` means the sibling `verify-automation`,
/// and the resolver already keys it `verify-automation/index.js`. Taking "the
/// first segment after `../`" read `..` as the directory name, scanned a path
/// nothing matches, and every function that loaded that library failed with
/// "Error resolving module" before its own code ran (measured 2026-09-23: a
/// Builder-made automation's apply step, via patch-node → update-node).
fn resolve_sibling_dir(base: &[&str], spec: &str) -> Option<String> {
    if !spec.starts_with("../") {
        return None;
    }
    let mut stack: Vec<&str> = base.to_vec();
    for seg in spec.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            s => stack.push(s),
        }
    }
    // A directory AND a file beneath it; a path back into the function's own
    // directory is a sibling FILE, which the sibling loader already serves.
    if stack.len() < 2 || stack[0] == SELF_DIR {
        return None;
    }
    Some(stack[0].to_string())
}

/// The sibling directories `code` imports from, resolved against `base`.
fn collect_external_import_dirs_from(code: &str, base: &[&str]) -> Vec<String> {
    let mut dirs = Vec::new();
    let mut lines = code.lines();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        // `export … from '…'` is a dependency too. `export default`/`export
        // const` never carry a specifier, so the `from ` check below is what
        // actually discriminates — this only has to let the line through.
        if !trimmed.starts_with("import ")
            && !trimmed.starts_with("export ")
            && !trimmed.starts_with("import{")
            && !trimmed.starts_with("export{")
        {
            continue;
        }
        // A STATEMENT, not a line. A braced clause is routinely written over
        // several lines, and its specifier then sits on the line that closes
        // the brace (`} from '../dir/file.js';`), which starts with `}` and was
        // skipped. The directory was never loaded and every call died with
        // "Error resolving module '../dir/file.js' from 'entry'" — measured on
        // load-skill, 2026-09-21. Read on to the closing brace. An `export
        // const x = {` that is not an import merely skips its own body: an
        // import cannot appear inside an object literal.
        let mut statement = trimmed.to_string();
        if statement.contains('{') && !statement.contains('}') {
            for next in lines.by_ref() {
                statement.push(' ');
                statement.push_str(next.trim());
                if next.contains('}') {
                    break;
                }
            }
        }
        let trimmed = statement.as_str();
        // Extract module specifier from: import ... from 'specifier'
        let spec_start = match trimmed.rfind("from ") {
            Some(i) => i + 5,
            None => continue,
        };
        let spec = trimmed[spec_start..]
            .trim()
            .trim_matches(|c: char| c == '\'' || c == '"' || c == ';');
        if let Some(dir) = resolve_sibling_dir(base, spec) {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

/// Load files from external sibling directories referenced by `../` imports.
///
/// Scans the entry code and all sibling files for `import ... from '../dir/...'`
/// patterns, then loads code files from those referenced directories.
///
/// The returned map uses keys like `"dir-name/file.js"` which match what the
/// QuickJS module resolver produces when resolving `../dir-name/file.js` from
/// an entry module.
#[allow(clippy::too_many_arguments)]
pub async fn load_external_modules<S, B>(
    storage: &S,
    binary_storage: &B,
    tenant_id: &str,
    repo_id: &str,
    branch: &str,
    functions_workspace: &str,
    function_path: &str,
    entry_code: &str,
    sibling_files: &HashMap<String, String>,
) -> Result<HashMap<String, String>>
where
    S: Storage,
    B: BinaryStorage,
{
    // Collect external dirs from entry code and all sibling files
    let mut external_dirs = collect_external_import_dirs(entry_code);
    for code in sibling_files.values() {
        for dir in collect_external_import_dirs(code) {
            if !external_dirs.contains(&dir) {
                external_dirs.push(dir);
            }
        }
    }

    if external_dirs.is_empty() {
        return Ok(HashMap::new());
    }

    let parent_path = Path::new(function_path)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    let mut result = HashMap::new();

    // TRANSITIVE, because a shared library may depend on another one.
    //
    // This used to be a single pass over `external_dirs`, which meant only the
    // dependencies named by the ENTRY (or its own siblings) were ever loaded.
    // A library that imported a second library resolved for every function
    // that happened to name that second library itself, and failed for every
    // function that did not — the same source line working or not depending on
    // who imported it. `external_dirs` grows as each newly-loaded file is
    // scanned, and `loaded_dirs` bounds the walk so a dependency cycle between
    // two libraries terminates instead of scanning forever.
    let mut loaded_dirs: Vec<String> = Vec::new();
    let mut cursor = 0;

    while cursor < external_dirs.len() {
        let dir_name = external_dirs[cursor].clone();
        cursor += 1;

        if loaded_dirs.contains(&dir_name) {
            continue;
        }
        loaded_dirs.push(dir_name.clone());

        let dir_name = &dir_name;
        let dir_prefix = format!("{}/{}/", parent_path, dir_name);

        let descendants = storage
            .nodes()
            .scan_by_path_prefix(
                StorageScope::new(tenant_id, repo_id, branch, functions_workspace),
                &dir_prefix,
                ListOptions::default(),
            )
            .await?;

        for child in &descendants {
            let relative = child
                .path
                .strip_prefix(&dir_prefix)
                .unwrap_or(child.name.as_str());

            // Only load code files
            if !relative.ends_with(".js") && !relative.ends_with(".mjs") {
                continue;
            }

            // Key format: "dir_name/filename.js" to match module resolver output
            let key = format!("{}/{}", dir_name, relative);

            match extract_code_from_asset(child, tenant_id, binary_storage).await {
                Ok(code) => {
                    // Whatever THIS module imports is a dependency of the
                    // function too — queue any directory it names.
                    // Resolved against THIS module's own directory: a library
                    // one level down may reach further up than one `../`.
                    let base: Vec<&str> = match key.rfind('/') {
                        Some(i) => key[..i].split('/').collect(),
                        None => vec![],
                    };
                    for dir in collect_external_import_dirs_from(&code, &base) {
                        if !external_dirs.contains(&dir) {
                            external_dirs.push(dir);
                        }
                    }
                    result.insert(key, code);
                }
                Err(e) => {
                    tracing::warn!(
                        file = %key,
                        error = %e,
                        "Failed to load external module, skipping"
                    );
                }
            }
        }
    }

    tracing::debug!(
        function_path = %function_path,
        external_dirs = ?external_dirs,
        files_loaded = result.len(),
        "Loaded external modules"
    );

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `raisin:Function` node carrying just the property under test.
    fn function_node(language: Option<&str>) -> Node {
        let properties = match language {
            Some(lang) => serde_json::json!({ "language": lang }),
            None => serde_json::json!({}),
        };
        serde_json::from_value(serde_json::json!({
            "id": "fn-1",
            "name": "greet",
            "path": "/greet",
            "node_type": "raisin:Function",
            "properties": properties,
            "children": [],
            "parent": null,
            "version": 1,
            "created_at": null,
            "updated_at": null,
            "published_by": null,
        }))
        .expect("a raisin:Function node")
    }

    #[test]
    fn extract_language_agrees_with_from_str_for_every_variant() {
        // ONE table decides what a `language` property means, and it lives in
        // `FromStr`. This used to be a second hand-rolled match that accepted
        // javascript/js/starlark/python and REJECTED `sql` — a language every
        // other reader of the same property accepts — so a SQL function loaded
        // from the HTTP helpers and failed from the job executor.
        for (spelling, expected) in [
            ("javascript", FunctionLanguage::JavaScript),
            ("js", FunctionLanguage::JavaScript),
            ("JavaScript", FunctionLanguage::JavaScript),
            ("starlark", FunctionLanguage::Starlark),
            ("python", FunctionLanguage::Starlark),
            ("sql", FunctionLanguage::Sql),
            ("SQL", FunctionLanguage::Sql),
            ("wasm", FunctionLanguage::Wasm),
            ("wasm-component", FunctionLanguage::Wasm),
            ("WASM", FunctionLanguage::Wasm),
        ] {
            let from_str: FunctionLanguage = spelling
                .parse()
                .unwrap_or_else(|e| panic!("FromStr rejected {spelling}: {e}"));
            assert_eq!(from_str, expected, "FromStr for {spelling}");
            assert_eq!(
                extract_language(&function_node(Some(spelling))).unwrap(),
                expected,
                "extract_language for {spelling}"
            );
        }

        // And every variant's own Display spelling round-trips through both.
        for expected in [
            FunctionLanguage::JavaScript,
            FunctionLanguage::Starlark,
            FunctionLanguage::Sql,
            FunctionLanguage::Wasm,
        ] {
            let display = expected.to_string();
            assert_eq!(display.parse::<FunctionLanguage>().unwrap(), expected);
            assert_eq!(
                extract_language(&function_node(Some(&display))).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn a_missing_language_is_javascript_and_an_unknown_one_is_an_error() {
        assert_eq!(
            extract_language(&function_node(None)).unwrap(),
            FunctionLanguage::JavaScript
        );
        assert!(extract_language(&function_node(Some("brainfuck"))).is_err());
    }

    #[test]
    fn test_collect_external_import_dirs_basic() {
        let code = r#"
import { log, setContext } from '../agent-shared/logger.js';
import { buildHistoryFromChat } from '../agent-shared/history.js';
import { safeJson } from './utils.js';
"#;
        let dirs = collect_external_import_dirs(code);
        assert_eq!(dirs, vec!["agent-shared"]);
    }

    #[test]
    fn test_collect_external_import_dirs_multiple() {
        let code = r#"
import { log } from '../agent-shared/logger.js';
import { helper } from '../other-lib/helper.js';
"#;
        let dirs = collect_external_import_dirs(code);
        assert_eq!(dirs, vec!["agent-shared", "other-lib"]);
    }

    #[test]
    fn a_library_one_level_down_reaches_a_sibling_two_levels_up() {
        // library/update-node/index.js → '../../verify-automation/index.js' is
        // the sibling `verify-automation`, the key the resolver produces.
        let code = "import { deployBlockers } from '../../verify-automation/index.js';";
        assert_eq!(
            collect_external_import_dirs_from(code, &["library", "update-node"]),
            vec!["verify-automation"]
        );
        // From the function's own directory the same specifier leaves the
        // parent entirely: nothing the loader can serve.
        assert!(collect_external_import_dirs(code).is_empty());
        // One level still means exactly what it always meant.
        let one = "import { x } from '../library/update-node/index.js';";
        assert_eq!(collect_external_import_dirs(one), vec!["library"]);
        assert_eq!(
            collect_external_import_dirs_from(one, &["verify-automation"]),
            vec!["library"]
        );
    }

    #[test]
    fn collect_external_import_dirs_reads_a_multi_line_import() {
        // The exact shape load-skill shipped with in v0.6.36: the specifier is
        // on the line that closes the brace, which starts with `}`. Read line by
        // line, the directory was never found and every call failed with
        // "Error resolving module '../agent-shared/skills.js' from 'entry'".
        let code = r#"
import {
  SKILL_NODE_TYPE,
  loadSkillGrant,
} from '../agent-shared/skills.js';
export {
  a,
  b,
} from '../refs/ref-shared/refs.js';
import { one } from '../single/x.js';
export const config = {
  from: '../not-an-import/x.js',
};
"#;
        let dirs = collect_external_import_dirs(code);
        assert_eq!(dirs, vec!["agent-shared", "refs", "single"]);
    }

    #[test]
    fn collect_external_import_dirs_sees_a_re_export() {
        // `export … from` makes the module a dependency exactly as `import`
        // does. Missing it is what broke the MCP tools: a shared library
        // re-exporting one helper from a sibling library resolved when a
        // function named that path itself, and died when the same line sat one
        // level in.
        let code = r#"
export { refPathOf, refWsOf, isResolved } from '../refs/ref-shared/refs.js';
export * from '../other-lib/all.js';
"#;
        let dirs = collect_external_import_dirs(code);
        assert_eq!(dirs, vec!["refs", "other-lib"]);
    }

    #[test]
    fn a_local_export_is_not_a_dependency() {
        // `export const` / `export function` / `export default` carry no
        // specifier — letting the line through must not invent a directory.
        let code = r#"
export const REF_FIELD_TYPES = new Set(['ReferenceField']);
export function envelope(path, workspace) { return {}; }
export default envelope;
export { envelope };
export { local } from './sibling.js';
"#;
        assert!(
            collect_external_import_dirs(code).is_empty(),
            "only ../ specifiers name an external directory"
        );
    }

    #[test]
    fn a_nested_external_keeps_its_first_segment() {
        // The dir NAME is the first segment; the rest becomes part of the key
        // (`refs/ref-shared/refs.js`), which is exactly what the resolver
        // produces for `../refs/ref-shared/refs.js`.
        let code = "import { x } from '../refs/ref-shared/refs.js';";
        assert_eq!(collect_external_import_dirs(code), vec!["refs"]);
    }

    #[test]
    fn test_collect_external_import_dirs_no_externals() {
        let code = r#"
import { log } from './logger.js';
import { helper } from './helper.js';
"#;
        let dirs = collect_external_import_dirs(code);
        assert!(dirs.is_empty());
    }

    #[test]
    fn test_collect_external_import_dirs_double_quotes() {
        let code = r#"
import { log } from "../agent-shared/logger.js";
"#;
        let dirs = collect_external_import_dirs(code);
        assert_eq!(dirs, vec!["agent-shared"]);
    }

    fn code_asset(storage_key: &str) -> Node {
        let mut metadata = std::collections::HashMap::new();
        metadata.insert(
            "storage_key".to_string(),
            PropertyValue::String(storage_key.to_string()),
        );
        let mut node = Node {
            path: "/lib/x/index.js".into(),
            ..Default::default()
        };
        node.properties.insert(
            "file".to_string(),
            PropertyValue::Resource(raisin_models::nodes::properties::value::Resource {
                uuid: "r".into(),
                name: None,
                size: None,
                mime_type: None,
                url: None,
                metadata: Some(metadata),
                is_loaded: None,
                is_external: None,
                created_at: chrono::Utc::now().into(),
                updated_at: chrono::Utc::now().into(),
            }),
        );
        node
    }

    #[tokio::test]
    async fn code_is_read_only_from_a_key_of_the_functions_tenant() {
        use raisin_binary::BinaryStorage;
        let dir = tempfile::tempdir().unwrap();
        let bin = raisin_binary::FilesystemBinaryStorage::new(dir.path(), None);
        let own = bin
            .put_bytes(b"export default 1", None, Some("js"), None, Some("acme"))
            .await
            .unwrap();
        let foreign = bin
            .put_bytes(b"secret", None, Some("js"), None, Some("other"))
            .await
            .unwrap();

        let code = extract_code_from_asset(&code_asset(&own.key), "acme", &bin)
            .await
            .unwrap();
        assert_eq!(code, "export default 1");

        let err = extract_code_from_asset(&code_asset(&foreign.key), "acme", &bin)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("outside this tenant"), "{err}");
        let err = extract_code_bytes_from_asset(&code_asset(&foreign.key), "acme", &bin)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("outside this tenant"), "{err}");
    }

    #[tokio::test]
    async fn only_a_function_node_is_loaded_as_a_function() {
        use raisin_storage::{
            BranchRepository, CreateNodeOptions, NodeRepository, RegistryRepository,
            RepositoryManagementRepository, Storage, StorageScope,
        };
        let dir = tempfile::tempdir().unwrap();
        let st = raisin_rocksdb::RocksDBStorage::new(dir.path()).unwrap();
        st.registry()
            .register_tenant("t", Default::default())
            .await
            .unwrap();
        st.repository_management()
            .create_repository(
                "t",
                "r",
                raisin_context::RepositoryConfig {
                    default_language: "en".into(),
                    supported_languages: vec!["en".into()],
                    locale_fallback_chains: Default::default(),
                    default_branch: "main".into(),
                    description: None,
                    tags: Default::default(),
                    localized_names: Default::default(),
                },
            )
            .await
            .unwrap();
        st.branches()
            .create_branch("t", "r", "main", "system", None, None, false, false)
            .await
            .unwrap();
        let mut asset = function_node(Some("javascript"));
        asset.node_type = "raisin:Asset".into();
        asset.properties.insert(
            "execution_context".into(),
            PropertyValue::String("system".into()),
        );
        let opts = CreateNodeOptions {
            validate_schema: false,
            validate_parent_allows_child: false,
            validate_workspace_allows_type: false,
            ..Default::default()
        };
        st.nodes()
            .create(
                StorageScope::new("t", "r", "main", "functions"),
                asset,
                opts.clone(),
            )
            .await
            .unwrap();
        let err = load_function_node(&st, "t", "r", "main", "functions", "/greet")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not a function"), "{err}");

        let mut f = function_node(Some("javascript"));
        f.id = "fn-2".into();
        f.name = "real".into();
        f.path = "/real".into();
        st.nodes()
            .create(StorageScope::new("t", "r", "main", "functions"), f, opts)
            .await
            .unwrap();
        assert!(
            load_function_node(&st, "t", "r", "main", "functions", "/real")
                .await
                .is_ok()
        );
    }

    /// `load_function_code` (the WS invoke, WS SQL, trigger and flow path)
    /// reads `execution: isolated` through the same extractor the HTTP
    /// builders use.
    #[test]
    fn execution_isolated_is_read_from_the_node() {
        let mut f = function_node(Some("javascript"));
        assert!(!extract_isolated(&f));
        f.properties
            .insert("execution".into(), PropertyValue::String("isolated".into()));
        assert!(extract_isolated(&f));
        f.properties
            .insert("execution".into(), PropertyValue::String("other".into()));
        assert!(!extract_isolated(&f));
    }
}

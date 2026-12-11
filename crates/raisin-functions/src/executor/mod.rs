// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! Function execution management

use std::sync::Arc;

use raisin_error::Result;

use crate::api::FunctionApi;
use crate::runtime::RuntimeRegistry;
use crate::types::{ExecutionContext, ExecutionResult, LoadedFunction};

/// Handle to a running or completed function execution
#[derive(Debug, Clone)]
pub struct ExecutionHandle {
    /// Execution ID
    pub execution_id: String,
    /// Whether execution is complete
    pub complete: bool,
}

/// Function executor
///
/// Manages the execution of user-defined functions using the appropriate runtime.
pub struct FunctionExecutor {
    /// Runtime registry
    runtimes: RuntimeRegistry,
}

impl FunctionExecutor {
    /// Create a new function executor
    pub fn new() -> Self {
        Self {
            runtimes: RuntimeRegistry::new(),
        }
    }

    /// Create with custom runtime registry
    pub fn with_runtimes(runtimes: RuntimeRegistry) -> Self {
        Self { runtimes }
    }

    /// Execute a function synchronously
    ///
    /// This blocks until the function completes or times out.
    /// Use for WebAPI endpoints that need immediate response.
    pub async fn execute(
        &self,
        function: &LoadedFunction,
        context: ExecutionContext,
        api: Arc<dyn FunctionApi>,
    ) -> Result<ExecutionResult> {
        // The ONE gate for isolated execution. Every transport (HTTP invoke,
        // webhook, MCP, WS invoke and SQL, triggers, flows, nested calls)
        // reaches a runtime through this method, so an `execution: isolated`
        // function runs only under the Isolated policy that `callPure` sets,
        // and the Isolated policy runs only such a function.
        let isolated_policy = context.policy == crate::types::ExecutionPolicy::Isolated;
        if function.metadata.isolated && !isolated_policy {
            return Err(raisin_error::Error::Validation(format!(
                "Function '{}' is isolated (execution: isolated): it runs only through raisin.functions.callPure",
                function.metadata.name
            )));
        }
        if isolated_policy && !function.metadata.isolated {
            return Err(raisin_error::Error::Validation(format!(
                "raisin.functions.callPure refuses '{}': the function is not marked execution: isolated",
                function.metadata.name
            )));
        }
        // Name the function to the API, for transports that built it without
        // the node path (first path wins; the job executor already set it).
        api.bind_function_path(&function.path);

        let runtime = self
            .runtimes
            .get(function.metadata.language)
            .ok_or_else(|| {
                raisin_error::Error::Validation(format!(
                    "No runtime available for language: {}",
                    function.metadata.language
                ))
            })?;

        tracing::info!(
            execution_id = %context.execution_id,
            function_name = %function.metadata.name,
            language = %function.metadata.language,
            runtime = %runtime.name(),
            "Executing function"
        );

        runtime
            .execute(
                &function.code,
                function.metadata.entry_function_name(),
                context,
                &function.metadata,
                api,
                function.files.clone(),
            )
            .await
    }

    /// Validate function code without executing
    pub fn validate(&self, function: &LoadedFunction) -> Result<()> {
        let runtime = self
            .runtimes
            .get(function.metadata.language)
            .ok_or_else(|| {
                raisin_error::Error::Validation(format!(
                    "No runtime available for language: {}",
                    function.metadata.language
                ))
            })?;

        runtime.validate(&function.code)
    }

    /// Get available languages
    pub fn available_languages(&self) -> Vec<crate::types::FunctionLanguage> {
        self.runtimes.available_languages()
    }
}

impl Default for FunctionExecutor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod isolated_gate_tests {
    use super::*;
    use crate::api::MockFunctionApi;
    use crate::types::{ExecutionPolicy, FunctionCode, FunctionLanguage, FunctionMetadata};

    fn function(isolated: bool) -> LoadedFunction {
        let mut metadata = FunctionMetadata::new("gate".to_string(), FunctionLanguage::JavaScript);
        metadata.isolated = isolated;
        LoadedFunction::new(
            metadata,
            FunctionCode::from("function handler(input) { return { ok: true }; }"),
            "/gate".to_string(),
            "id".to_string(),
            "functions".to_string(),
        )
    }

    async fn run(isolated: bool, policy: ExecutionPolicy) -> Result<ExecutionResult> {
        let ctx = ExecutionContext::new("t", "r", "main", "u").with_policy(policy);
        FunctionExecutor::new()
            .execute(
                &function(isolated),
                ctx,
                Arc::new(MockFunctionApi::new(serde_json::json!({}))),
            )
            .await
    }

    /// Every transport (WS invoke, webhook, HTTP invoke, MCP, triggers, flows)
    /// executes through this method with the Standard policy: an isolated
    /// function is refused for all of them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_isolated_function_is_refused_under_any_other_policy() {
        for policy in [ExecutionPolicy::Standard, ExecutionPolicy::Deterministic] {
            let err = run(true, policy).await.unwrap_err();
            assert!(err
                .to_string()
                .contains("only through raisin.functions.callPure"));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn callpure_refuses_a_function_that_is_not_marked() {
        let err = run(false, ExecutionPolicy::Isolated).await.unwrap_err();
        assert!(err.to_string().contains("not marked execution: isolated"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_marked_function_runs_under_the_isolated_policy_and_an_ordinary_one_as_usual() {
        let r = run(true, ExecutionPolicy::Isolated).await.unwrap();
        assert!(r.success, "{r:?}");
        let r = run(false, ExecutionPolicy::Standard).await.unwrap();
        assert!(r.success, "{r:?}");
    }
}

#[cfg(test)]
mod caller_function_tests {
    use super::*;
    use crate::api::{RaisinFunctionApi, RaisinFunctionApiCallbacks};
    use crate::types::{FunctionCode, FunctionMetadata, NetworkPolicy};
    use std::sync::Mutex;

    /// A WebAssembly function executed by a transport that built its API
    /// without the node path (HTTP/WS invoke, webhook, MCP): a nested call it
    /// makes still names it as `caller_function`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wasm_caller_is_named_to_the_function_it_calls() {
        let seen: Arc<Mutex<Option<crate::types::FunctionCaller>>> = Arc::new(Mutex::new(None));
        let sink = seen.clone();
        let callbacks = RaisinFunctionApiCallbacks::default().with_function_call(Arc::new(
            move |_path, _args, caller, _isolated| {
                *sink.lock().unwrap() = caller;
                Box::pin(async { Ok(serde_json::json!({})) })
            },
        ));
        // The context a transport builds: no `function_path`.
        let ctx = ExecutionContext::new("t", "r", "main", "u");
        assert!(ctx.function_path.is_none());
        let api = Arc::new(RaisinFunctionApi::new(
            ctx.clone(),
            NetworkPolicy::default(),
            callbacks,
        ));
        let function = LoadedFunction::new(
            FunctionMetadata::wasm("rust-fn").with_entry_file("default"),
            FunctionCode::from(include_bytes!("../runtime/wasm/fixtures/echo.wasm").to_vec()),
            "/lib/studio/commerce/place-order".to_string(),
            "id".to_string(),
            "functions".to_string(),
        );
        // Whether the fixture itself succeeds is beside the point: the path
        // is bound before any runtime runs.
        let _ = FunctionExecutor::new()
            .execute(&function, ctx, api.clone())
            .await;
        api.function_call("/lib/studio/other", serde_json::json!({}))
            .await
            .unwrap();
        let caller = seen.lock().unwrap().clone().expect("callback saw a caller");
        assert_eq!(
            caller.caller_function.as_deref(),
            Some("/lib/studio/commerce/place-order")
        );
        assert!(caller.nested);
    }
}

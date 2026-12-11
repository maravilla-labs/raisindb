// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! Function-to-function call implementations for RaisinFunctionApi

use raisin_error::Result;
use serde_json::Value;

use super::RaisinFunctionApi;
use crate::api::FunctionExecuteContext;

impl RaisinFunctionApi {
    pub(crate) async fn impl_function_execute(
        &self,
        function_path: &str,
        arguments: Value,
        context: FunctionExecuteContext,
    ) -> Result<Value> {
        let callback = self.callbacks.function_execute.as_ref().ok_or_else(|| {
            raisin_error::Error::Validation("Function execute callback not configured".to_string())
        })?;

        callback(function_path.to_string(), arguments, context).await
    }

    pub(crate) async fn impl_function_call(
        &self,
        function_path: &str,
        arguments: Value,
    ) -> Result<Value> {
        let callback = self.callbacks.function_call.as_ref().ok_or_else(|| {
            raisin_error::Error::Validation("Function call callback not configured".to_string())
        })?;

        // The nested caller is built HERE, where the calling function's own
        // node path is known (set by the executor, never read from input).
        let nested = crate::types::FunctionCaller::for_nested_call_from(
            self.context.caller.as_ref(),
            self.context
                .function_path
                .as_deref()
                .or_else(|| self.bound_function_path.get().map(String::as_str)),
        );
        callback(function_path.to_string(), arguments, Some(nested), false).await
    }

    pub(crate) async fn impl_function_call_pure(
        &self,
        function_path: &str,
        arguments: Value,
    ) -> Result<Value> {
        let callback = self.callbacks.function_call.as_ref().ok_or_else(|| {
            raisin_error::Error::Validation("Function call callback not configured".to_string())
        })?;
        // No caller is handed on: the callee must not learn who is calling.
        callback(function_path.to_string(), arguments, None, true).await
    }

    pub(crate) async fn impl_flow_run(&self, flow_path: &str, input: Value) -> Result<Value> {
        let callback = self.callbacks.flow_run.as_ref().ok_or_else(|| {
            raisin_error::Error::Validation("Flow run callback not configured".to_string())
        })?;

        callback(flow_path.to_string(), input).await
    }
}

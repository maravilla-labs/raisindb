// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database
// Copyright (C) 2019-2025 SOLUTAS GmbH, Switzerland

//! Step result handlers for the execution loop
//!
//! Extracted from the main execution loop for readability.
//! Handles Wait, Complete, and Error step results.

use crate::runtime::rollback_flow;
use crate::types::{
    FlowCallbacks, FlowDefinition, FlowError, FlowExecutionEvent, FlowResult, FlowStatus, WaitInfo,
    WaitType,
};
use chrono::Utc;
use serde_json::Value;
use std::time::Instant;
use tracing::{error, info, warn};

use super::helpers::{
    calculate_backoff, calculate_timeout, generate_subscription_id, get_max_retries,
    parse_wait_type, MAX_VERSION_CONFLICT_RETRIES,
};

/// Handle a Wait step result: persist state and exit the loop
pub(super) async fn handle_wait_result(
    instance_id: &str,
    instance: &mut crate::types::FlowInstance,
    step_id: &str,
    reason: &str,
    metadata: &Value,
    expected_version: i32,
    version_conflict_retries: u32,
    callbacks: &dyn FlowCallbacks,
) -> FlowResult<()> {
    info!("Step {} waiting for {}, persisting state", step_id, reason);

    // Emit FlowWaiting event
    let _ = callbacks
        .emit_event(
            instance_id,
            FlowExecutionEvent::flow_waiting(step_id, reason, reason),
        )
        .await;

    let policy = instance
        .flow_definition_snapshot
        .pointer("/metadata/custom/execution_limits");
    let limits = crate::types::FlowExecutionLimits::parse(policy)?;
    let deadline =
        instance.started_at + chrono::Duration::milliseconds(limits.max_elapsed_ms as i64);
    // A step's own deadline is clipped to the lifetime deadline; a wait WITHOUT one
    // gets no wake-up job (it consumes nothing while waiting, and the lifetime
    // limit is charged again when it resumes - see FlowExecutionLimits::charge_attempt).
    let timeout_at = calculate_timeout(metadata).map(|step_deadline| step_deadline.min(deadline));
    instance.status = FlowStatus::Waiting;
    instance.wait_info = Some(WaitInfo {
        subscription_id: generate_subscription_id(),
        wait_type: parse_wait_type(reason),
        target_path: metadata
            .get("target_path")
            .and_then(|v| v.as_str().map(String::from)),
        expected_event: metadata
            .get("expected_event")
            .and_then(|v| v.as_str().map(String::from)),
        timeout_at,
    });

    // Schedule a timeout-check wake-up job at the deadline if one is
    // configured. For Scheduled waits this is the wake-up that resumes the
    // flow; for other waits it enforces the timeout (timeout_edge or fail).
    if let Some(timeout_at) = instance.wait_info.as_ref().and_then(|w| w.timeout_at) {
        let timeout_payload = serde_json::json!({
            "instance_id": instance_id,
            "execution_type": "timeout_check",
            "timeout_at": timeout_at.to_rfc3339(),
        });

        match callbacks
            .queue_job_at("FlowInstanceExecution", timeout_payload, timeout_at)
            .await
        {
            Ok(job_id) => {
                info!(
                    "Scheduled timeout check job {} for flow {} at {}",
                    job_id, instance_id, timeout_at
                );
            }
            Err(e) => {
                // Non-fatal: timeout will still be enforced on resume
                warn!(
                    "Failed to schedule timeout check job for flow {}: {}",
                    instance_id, e
                );
            }
        }
    }

    // HARD COMMIT with OCC check
    match callbacks
        .save_instance_with_version(instance, expected_version)
        .await
    {
        Ok(_) => {
            info!("Flow {} persisted in waiting state", instance_id);
            Ok(())
        }
        Err(FlowError::VersionConflict) => {
            // Another process advanced the flow - check retry limit
            if version_conflict_retries >= MAX_VERSION_CONFLICT_RETRIES {
                error!(
                    "Max version conflict retries ({}) exceeded for flow {}",
                    MAX_VERSION_CONFLICT_RETRIES, instance_id
                );
                return Err(FlowError::Other(format!(
                    "Flow {} exceeded max version conflict retries ({})",
                    instance_id, MAX_VERSION_CONFLICT_RETRIES
                )));
            }
            warn!(
                "Version conflict on flow {}, retry {}/{}",
                instance_id,
                version_conflict_retries + 1,
                MAX_VERSION_CONFLICT_RETRIES
            );
            // Add delay to reduce contention
            tokio::time::sleep(std::time::Duration::from_millis(
                50 * (version_conflict_retries + 1) as u64,
            ))
            .await;
            Box::pin(super::execution_loop::execute_flow_with_retry(
                instance_id,
                callbacks,
                version_conflict_retries + 1,
            ))
            .await
        }
        Err(e) => Err(e),
    }
}

/// Handle a Complete step result: finalize and persist the flow
pub(super) async fn handle_complete_result(
    instance_id: &str,
    instance: &mut crate::types::FlowInstance,
    step_id: &str,
    output: Value,
    expected_version: i32,
    step_duration_ms: u64,
    flow_start: &Instant,
    callbacks: &dyn FlowCallbacks,
) -> FlowResult<()> {
    info!("Flow {} completed successfully", instance_id);

    // Emit StepCompleted for the end node
    let _ = callbacks
        .emit_event(
            instance_id,
            FlowExecutionEvent::step_completed(step_id, output.clone(), step_duration_ms),
        )
        .await;

    instance.status = FlowStatus::Completed;
    instance.output = Some(output.clone());
    instance.completed_at = Some(Utc::now());

    // Calculate total duration
    let total_duration_ms = flow_start.elapsed().as_millis() as u64;
    instance.metrics.total_duration_ms = total_duration_ms;

    // Emit FlowCompleted event
    let _ = callbacks
        .emit_event(
            instance_id,
            FlowExecutionEvent::flow_completed(output.clone(), total_duration_ms),
        )
        .await;

    callbacks
        .save_instance_with_version(instance, expected_version)
        .await?;

    // Notify the parent flow (sub-flow / parallel branch) of completion
    notify_parent_flow(instance, "completed", Some(output), None, callbacks).await;

    Ok(())
}

/// Queue a resume job for the parent flow when a child flow (sub-flow or
/// parallel branch) reaches a terminal state.
///
/// Best-effort: failures are logged, the wait sweeper / timeout machinery
/// acts as the backstop for a lost notification.
pub(crate) async fn notify_parent_flow(
    instance: &crate::types::FlowInstance,
    status: &str,
    output: Option<Value>,
    error: Option<String>,
    callbacks: &dyn FlowCallbacks,
) {
    let Some(parent_instance_id) = instance.parent_instance_ref.clone() else {
        return;
    };

    let get_var = |key: &str| {
        instance
            .variables
            .get(key)
            .and_then(|v| v.as_str())
            .map(String::from)
    };

    let resume_payload = serde_json::json!({
        "instance_id": parent_instance_id,
        "execution_type": "resume",
        "resume_reason": "child_flow_terminal",
        "resume_data": {
            "child_completed": true,
            "child_instance_id": instance.id,
            "parent_step_id": get_var("__parent_step_id"),
            "branch_id": get_var("__branch_id"),
            "status": status,
            "output": output,
            "error": error,
        },
    });

    match callbacks
        .queue_job("FlowInstanceExecution", resume_payload)
        .await
    {
        Ok(job_id) => {
            info!(
                "Child flow {} {} - queued parent {} resume job {}",
                instance.id, status, parent_instance_id, job_id
            );
        }
        Err(e) => {
            error!(
                "Child flow {} {} but failed to queue parent {} resume: {}",
                instance.id, status, parent_instance_id, e
            );
        }
    }
}

/// Transition the flow into a Retry wait and schedule the wake-up job.
async fn schedule_retry(
    instance_id: &str,
    instance: &mut crate::types::FlowInstance,
    step: &crate::types::FlowNode,
    expected_version: i32,
    callbacks: &dyn FlowCallbacks,
) -> FlowResult<bool> {
    instance.retry_count += 1;
    instance.metrics.retry_count += 1;
    let backoff = calculate_backoff(instance.retry_count, Some(step));

    warn!(
        "Retrying flow {} (attempt {}) after {:?}",
        instance_id, instance.retry_count, backoff
    );

    let limits = crate::types::FlowExecutionLimits::parse(
        instance
            .flow_definition_snapshot
            .pointer("/metadata/custom/execution_limits"),
    )?;
    let deadline =
        instance.started_at + chrono::Duration::milliseconds(limits.max_elapsed_ms as i64);
    let retry_at = (Utc::now() + backoff).min(deadline);
    instance.status = FlowStatus::Waiting;
    instance.wait_info = Some(WaitInfo {
        subscription_id: generate_subscription_id(),
        wait_type: WaitType::Retry,
        target_path: None,
        expected_event: None,
        timeout_at: Some(retry_at),
    });

    callbacks
        .save_instance_with_version(instance, expected_version)
        .await?;

    // Schedule the retry wake-up: check_flow_timeout routes Retry waits
    // to a normal resume once the backoff has elapsed.
    let retry_payload = serde_json::json!({
        "instance_id": instance_id,
        "execution_type": "timeout_check",
        "timeout_at": retry_at.to_rfc3339(),
    });
    match callbacks
        .queue_job_at("FlowInstanceExecution", retry_payload, retry_at)
        .await
    {
        Ok(job_id) => {
            info!(
                "Scheduled retry wake-up job {} for flow {} at {}",
                job_id, instance_id, retry_at
            );
        }
        Err(e) => {
            warn!(
                "Failed to schedule retry wake-up job for flow {}: {}",
                instance_id, e
            );
        }
    }
    Ok(true) // Return from loop
}

/// Handle an Error step result: retry, error edges, continue-on-fail, or fail
///
/// Returns `Ok(true)` if the caller should return from the loop,
/// `Ok(false)` if the loop should continue (error edge / continue-on-fail).
pub(super) async fn handle_error_result(
    instance_id: &str,
    instance: &mut crate::types::FlowInstance,
    current_step: &crate::types::FlowNode,
    flow_def: &FlowDefinition,
    error: FlowError,
    expected_version: i32,
    step_duration_ms: u64,
    flow_start: &Instant,
    callbacks: &dyn FlowCallbacks,
) -> FlowResult<bool> {
    error!("Step {} failed with error: {}", current_step.id, error);

    // Emit StepFailed event
    let _ = callbacks
        .emit_event(
            instance_id,
            FlowExecutionEvent::step_failed(&current_step.id, error.to_string(), step_duration_ms),
        )
        .await;

    // Retry first: the error edge / continue-on-fail / rollback are
    // last-resort paths once the retry budget is exhausted.
    // A permanent error (identity / permission / configuration refusal) skips
    // the budget: the same step would be refused the same way.
    let max_retries = if error.is_permanent() {
        0
    } else {
        get_max_retries(current_step)
    };
    if instance.retry_count < max_retries {
        return schedule_retry(
            instance_id,
            instance,
            current_step,
            expected_version,
            callbacks,
        )
        .await;
    }

    // Check for error_edge - if set, follow it instead of failing
    let error_edge = current_step
        .properties
        .get("error_edge")
        .and_then(|v| v.as_str())
        .map(String::from);

    if let Some(error_target) = error_edge {
        info!(
            "Step {} has error_edge, navigating to error handler: {}",
            current_step.id, error_target
        );

        // Populate $.error context for error handler node
        if let Value::Object(ref mut vars) = instance.variables {
            vars.insert(
                "error".to_string(),
                serde_json::json!({
                    "error_type": "step_error",
                    "message": error.to_string(),
                    "step_id": current_step.id,
                    "timestamp": Utc::now().to_rfc3339(),
                }),
            );
        }

        instance.current_node_id = error_target;
        instance.retry_count = 0; // Reset retry count for error path
        return Ok(false); // Continue loop - follow error edge
    }

    // Check for continue_on_fail - if set, continue to next step
    if continues_after_error(current_step) {
        info!(
            "Step {} has continue_on_fail=true, continuing despite error",
            current_step.id
        );

        // Populate $.error context for downstream steps
        if let Value::Object(ref mut vars) = instance.variables {
            vars.insert(
                "error".to_string(),
                serde_json::json!({
                    "error_type": "step_error",
                    "message": error.to_string(),
                    "step_id": current_step.id,
                    "timestamp": Utc::now().to_rfc3339(),
                    "continued": true,
                }),
            );
        }

        // Get next node and continue
        let next_node_id = flow_def
            .next_node_id(&current_step.id)
            .unwrap_or_else(|| "end".to_string());
        instance.current_node_id = next_node_id;
        instance.retry_count = 0;
        return Ok(false); // Continue loop
    }

    // Retries exhausted, no error edge, no continue-on-fail: fail the flow
    // and run saga compensation
    error!(
        "Flow {} failed after {} retries, initiating rollback",
        instance_id, instance.retry_count
    );

    // Always `Err`, so the `true` is never observed; it is the safe reading if
    // that ever changes, because `false` would send the executor back around the
    // loop on a flow it has just marked failed.
    fail_flow_terminally(
        instance_id,
        instance,
        &current_step.id,
        error,
        flow_start,
        callbacks,
    )
    .await
    .map(|()| true)
}

/// Whether a failed step lets the flow carry on to its successor.
///
/// `continue_on_fail: true`, or the designer's node-level `on_error` set to
/// `continue` or `skip`. `on_error` was lowered onto the node all along but
/// read by nothing, so the designer's "Continue" and "Skip" choices ran as
/// "Stop". Both mean "do not fail the flow because of this step": `skip`
/// treats the step as skipped, `continue` treats the error as ignored, and
/// in both cases the next sibling runs with `error.*` populated.
pub(crate) fn continues_after_error(step: &crate::types::FlowNode) -> bool {
    let continue_on_fail = step
        .properties
        .get("continue_on_fail")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let on_error_continues = matches!(
        step.properties.get("on_error").and_then(|v| v.as_str()),
        Some("continue") | Some("skip")
    );
    continue_on_fail || on_error_continues
}

/// Fail the flow NOW: no retry, no error edge, no continue-on-fail.
///
/// This is the tail of `handle_error_result` — reached once the recovery
/// options are exhausted — extracted so a RUNAWAY GUARD can jump straight to
/// it. For a guard, every recovery option is actively wrong: retrying re-enters
/// the same non-terminating cycle, and an error edge lets the flow carry on
/// from a state the engine has already declared it cannot reason about. The
/// order of what follows is load-bearing: mark failed, compensate, emit, save,
/// then tell a waiting parent — a parent parked on a join is released only by
/// that last call, and skipping it strands the whole tree.
///
/// Always returns `Err(error)`, after the instance has been persisted.
pub(super) async fn fail_flow_terminally(
    instance_id: &str,
    instance: &mut crate::types::FlowInstance,
    failed_step_id: &str,
    error: FlowError,
    flow_start: &Instant,
    callbacks: &dyn FlowCallbacks,
) -> FlowResult<()> {
    instance.status = FlowStatus::Failed;
    instance.error = Some(error.to_string());
    instance.completed_at = Some(Utc::now());

    // Execute saga compensation (saves progress per compensation and sets
    // the final RolledBack status when compensations ran)
    rollback_flow(instance, callbacks).await?;

    // Calculate total duration and emit FlowFailed event
    let total_duration_ms = flow_start.elapsed().as_millis() as u64;
    let _ = callbacks
        .emit_event(
            instance_id,
            FlowExecutionEvent::flow_failed(
                error.to_string(),
                Some(failed_step_id.to_string()),
                total_duration_ms,
            ),
        )
        .await;

    // Plain save: rollback_flow already persisted mid-rollback progress
    // (bumping the version past expected_version), and this failure path
    // has a single writer.
    callbacks.save_instance(instance).await?;

    // Notify the parent flow (sub-flow / parallel branch) of the failure
    notify_parent_flow(instance, "failed", None, Some(error.to_string()), callbacks).await;

    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FlowNode, StepType};
    use std::collections::HashMap;

    fn step(props: &[(&str, Value)]) -> FlowNode {
        FlowNode {
            id: "s".to_string(),
            step_type: StepType::FunctionStep,
            properties: props
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect::<HashMap<_, _>>(),
            children: Vec::new(),
            next_node: None,
        }
    }

    /// The designer's `on_error: continue | skip` means the same as
    /// `continue_on_fail`; `stop` (or nothing) fails the flow.
    #[test]
    fn test_on_error_continue_and_skip_carry_on_like_continue_on_fail() {
        assert!(continues_after_error(&step(&[(
            "continue_on_fail",
            Value::Bool(true)
        )])));
        assert!(continues_after_error(&step(&[(
            "on_error",
            Value::from("continue")
        )])));
        assert!(continues_after_error(&step(&[(
            "on_error",
            Value::from("skip")
        )])));
        assert!(!continues_after_error(&step(&[(
            "on_error",
            Value::from("stop")
        )])));
        assert!(!continues_after_error(&step(&[])));
    }
}

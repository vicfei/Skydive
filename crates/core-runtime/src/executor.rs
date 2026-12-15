//! The executor: the only code that touches the desktop (design §7.7, §7.8).
//!
//! It performs the final checks, records L2, runs the sub-operations in order
//! and reports facts back. It never decides what an action means.

use crate::gate::{ControlGate, GateRefusal};
use crate::ingress::{ExecutorEvent, ExecutorOrder};
use skydive_desktop::{DesktopBackend, DesktopError, DispatchReceipt, SubOperation};
use skydive_protocol::*;
use std::sync::Arc;
use tokio::sync::mpsc::{self, UnboundedReceiver};

/// Test seam: where the executor ends, the way a crash would end it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExecutorConfig {
    pub crash: Option<CrashPoint>,
}

/// A point at which the executor stops reporting and exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrashPoint {
    /// `None` for any action.
    pub action: Option<ActionId>,
    /// The executor ends once this many sub-operations of the action have run.
    pub after_sub_ops: usize,
}

/// How a single dispatch ended for the executor task itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Reported,
    /// The configured crash point was reached; the task ends here.
    Crashed,
}

/// Runs the executor until the order channel closes or the configured crash point is reached.
pub async fn run(
    mut orders: UnboundedReceiver<ExecutorOrder>,
    gate: ControlGate,
    desktop: Arc<dyn DesktopBackend>,
    clock: Arc<dyn Clock>,
    events: mpsc::Sender<ExecutorEvent>,
    config: ExecutorConfig,
) {
    while let Some(order) = orders.recv().await {
        match order {
            ExecutorOrder::Dispatch { permit, plan } => {
                if dispatch_one(
                    &gate,
                    desktop.as_ref(),
                    clock.as_ref(),
                    &events,
                    &config,
                    &permit,
                    &plan,
                )
                .await
                    == Outcome::Crashed
                {
                    return;
                }
            }
            ExecutorOrder::Restore { entries } => match desktop.restore_input_state(&entries).await
            {
                Ok(receipt) => {
                    let _ = events
                        .send(ExecutorEvent::Restored {
                            kinds: receipt.restored,
                            at_mono_ns: receipt.completed_mono_ns,
                        })
                        .await;
                }
                Err(error) => tracing::warn!(%error, "restoring input state failed"),
            },
        }
    }
}

async fn dispatch_one(
    gate: &ControlGate,
    desktop: &dyn DesktopBackend,
    clock: &dyn Clock,
    events: &mpsc::Sender<ExecutorEvent>,
    config: &ExecutorConfig,
    permit: &DispatchPermit,
    plan: &[SubOperation],
) -> Outcome {
    let action_id = permit.action_id;
    let permit_id = permit.permit_id;

    // Final checks, in order. Any failure here means no OS call is made.
    if clock.now_mono_ns() >= permit.expires_mono_ns {
        let _ = events
            .send(ExecutorEvent::Refused {
                action_id,
                permit_id,
                refusal: GateRefusal::Expired,
                detail: "the permit expired before dispatch".to_owned(),
            })
            .await;
        return Outcome::Reported;
    }
    if let Err(refusal) = gate.admits(permit) {
        let _ = events
            .send(ExecutorEvent::Refused {
                action_id,
                permit_id,
                refusal,
                detail: String::new(),
            })
            .await;
        return Outcome::Reported;
    }

    // L2: from here on the action runs through, including every release that follows.
    let started = clock.now_mono_ns();
    let _ = events
        .send(ExecutorEvent::Started {
            action_id,
            permit_id,
            at_mono_ns: started,
        })
        .await;

    for (index, sub_op) in plan.iter().enumerate() {
        if config.crash.is_some_and(|point| {
            point.action.is_none_or(|id| id == action_id) && point.after_sub_ops == index
        }) {
            // the previous sub-operations ran; the process dies before this one
            return Outcome::Crashed;
        }
        let result: Result<DispatchReceipt, DesktopError> =
            desktop.dispatch(permit, &sub_op.command).await;
        if let Err(error) = result {
            let _ = events
                .send(ExecutorEvent::Failed {
                    action_id,
                    permit_id,
                    failure: ActionFailure {
                        code: FailureCode::DesktopError,
                        detail: Some(error.to_string()),
                        partial: index > 0,
                    },
                })
                .await;
            return Outcome::Reported;
        }
    }
    let completed = clock.now_mono_ns();
    let _ = events
        .send(ExecutorEvent::Completed {
            action_id,
            permit_id,
            started_mono_ns: started,
            completed_mono_ns: completed,
        })
        .await;
    Outcome::Reported
}

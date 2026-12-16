//! The model gateway: the only place where a model meets the core (design §6, §12).
//!
//! A model only ever suggests. The gateway takes what a model produces, stamps
//! it with the connection and epoch it arrived on, and hands it to the core,
//! which decides everything else. In the other direction it feeds the model
//! with tasks and frames, and tells it how its suggestions fared.

use skydive_core::ModelEvent;
use skydive_media::scheduler::{admit, Admission};
use skydive_protocol::*;
use skydive_telemetry::Counter;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc};

pub mod scripted;

/// What a model needs to know about the task it was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskView {
    pub task_id: TaskId,
    /// The task this one continues after a stop or a take-over, if any: the
    /// same intention, started over, and what happened before it still happened.
    pub supersedes_task_id: Option<TaskId>,
    pub generation: Generation,
    pub model_epoch: ModelEpoch,
    pub user_intent: String,
}

/// A frame on its way into a model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameView {
    pub meta: FrameMeta,
    /// RGBA8 pixels, row-major, `meta.pixel_width * 4` bytes per row.
    pub pixels: Arc<[u8]>,
    /// How old the frame was when the gateway sent it (design §5.6).
    pub age_ms: u64,
    /// A keyframe that was late. It was still sent, and the model should be told.
    pub delayed: bool,
}

/// What the core decided, as far as the model is entitled to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Feedback {
    /// The proposal never became an action.
    ProposalRejected {
        proposal_id: String,
        reason: String,
    },
    /// The proposal became an action.
    ProposalAccepted {
        proposal_id: String,
        action_id: ActionId,
    },
    /// An action moved. The model is told the state, never the reasoning.
    ActionState {
        action_id: ActionId,
        from: ActionState,
        to: ActionState,
    },
    TaskState {
        state: TaskState,
    },
    /// The user answered the question about an action. What became of the
    /// action follows.
    Decision {
        action_id: ActionId,
        allow: bool,
    },
    /// The user stopped the agent.
    Stopped {
        reason: String,
    },
    /// The user took over.
    Takeover {
        signal: String,
    },
    /// The model's connection was replaced; everything it said before is void.
    EpochAdvanced {
        new: ModelEpoch,
    },
}

impl Feedback {
    /// The feedback an event carries, if it carries any.
    pub fn from_event(event: &CoreEvent) -> Option<Feedback> {
        match event {
            CoreEvent::ProposalRejected {
                proposal_id,
                reason,
            } => Some(Feedback::ProposalRejected {
                proposal_id: proposal_id.clone(),
                reason: reason.clone(),
            }),
            CoreEvent::ProposalReceived {
                proposal_id,
                action_id,
            } => Some(Feedback::ProposalAccepted {
                proposal_id: proposal_id.clone(),
                action_id: *action_id,
            }),
            CoreEvent::ActionStateChanged {
                action_id,
                from,
                to,
                ..
            } => Some(Feedback::ActionState {
                action_id: *action_id,
                from: *from,
                to: *to,
            }),
            CoreEvent::TaskStateChanged { state, .. } => {
                Some(Feedback::TaskState { state: *state })
            }
            CoreEvent::ApprovalDecided {
                action_id, allow, ..
            } => Some(Feedback::Decision {
                action_id: *action_id,
                allow: *allow,
            }),
            CoreEvent::StopRequested { reason } => Some(Feedback::Stopped {
                reason: reason.clone(),
            }),
            CoreEvent::TakeoverDetected { signal } => Some(Feedback::Takeover {
                signal: signal.clone(),
            }),
            CoreEvent::ModelEpochAdvanced { new, .. } => Some(Feedback::EpochAdvanced {
                new: ModelEpoch(*new),
            }),
            _ => None,
        }
    }
}

/// Something a model says.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelOutput {
    /// A suggested action, in the model's own words.
    Proposal(ProposedAction),
    /// The model says the task is done. A claim; the core decides what it is worth.
    CompletionClaim { summary: String },
}

/// Why a model could not be talked to.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AdapterError {
    #[error("the model is unreachable: {0}")]
    Unreachable(String),
}

/// What every model adapter must be able to do (design §6, §18.4).
///
/// Nothing here may block for long: frames arrive continuously, and a slow model
/// is a model that sees fewer frames, never a core that waits.
#[async_trait::async_trait]
pub trait ModelAdapter: Send + Sync {
    /// The adapter and the model, by name, for the capability report.
    fn describe(&self) -> (String, String);

    /// What the model can actually do. The report must reflect real behaviour (§18.4).
    fn capabilities(&self) -> ModelCapabilities;

    /// A task starts, or continues after an interruption.
    async fn task(&self, task: &TaskView) -> Result<(), AdapterError>;

    /// A frame for the model.
    async fn frame(&self, frame: &FrameView) -> Result<(), AdapterError>;

    /// What the core decided about the model's earlier output.
    async fn feedback(&self, feedback: &Feedback) -> Result<(), AdapterError>;

    /// The next thing the model says, waiting until there is one.
    async fn next_output(&self) -> Result<ModelOutput, AdapterError>;
}

/// What the gateway needs to know that is not a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatewayConfig {
    /// The frame-age rule as the gateway applies it: an ordinary frame older than this is not sent (design §5.6).
    pub max_frame_age_ms: u64,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            max_frame_age_ms: 1_000,
        }
    }
}

/// Wires a model to a running core with the default configuration.
pub async fn run(
    core: skydive_core::CoreHandle,
    clock: Arc<dyn Clock>,
    adapter: Arc<dyn ModelAdapter>,
) {
    run_with(GatewayConfig::default(), core, clock, adapter).await;
}

/// Wires a model to a running core, and returns when the core is gone.
///
/// The gateway owns the model's connection identity. Every proposal is stamped
/// with the connection and with the epoch the core is on at that moment (I11):
/// a model cannot claim an epoch; only the core can assign one.
pub async fn run_with(
    config: GatewayConfig,
    core: skydive_core::CoreHandle,
    clock: Arc<dyn Clock>,
    adapter: Arc<dyn ModelAdapter>,
) {
    let mut tasks = core.take_tasks().expect("the task outlet is taken once");
    let frames = core.take_frames().expect("the frame outlet is taken once");
    let mut events = core.subscribe_events();
    let connection_id = ConnectionId::new();
    let connection = ConnectionIdentity {
        connection_id,
        role: ConnectionRole::Model,
        model_epoch: ModelEpoch(0),
        peer_pid: Some(std::process::id()),
        peer_uid: None,
    };
    let (adapter_name, model_name) = adapter.describe();
    let capabilities = ModelCapabilities {
        adapter_name,
        model_name,
        ..adapter.capabilities()
    };
    let _ = core
        .model()
        .send(ModelEvent::Capabilities {
            connection: connection.clone(),
            capabilities,
        })
        .await;

    // The model speaks on its own schedule. Its words are queued, so the loop
    // below never waits on the model, and the core never waits on either.
    let (outputs, mut spoken) = mpsc::channel::<Result<ModelOutput, AdapterError>>(64);
    let speaker = {
        let adapter = Arc::clone(&adapter);
        tokio::spawn(async move {
            loop {
                let output = adapter.next_output().await;
                let failed = output.is_err();
                if outputs.send(output).await.is_err() || failed {
                    return;
                }
            }
        })
    };

    let mut newest_sent: Option<FrameId> = None;
    let reason_of =
        |what: &str| format!("the model could not be reached while it was given {what}");
    loop {
        // In this order, deliberately: what the model says is read before it is
        // shown anything more. A proposal must never wait behind a frame, or a
        // model that is slow to take frames would make its own words late
        // (design §4.3). Frames are the one thing here that may be dropped, and
        // the mailbox in front of them drops by policy.
        tokio::select! {
            biased;
            output = spoken.recv() => {
                let Some(output) = output else { break };
                let output = match output {
                    Ok(output) => output,
                    Err(error) => {
                        let _ = core.model().send(ModelEvent::Disconnected { connection_id, reason: error.to_string() }).await;
                        break;
                    }
                };
                let now = ConnectionIdentity { model_epoch: core.gate().model_epoch(), ..connection.clone() };
                let event = match output {
                    ModelOutput::Proposal(proposal) => ModelEvent::Proposal {
                        proposal,
                        connection: now,
                        received_mono_ns: clock.now_mono_ns(),
                        // a model that names no basis is bound to the newest frame it was shown
                        inferred_frame: newest_sent,
                    },
                    ModelOutput::CompletionClaim { summary } => {
                        ModelEvent::CompletionClaim { connection: now, summary, frame_id: newest_sent }
                    }
                };
                if core.model().send(event).await.is_err() {
                    break;
                }
            }
            event = events.recv() => {
                match event {
                    Ok(envelope) => {
                        if let Some(feedback) = Feedback::from_event(&envelope.payload) {
                            if adapter.feedback(&feedback).await.is_err() {
                                let _ = core.model().send(ModelEvent::Disconnected { connection_id, reason: reason_of("feedback") }).await;
                                break;
                            }
                        }
                    }
                    // Slower than the core: what was missed is the core's to keep, not the model's to need.
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            task = tasks.recv() => {
                let Some(task) = task else { break };
                newest_sent = None;
                let view = TaskView {
                    task_id: task.task_id,
                    supersedes_task_id: task.supersedes_task_id,
                    generation: task.generation,
                    model_epoch: task.model_epoch,
                    user_intent: task.user_intent,
                };
                if adapter.task(&view).await.is_err() {
                    let _ = core.model().send(ModelEvent::Disconnected { connection_id, reason: reason_of("a task") }).await;
                    break;
                }
            }
            frame = frames.recv() => {
                let Some(frame) = frame else { break };
                // The frame-age rule, at the last moment before the model (design §5.6): a
                // frame may have waited here while the adapter was busy with the one before.
                let now = clock.now_mono_ns();
                let age_ms = now.saturating_sub(frame.meta.captured_mono_ns) / 1_000_000;
                let admission = admit(&frame.meta, now, config.max_frame_age_ms);
                if let Admission::Drop { .. } = admission {
                    core.telemetry().bump(Counter::FramesStale);
                } else {
                    let delayed = matches!(admission, Admission::SendDelayed { .. });
                    if delayed {
                        core.telemetry().bump(Counter::KeyframesDelayed);
                    }
                    newest_sent = Some(frame.meta.frame_id);
                    let view = FrameView {
                        meta: frame.meta,
                        pixels: Arc::from(frame.pixels.as_ref()),
                        age_ms,
                        delayed,
                    };
                    if adapter.frame(&view).await.is_err() {
                        let _ = core.model().send(ModelEvent::Disconnected { connection_id, reason: reason_of("a frame") }).await;
                        break;
                    }
                }
            }
        }
    }
    speaker.abort();
}

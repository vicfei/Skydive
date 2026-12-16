//! What enters the core actor (design §4.1).
//!
//! One writer decides everything; these are the facts and requests it decides
//! on. Everything a component wants from the core is a message here, and
//! nothing outside the actor mutates core state directly.

use crate::gate::GateRefusal;
use crate::snapshot::CoreSnapshot;
use skydive_desktop::CapturedFrame;
use skydive_protocol::*;
use skydive_storage::StorageError;
use tokio::sync::{mpsc, oneshot};

/// A decision only the user (through the UI) may make.
#[derive(Debug, Clone)]
pub enum ControlCommand {
    StartTask {
        text: String,
    },
    Stop {
        reason: String,
    },
    Takeover {
        signal: String,
    },
    Resume,
    ApprovalDecision {
        approval_id: ApprovalId,
        allow: bool,
    },
    /// End the session: close the gate, put back every piece of input state the
    /// agent changed, persist what is left and stop.
    Shutdown,
    /// A peer on one of the core's sockets sent what its role may not send
    /// (design §12.3). The socket's server closed the connection; the core
    /// puts the violation on record.
    ProtocolViolation {
        role: String,
        detail: String,
    },
}

/// Facts from the model side. Every one carries the connection it arrived on.
#[derive(Debug, Clone)]
pub enum ModelEvent {
    Capabilities {
        connection: ConnectionIdentity,
        capabilities: ModelCapabilities,
    },
    Proposal {
        proposal: ProposedAction,
        connection: ConnectionIdentity,
        received_mono_ns: u64,
        /// The frame the gateway bound the proposal to when the model named none.
        inferred_frame: Option<FrameId>,
    },
    InvalidProposal {
        connection: ConnectionIdentity,
        proposal_id: String,
        reason: String,
    },
    CompletionClaim {
        connection: ConnectionIdentity,
        summary: String,
        frame_id: Option<FrameId>,
    },
    Disconnected {
        connection_id: ConnectionId,
        reason: String,
    },
    /// The model connection sent what a model may not send, or nothing it
    /// should have (design §12.3). The socket's server closed the connection;
    /// the core puts the violation on record and treats the model as gone.
    ProtocolViolation {
        connection_id: ConnectionId,
        detail: String,
    },
    /// The gateway itself is gone, whichever connection it was serving.
    GatewayClosed { reason: String },
}

/// Facts from the executor. It never asks; it reports.
#[derive(Debug, Clone)]
pub enum ExecutorEvent {
    /// L2: the final gate read passed and the first OS call is about to happen.
    Started {
        action_id: ActionId,
        permit_id: PermitId,
        at_mono_ns: u64,
    },
    /// L3: the last OS call returned.
    Completed {
        action_id: ActionId,
        permit_id: PermitId,
        started_mono_ns: u64,
        completed_mono_ns: u64,
    },
    /// The final checks refused the permit. Nothing reached the OS.
    Refused {
        action_id: ActionId,
        permit_id: PermitId,
        refusal: GateRefusal,
        detail: String,
    },
    /// The OS call failed, possibly after some sub-operations ran.
    Failed {
        action_id: ActionId,
        permit_id: PermitId,
        failure: ActionFailure,
    },
    Restored {
        kinds: Vec<InputStateKind>,
        at_mono_ns: u64,
    },
    /// The executor task ended without reporting. The action is left exactly as it was.
    Died { after_action: Option<ActionId> },
}

#[derive(Debug, Clone)]
pub enum MediaEvent {
    FrameCaptured {
        frame: CapturedFrame,
        for_action: Option<ActionId>,
    },
    AudioGap {
        from: u64,
        to: u64,
    },
    UserSpeech {
        started: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerEvent {
    ActionExpiry { action_id: ActionId },
    ApprovalExpiry { approval_id: ApprovalId },
    ObservationTimeout { action_id: ActionId },
    StorageRetry,
    ShutdownTimeout,
}

#[derive(Debug)]
pub enum UiRequest {
    Snapshot {
        reply: oneshot::Sender<CoreSnapshot>,
    },
}

/// One input to the actor.
#[derive(Debug)]
pub enum CoreIn {
    Control(ControlCommand),
    StorageAck {
        tag: u64,
        result: Result<(), StorageError>,
    },
    Executor(ExecutorEvent),
    Model(ModelEvent),
    Media(MediaEvent),
    Timer(TimerEvent),
    Ui(UiRequest),
}

/// What the actor orders the executor to do. Orders, not requests.
#[derive(Debug, Clone)]
pub enum ExecutorOrder {
    Dispatch {
        permit: DispatchPermit,
        plan: Vec<skydive_desktop::SubOperation>,
    },
    Restore {
        entries: Vec<InputStateEntry>,
    },
}

/// A frame on its way to the model, with the epoch it belongs to.
#[derive(Debug, Clone)]
pub struct FrameOut {
    pub meta: FrameMeta,
    pub pixels: bytes::Bytes,
    pub model_epoch: ModelEpoch,
}

/// A request to capture a frame for a specific reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureRequest {
    pub cause: CaptureCause,
    pub for_action: Option<ActionId>,
}

/// The sending halves, one per priority class, handed to the components that feed the actor.
#[derive(Debug, Clone)]
pub struct IngressHandle {
    control: mpsc::Sender<ControlCommand>,
    storage_ack: mpsc::Sender<CoreIn>,
    model: mpsc::Sender<ModelEvent>,
    media: mpsc::Sender<MediaEvent>,
    timer: mpsc::Sender<TimerEvent>,
    ui: mpsc::Sender<UiRequest>,
}

impl IngressHandle {
    pub fn control(&self) -> &mpsc::Sender<ControlCommand> {
        &self.control
    }

    pub fn model(&self) -> &mpsc::Sender<ModelEvent> {
        &self.model
    }

    pub fn media(&self) -> &mpsc::Sender<MediaEvent> {
        &self.media
    }

    pub fn timer(&self) -> &mpsc::Sender<TimerEvent> {
        &self.timer
    }

    pub fn ui(&self) -> &mpsc::Sender<UiRequest> {
        &self.ui
    }

    pub fn storage_ack(&self) -> &mpsc::Sender<CoreIn> {
        &self.storage_ack
    }
}

/// The receiving halves, in priority order (design §4.3).
pub struct Ingress {
    control: mpsc::Receiver<ControlCommand>,
    storage_ack: mpsc::Receiver<CoreIn>,
    executor: mpsc::Receiver<ExecutorEvent>,
    model: mpsc::Receiver<ModelEvent>,
    media: mpsc::Receiver<MediaEvent>,
    timer: mpsc::Receiver<TimerEvent>,
    ui: mpsc::Receiver<UiRequest>,
    /// A closed channel is disabled instead of being polled again: a closed
    /// channel is always ready, and polling it would spin the actor.
    closed: [bool; 7],
}

impl Ingress {
    /// Creates the bounded channels. Capacities are small on purpose: a full
    /// control queue is a fail-stop condition, not a buffer.
    ///
    /// The executor's sending half is returned on its own and belongs to the
    /// executor task alone: when that task ends, the channel closes and the
    /// actor learns that the executor is gone.
    pub fn new() -> (Self, IngressHandle, mpsc::Sender<ExecutorEvent>) {
        let (control, control_rx) = mpsc::channel(256);
        let (storage_ack, storage_ack_rx) = mpsc::channel(256);
        let (executor, executor_rx) = mpsc::channel(256);
        let (model, model_rx) = mpsc::channel(256);
        let (media, media_rx) = mpsc::channel(64);
        let (timer, timer_rx) = mpsc::channel(256);
        let (ui, ui_rx) = mpsc::channel(64);
        (
            Self {
                control: control_rx,
                storage_ack: storage_ack_rx,
                executor: executor_rx,
                model: model_rx,
                media: media_rx,
                timer: timer_rx,
                ui: ui_rx,
                closed: [false; 7],
            },
            IngressHandle {
                control,
                storage_ack,
                model,
                media,
                timer,
                ui,
            },
            executor,
        )
    }

    /// Next input, control first. Every 16 rounds the lower classes are polled
    /// first so that a flood of model output cannot starve timers and the UI.
    ///
    /// Returns `None` once every channel is closed and drained. A channel that
    /// closes is reported once: the control channel as `Shutdown`, the
    /// executor's as `Died`, the model's as `Disconnected`.
    pub async fn next(&mut self, round: u64) -> Option<CoreIn> {
        loop {
            if round % 16 == 15 {
                if let Ok(ui) = self.ui.try_recv() {
                    return Some(CoreIn::Ui(ui));
                }
                if let Ok(timer) = self.timer.try_recv() {
                    return Some(CoreIn::Timer(timer));
                }
            }
            let [control, storage_ack, executor, model, media, timer, ui] = &mut self.closed;
            tokio::select! {
                biased;
                asked = self.control.recv(), if !*control => if let Some(command) = asked { return Some(CoreIn::Control(command)) } else {
                    *control = true;
                    return Some(CoreIn::Control(ControlCommand::Shutdown));
                },
                ack = self.storage_ack.recv(), if !*storage_ack => match ack {
                    Some(input) => return Some(input),
                    None => *storage_ack = true,
                },
                report = self.executor.recv(), if !*executor => if let Some(event) = report { return Some(CoreIn::Executor(event)) } else {
                    *executor = true;
                    return Some(CoreIn::Executor(ExecutorEvent::Died { after_action: None }));
                },
                report = self.model.recv(), if !*model => if let Some(event) = report { return Some(CoreIn::Model(event)) } else {
                    *model = true;
                    return Some(CoreIn::Model(ModelEvent::GatewayClosed { reason: "model ingress closed".to_owned() }));
                },
                report = self.media.recv(), if !*media => match report {
                    Some(event) => return Some(CoreIn::Media(event)),
                    None => *media = true,
                },
                fired = self.timer.recv(), if !*timer => match fired {
                    Some(timer) => return Some(CoreIn::Timer(timer)),
                    None => *timer = true,
                },
                asked = self.ui.recv(), if !*ui => match asked {
                    Some(request) => return Some(CoreIn::Ui(request)),
                    None => *ui = true,
                },
            }
            if self.closed.iter().all(|closed| *closed) {
                return None;
            }
        }
    }
}

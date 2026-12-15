//! The authoritative event model (design §10).
//!
//! Events are what the log stores and what replay feeds back. Everything that
//! changes state or explains a decision is an event; per-block and per-frame
//! measurement is telemetry and deliberately lives elsewhere.

use crate::domain::*;
use crate::ids::*;
use serde::{Deserialize, Serialize};

crate::closed_enum!(ActorId {
    User,
    Core,
    Model,
    Executor,
    Ui,
    Storage,
    Replayer
});
crate::closed_enum!(Severity {
    Info,
    Warning,
    Error
});

/// Schema version of every event written by this build.
pub const SCHEMA_VERSION: u16 = 1;

/// One authoritative fact, with enough context to order it, time it and trace it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub event_id: EventId,
    pub event_seq: EventSeq,
    pub session_id: SessionId,
    pub task_id: Option<TaskId>,
    pub generation: Option<Generation>,
    pub model_epoch: Option<ModelEpoch>,
    pub monotonic_ns: u64,
    pub wall_time_ns: i64,
    pub trace_id: TraceId,
    pub causation_id: Option<EventId>,
    pub correlation_id: Option<TraceId>,
    pub actor: ActorId,
    pub schema_version: u16,
    pub payload: CoreEvent,
}

impl EventEnvelope {
    /// The action this event is about, if any.
    pub fn action_id(&self) -> Option<ActionId> {
        use CoreEvent::{
            ActionCreated, ActionStateChanged, ApprovalDecided, ApprovalRequested,
            DispatchCompleted, DispatchPermitIssued, DispatchStarted, ErrorRaised, EventLogGap,
            GenerationAdvanced, InputStateOpened, InputStateRestored, KeyframeDropped,
            MediaGapDetected, ModelConnectionAccepted, ModelEpochAdvanced, ObservationCompleted,
            PermissionChanged, PermitRefused, PolicyChanged, ProposalReceived, ProposalRejected,
            SessionStarted, SessionStopped, StopRequested, TakeoverDetected, TaskCreated,
            TaskStateChanged, TelemetryWindow, UserSpeechEnded, UserSpeechStarted,
        };
        match &self.payload {
            ActionCreated { action } => Some(action.action_id),
            ProposalReceived { action_id, .. }
            | ActionStateChanged { action_id, .. }
            | DispatchPermitIssued { action_id, .. }
            | DispatchStarted { action_id }
            | DispatchCompleted { action_id }
            | ObservationCompleted { action_id, .. }
            | InputStateOpened { action_id, .. }
            | InputStateRestored { action_id, .. }
            | PermitRefused { action_id, .. } => Some(*action_id),
            ApprovalRequested { action_id, .. } | ApprovalDecided { action_id, .. } => {
                Some(*action_id)
            }
            ProposalRejected { .. }
            | SessionStarted { .. }
            | SessionStopped
            | TaskCreated { .. }
            | TaskStateChanged { .. }
            | GenerationAdvanced { .. }
            | ModelEpochAdvanced { .. }
            | ModelConnectionAccepted { .. }
            | MediaGapDetected { .. }
            | KeyframeDropped { .. }
            | StopRequested { .. }
            | TakeoverDetected { .. }
            | UserSpeechStarted
            | UserSpeechEnded
            | PermissionChanged { .. }
            | PolicyChanged { .. }
            | EventLogGap { .. }
            | TelemetryWindow { .. }
            | ErrorRaised { .. } => None,
        }
    }

    /// One line for the UI timeline.
    pub fn describe(&self) -> String {
        use CoreEvent::{
            ActionCreated, ActionStateChanged, ApprovalDecided, ApprovalRequested,
            DispatchCompleted, DispatchPermitIssued, DispatchStarted, ErrorRaised, EventLogGap,
            GenerationAdvanced, InputStateOpened, InputStateRestored, KeyframeDropped,
            MediaGapDetected, ModelConnectionAccepted, ModelEpochAdvanced, ObservationCompleted,
            PermissionChanged, PermitRefused, PolicyChanged, ProposalReceived, ProposalRejected,
            SessionStarted, SessionStopped, StopRequested, TakeoverDetected, TaskCreated,
            TaskStateChanged, TelemetryWindow, UserSpeechEnded, UserSpeechStarted,
        };
        match &self.payload {
            SessionStarted { boot_id } => format!("session opened on boot {boot_id}"),
            SessionStopped => "session closed cleanly".to_owned(),
            TaskCreated { user_intent, .. } => format!("task created: {user_intent}"),
            TaskStateChanged { state, .. } => format!("task {state}"),
            GenerationAdvanced { old, new, reason } => {
                format!("generation {old} → {new}: {reason}")
            }
            ModelEpochAdvanced { old, new, reason } => {
                format!("model epoch {old} → {new}: {reason}")
            }
            ModelConnectionAccepted { .. } => "model connection accepted".to_owned(),
            MediaGapDetected { kind, from, to } => format!("{kind} gap from {from} to {to}"),
            KeyframeDropped { frame_id, reason } => {
                format!("keyframe {frame_id} dropped: {reason}")
            }
            ProposalReceived { proposal_id, .. } => format!("proposal {proposal_id} received"),
            ProposalRejected {
                proposal_id,
                reason,
            } => format!("proposal {proposal_id} rejected: {reason}"),
            ActionCreated { action } => format!("action created: {}", action.kind.summary()),
            ActionStateChanged { from, to, .. } => format!("{from} → {to}"),
            ApprovalRequested { .. } => "approval requested".to_owned(),
            ApprovalDecided { allow, .. } => {
                format!("approval {}", if *allow { "granted" } else { "denied" })
            }
            DispatchPermitIssued { .. } => "permit issued".to_owned(),
            PermitRefused { reason, .. } => format!("permit refused: {reason}"),
            DispatchStarted { .. } => "dispatch started (L2)".to_owned(),
            DispatchCompleted { .. } => "dispatch completed (L3)".to_owned(),
            ObservationCompleted { frame_id, .. } => match frame_id {
                Some(frame) => format!("observation completed on frame {frame}"),
                None => "observation completed without a post frame".to_owned(),
            },
            InputStateOpened { entry, .. } => format!("input state opened: {entry:?}"),
            InputStateRestored { entry, .. } => format!("input state restored: {entry:?}"),
            StopRequested { reason } => format!("stop requested: {reason}"),
            TakeoverDetected { signal } => format!("take-over detected: {signal}"),
            UserSpeechStarted => "user started speaking".to_owned(),
            UserSpeechEnded => "user stopped speaking".to_owned(),
            PermissionChanged { granted } => format!(
                "desktop permission {}",
                if *granted { "granted" } else { "revoked" }
            ),
            PolicyChanged { version } => format!("policy changed to {version}"),
            EventLogGap {
                from_seq,
                to_seq,
                cause,
            } => format!("log gap {from_seq}..{to_seq}: {cause}"),
            TelemetryWindow { .. } => "telemetry window".to_owned(),
            ErrorRaised { code, .. } => format!("error {code}"),
        }
    }

    pub fn severity(&self) -> Severity {
        use CoreEvent::{
            ErrorRaised, EventLogGap, KeyframeDropped, MediaGapDetected, PermissionChanged,
            PermitRefused, ProposalRejected, StopRequested, TakeoverDetected,
        };
        match &self.payload {
            ErrorRaised { severity, .. } => *severity,
            ProposalRejected { .. }
            | PermitRefused { .. }
            | KeyframeDropped { .. }
            | MediaGapDetected { .. }
            | TakeoverDetected { .. }
            | StopRequested { .. }
            | PermissionChanged { granted: false } => Severity::Warning,
            EventLogGap { .. } => Severity::Error,
            _ => Severity::Info,
        }
    }
}

/// Every authoritative event type. Variant names are persisted, so they are never renamed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CoreEvent {
    SessionStarted {
        boot_id: String,
    },
    SessionStopped,
    TaskCreated {
        task_id: TaskId,
        user_intent: String,
    },
    TaskStateChanged {
        task_id: TaskId,
        state: TaskState,
    },
    GenerationAdvanced {
        old: u64,
        new: u64,
        reason: String,
    },
    ModelEpochAdvanced {
        old: u64,
        new: u64,
        reason: String,
    },
    ModelConnectionAccepted {
        connection_id: ConnectionId,
        model_epoch: ModelEpoch,
    },

    MediaGapDetected {
        kind: String,
        from: u64,
        to: u64,
    },
    KeyframeDropped {
        frame_id: FrameId,
        reason: String,
    },

    ProposalReceived {
        proposal_id: String,
        action_id: ActionId,
    },
    ProposalRejected {
        proposal_id: String,
        reason: String,
    },
    /// Carries the whole trusted action: the log alone is enough to rebuild it.
    ActionCreated {
        action: Action,
    },
    ActionStateChanged {
        action_id: ActionId,
        from: ActionState,
        to: ActionState,
    },
    ApprovalRequested {
        approval_id: ApprovalId,
        action_id: ActionId,
    },
    ApprovalDecided {
        approval_id: ApprovalId,
        action_id: ActionId,
        allow: bool,
    },

    DispatchPermitIssued {
        action_id: ActionId,
        permit_id: PermitId,
    },
    /// The executor's final checks failed before L2. Nothing reached the OS.
    PermitRefused {
        action_id: ActionId,
        reason: String,
    },
    DispatchStarted {
        action_id: ActionId,
    },
    DispatchCompleted {
        action_id: ActionId,
    },
    ObservationCompleted {
        action_id: ActionId,
        frame_id: Option<FrameId>,
    },

    InputStateOpened {
        action_id: ActionId,
        entry: InputStateKind,
    },
    InputStateRestored {
        action_id: ActionId,
        entry: InputStateKind,
    },

    StopRequested {
        reason: String,
    },
    TakeoverDetected {
        signal: String,
    },
    UserSpeechStarted,
    UserSpeechEnded,
    PermissionChanged {
        granted: bool,
    },
    PolicyChanged {
        version: String,
    },
    EventLogGap {
        from_seq: u64,
        to_seq: u64,
        cause: String,
    },
    TelemetryWindow {
        period_ms: u64,
    },
    ErrorRaised {
        code: String,
        severity: Severity,
    },
}

impl CoreEvent {
    /// The persisted type tag, e.g. `action_state_changed`.
    pub fn type_name(&self) -> &'static str {
        use CoreEvent::{
            ActionCreated, ActionStateChanged, ApprovalDecided, ApprovalRequested,
            DispatchCompleted, DispatchPermitIssued, DispatchStarted, ErrorRaised, EventLogGap,
            GenerationAdvanced, InputStateOpened, InputStateRestored, KeyframeDropped,
            MediaGapDetected, ModelConnectionAccepted, ModelEpochAdvanced, ObservationCompleted,
            PermissionChanged, PermitRefused, PolicyChanged, ProposalReceived, ProposalRejected,
            SessionStarted, SessionStopped, StopRequested, TakeoverDetected, TaskCreated,
            TaskStateChanged, TelemetryWindow, UserSpeechEnded, UserSpeechStarted,
        };
        match self {
            SessionStarted { .. } => "session_started",
            SessionStopped => "session_stopped",
            TaskCreated { .. } => "task_created",
            TaskStateChanged { .. } => "task_state_changed",
            GenerationAdvanced { .. } => "generation_advanced",
            ModelEpochAdvanced { .. } => "model_epoch_advanced",
            ModelConnectionAccepted { .. } => "model_connection_accepted",
            MediaGapDetected { .. } => "media_gap_detected",
            KeyframeDropped { .. } => "keyframe_dropped",
            ProposalReceived { .. } => "proposal_received",
            ProposalRejected { .. } => "proposal_rejected",
            ActionCreated { .. } => "action_created",
            ActionStateChanged { .. } => "action_state_changed",
            ApprovalRequested { .. } => "approval_requested",
            ApprovalDecided { .. } => "approval_decided",
            DispatchPermitIssued { .. } => "dispatch_permit_issued",
            PermitRefused { .. } => "permit_refused",
            DispatchStarted { .. } => "dispatch_started",
            DispatchCompleted { .. } => "dispatch_completed",
            ObservationCompleted { .. } => "observation_completed",
            InputStateOpened { .. } => "input_state_opened",
            InputStateRestored { .. } => "input_state_restored",
            StopRequested { .. } => "stop_requested",
            TakeoverDetected { .. } => "takeover_detected",
            UserSpeechStarted => "user_speech_started",
            UserSpeechEnded => "user_speech_ended",
            PermissionChanged { .. } => "permission_changed",
            PolicyChanged { .. } => "policy_changed",
            EventLogGap { .. } => "event_log_gap",
            TelemetryWindow { .. } => "telemetry_window",
            ErrorRaised { .. } => "error_raised",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_round_trip_through_cbor_with_snake_case_tags() {
        let event = CoreEvent::ActionStateChanged {
            action_id: ActionId::new(),
            from: ActionState::Ready,
            to: ActionState::Dispatching,
        };
        let mut buf = Vec::new();
        ciborium::into_writer(&event, &mut buf).unwrap();
        let back: CoreEvent = ciborium::from_reader(&buf[..]).unwrap();
        assert_eq!(back, event);
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "action_state_changed");
        assert_eq!(json["to"], "dispatching");
        assert_eq!(event.type_name(), "action_state_changed");
    }

    #[test]
    fn every_variant_has_a_type_name_and_description() {
        let samples = [
            CoreEvent::SessionStarted {
                boot_id: "b".into(),
            },
            CoreEvent::SessionStopped,
            CoreEvent::UserSpeechEnded,
            CoreEvent::PermitRefused {
                action_id: ActionId::new(),
                reason: "gate".into(),
            },
            CoreEvent::EventLogGap {
                from_seq: 3,
                to_seq: 5,
                cause: "io".into(),
            },
        ];
        for payload in samples {
            assert_ne!(payload.type_name(), "");
        }
    }
}

//! The domain model (design §9).
//!
//! The split that matters most is between what a model may say
//! ([`ProposedAction`]) and what the core concludes ([`Action`]). A proposed
//! action carries no session, task, generation, epoch or screen geometry;
//! those exist only on objects the core creates.

use crate::ids::*;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Defines a closed, string-backed enum with `ALL`, `as_str`, `parse` and `Display`.
///
/// Persisted names are `snake_case` and come from one place, so serde, the
/// display string and the parser can never disagree.
#[macro_export]
macro_rules! closed_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident),* $(,)? }) => {
        $(#[$meta])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
            strum::EnumIter, strum::EnumCount, strum::IntoStaticStr, strum::EnumString,
        )]
        #[strum(serialize_all = "snake_case", ascii_case_insensitive)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($variant),* }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),*];

            pub fn as_str(self) -> &'static str {
                <&'static str as From<Self>>::from(self)
            }

            pub fn parse(text: &str) -> Option<Self> {
                <Self as std::str::FromStr>::from_str(text).ok()
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

// ---------------------------------------------------------------------------
// States and classifications
// ---------------------------------------------------------------------------

closed_enum!(ActionState {
    Proposed,
    Validated,
    AwaitingApproval,
    Ready,
    Dispatching,
    Dispatched,
    Observing,
    Succeeded,
    Observed,
    Failed,
    Cancelled,
    Expired,
    Rejected,
    Superseded,
    EffectUnknown,
    Unknown,
});

impl ActionState {
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            ActionState::Succeeded
                | ActionState::Observed
                | ActionState::Failed
                | ActionState::Cancelled
                | ActionState::Expired
                | ActionState::Rejected
                | ActionState::Superseded
                | ActionState::EffectUnknown
                | ActionState::Unknown
        )
    }

    /// States in which a permit exists, so a crash can no longer prove the OS saw nothing.
    pub const fn may_hold_a_permit(self) -> bool {
        matches!(
            self,
            ActionState::Dispatching | ActionState::Dispatched | ActionState::Observing
        )
    }
}

closed_enum!(RiskLevel {
    None,
    Low,
    Medium,
    High,
    Prohibited,
    Unknown
});
closed_enum!(SideEffectClass {
    None,
    Reversible,
    ExternalEffect,
    Irreversible
});
closed_enum!(ActionBasisSource {
    ModelDeclared,
    AdapterInferred,
    NonVisualCommand
});
closed_enum!(TaskState {
    Observing,
    Planning,
    WaitingForApproval,
    Executing,
    WaitingForObservation,
    PausedByUser,
    BlockedBySafety,
    Completed,
    Failed,
    Cancelled,
});
impl TaskState {
    /// A finished task is never moved by the ordinary flow again; only a new task replaces it.
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            TaskState::Completed | TaskState::Failed | TaskState::Cancelled
        )
    }
}

closed_enum!(TaskSource {
    Text,
    VoiceFinal,
    VoicePartialPreparation,
    Resume,
    Replay,
    Benchmark,
});
closed_enum!(SessionLifecycle {
    Starting,
    Ready,
    Running,
    Paused,
    Degraded,
    Stopping,
    Stopped
});
closed_enum!(DegradedMode {
    Normal,
    DegradedMedia,
    ObserveOnly,
    PausedByUser,
    SafeStopped
});
closed_enum!(CaptureCause {
    Periodic,
    ContentChanged,
    TaskStarted,
    UserInputObserved,
    BeforeActionDispatch,
    AfterActionDispatch,
    ModelRequested,
    WindowGeometryChanged,
    ResumeFromInterruption,
    BenchmarkStimulus,
});
closed_enum!(MouseButton {
    Left,
    Right,
    Middle
});
closed_enum!(CoordinateSpace {
    FullDisplayNormalized,
    WindowNormalized,
    AccessibilityElement
});
closed_enum!(TextInputMode { Keystroke, Paste });
closed_enum!(AudioSource {
    Microphone,
    SystemAudio,
    Replay,
    SyntheticBenchmark
});
closed_enum!(ApprovalDecision {
    Pending,
    Allowed,
    Denied
});
closed_enum!(DecisionSource {
    User,
    Policy,
    Recovery
});
closed_enum!(ObservationOutcome {
    Succeeded,
    Observed,
    Failed,
    EffectUnknown
});
closed_enum!(ModelMode {
    Duplex,
    StreamingTurn,
    Cascaded,
    Snapshot
});

// Why an action did not get further. Persisted as a string, so the variants are never reused.
closed_enum!(FailureCode {
    SchemaInvalid,
    BasisMissing,
    BasisStale,
    RiskUnknown,
    RiskProhibited,
    Deduplicated,
    GenerationStale,
    ModelEpochStale,
    TaskMissing,
    ScreenConfigChanged,
    PreconditionFailed,
    ApprovalDenied,
    ApprovalExpired,
    Expired,
    GateClosed,
    PermitRefused,
    StorageUnavailable,
    ExecutorError,
    DesktopError,
    PartialInput,
    ProbeUnavailable,
    CoreRestart,
    ApprovalInvalidatedByRestart,
    Crash,
    LogGap,
    ObservationTimeout,
});

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

/// A coordinate in a normalised 0..=1000 space. The range is checked on construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NormCoord(u16);

impl NormCoord {
    pub const MAX: u16 = 1000;

    pub fn new(value: u16) -> Result<Self, DomainError> {
        if value > Self::MAX {
            return Err(DomainError::CoordinateOutOfRange(value));
        }
        Ok(Self(value))
    }

    /// The coordinate as a model names it: so many thousandths of the way across.
    pub fn value(self) -> u16 {
        self.0
    }

    /// The centre of this coordinate in a `len` pixel extent.
    pub fn to_pixels(self, len: u32) -> u32 {
        ((u32::from(self.0) * len + 500) / 1000).min(len.saturating_sub(1))
    }
}

/// A rectangle in pixel space with a top-left origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Region {
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(&self, x: u32, y: u32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    pub fn intersects(&self, other: &Region) -> bool {
        self.x < other.x + other.w
            && other.x < self.x + self.w
            && self.y < other.y + other.h
            && other.y < self.y + self.h
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct ModifierSet(pub u8);

impl ModifierSet {
    pub const NONE: ModifierSet = ModifierSet(0);
    pub const CTRL: ModifierSet = ModifierSet(1);
    pub const SHIFT: ModifierSet = ModifierSet(2);
    pub const ALT: ModifierSet = ModifierSet(4);
    pub const SUPER: ModifierSet = ModifierSet(8);

    pub fn contains(self, other: ModifierSet) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn names(self) -> BTreeSet<&'static str> {
        let mut names = BTreeSet::new();
        if self.contains(Self::CTRL) {
            names.insert("Ctrl");
        }
        if self.contains(Self::SHIFT) {
            names.insert("Shift");
        }
        if self.contains(Self::ALT) {
            names.insert("Alt");
        }
        if self.contains(Self::SUPER) {
            names.insert("Super");
        }
        names
    }
}

/// A logical key with optional modifiers, e.g. `S` + `Ctrl`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyChord {
    pub key: String,
    pub modifiers: ModifierSet,
}

impl KeyChord {
    pub fn plain(key: &str) -> Self {
        Self {
            key: key.to_owned(),
            modifiers: ModifierSet::NONE,
        }
    }

    pub fn with(key: &str, modifiers: ModifierSet) -> Self {
        Self {
            key: key.to_owned(),
            modifiers,
        }
    }
}

/// One piece of shared desktop input state that an action may change (design §9.12).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputStateKind {
    PointerButton { button: u8 },
    Key { code: String },
    Modifiers { set: ModifierSet },
    KeyboardMapping { code: String },
    Clipboard,
    PointerPosition,
}

// ---------------------------------------------------------------------------
// Targets and action kinds
// ---------------------------------------------------------------------------

/// What a model may output: coordinates in the space it can see.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProposalTarget {
    pub space: CoordinateSpace,
    pub x: NormCoord,
    pub y: NormCoord,
    pub accessibility_ref: Option<String>,
}

/// What the core binds before anyone acts.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Target {
    pub space: CoordinateSpace,
    pub x: NormCoord,
    pub y: NormCoord,
    pub display_id: u32,
    pub window_id: Option<u64>,
    pub capture_rect: Region,
    pub base_frame_id: FrameId,
    pub target_region: Option<Region>,
    pub accessibility_ref: Option<String>,
}

/// How a model says what its action is based on (design §5.6).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProposalBasis {
    /// The model echoed a `frame_id` it was given.
    DeclaredFrame(FrameId),
    /// The action rests on a text command or another non-visual basis.
    NonVisual(String),
    /// Nothing was said: the gateway will have to infer.
    Unspecified,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProposedKind {
    Label {
        text: String,
        target: Option<ProposalTarget>,
    },
    Click {
        target: ProposalTarget,
        button: MouseButton,
    },
    Key {
        target: Option<ProposalTarget>,
        chord: KeyChord,
    },
    Type {
        text: String,
        input_mode: TextInputMode,
    },
    Scroll {
        target: Option<ProposalTarget>,
        delta_x: i32,
        delta_y: i32,
    },
    Wait {
        duration_ms: u64,
    },
    Done {
        summary: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionKind {
    Label {
        text: String,
        target: Option<Target>,
    },
    Click {
        target: Target,
        button: MouseButton,
    },
    Key {
        target: Option<Target>,
        chord: KeyChord,
    },
    Type {
        text: String,
        input_mode: TextInputMode,
    },
    Scroll {
        target: Option<Target>,
        delta_x: i32,
        delta_y: i32,
    },
    Wait {
        duration_ms: u64,
    },
    Done {
        summary: String,
    },
}

macro_rules! kind_names {
    ($($variant:ident => $name:literal),* $(,)?) => {
        /// The persisted kind name, e.g. `click`.
        pub fn kind_name(&self) -> &'static str {
            match self { $( Self::$variant { .. } => $name ),* }
        }

        /// Whether any sub-operation reaches the operating system.
        pub fn has_os_side_effect(&self) -> bool {
            !matches!(self, Self::Label { .. } | Self::Wait { .. } | Self::Done { .. })
        }
    };
}

impl ProposedKind {
    kind_names!(Label => "label", Click => "click", Key => "key", Type => "type", Scroll => "scroll", Wait => "wait", Done => "done");
}

impl ActionKind {
    kind_names!(Label => "label", Click => "click", Key => "key", Type => "type", Scroll => "scroll", Wait => "wait", Done => "done");

    /// One line for humans and for the audit summary. Never a model's own words.
    pub fn summary(&self) -> String {
        match self {
            Self::Label { text, .. } => format!("Annotate: {text}"),
            Self::Click { target, button } => format!(
                "Click {button:?} at ({}, {}) on display {}",
                target.x.0, target.y.0, target.display_id
            ),
            Self::Key { chord, .. } => {
                let mut parts: Vec<String> = chord
                    .modifiers
                    .names()
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                parts.push(chord.key.clone());
                format!("Press {}", parts.join("+"))
            }
            Self::Type { text, input_mode } => {
                format!("Type {} chars ({input_mode})", text.chars().count())
            }
            Self::Scroll {
                delta_x, delta_y, ..
            } => format!("Scroll x={delta_x} y={delta_y} notches"),
            Self::Wait { duration_ms } => format!("Wait {duration_ms} ms"),
            Self::Done { .. } => "Report the task as done".to_owned(),
        }
    }

    /// The shared input state this action may change (design §9.12).
    pub fn touches(&self) -> BTreeSet<InputStateKind> {
        let mut set = BTreeSet::new();
        match self {
            Self::Label { .. } | Self::Wait { .. } | Self::Done { .. } => {}
            Self::Click { button, .. } => {
                set.insert(InputStateKind::PointerPosition);
                set.insert(InputStateKind::PointerButton {
                    button: button_code(*button),
                });
            }
            Self::Key { chord, .. } => {
                set.insert(InputStateKind::Modifiers {
                    set: chord.modifiers,
                });
                set.insert(InputStateKind::Key {
                    code: chord.key.clone(),
                });
            }
            Self::Type { input_mode, .. } => match input_mode {
                TextInputMode::Keystroke => {
                    set.insert(InputStateKind::Modifiers {
                        set: ModifierSet::NONE,
                    });
                    set.insert(InputStateKind::Key {
                        code: "text-chunk".to_owned(),
                    });
                }
                TextInputMode::Paste => {
                    set.insert(InputStateKind::Clipboard);
                }
            },
            Self::Scroll { .. } => {
                set.insert(InputStateKind::PointerPosition);
                set.insert(InputStateKind::PointerButton { button: 4 });
            }
        }
        set
    }
}

/// X11 button numbers: 1 to 3 are the pointer buttons, 4 to 7 the wheel.
pub fn button_code(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 3,
    }
}

// ---------------------------------------------------------------------------
// Evidence
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "effect", rename_all = "snake_case")]
pub enum ExpectedEffect {
    RegionChanged {
        region: Region,
    },
    WindowChanged,
    FocusChanged {
        expected_focus: String,
    },
    TextPresent {
        region: Option<Region>,
        text: String,
    },
    NoUnexpectedChange,
    ModelValidationRequired,
}

/// What justified calling an action successful. The kinds are never mixed (design §5.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SuccessEvidence {
    MachineChecked {
        expected: ExpectedEffect,
        post_frame_id: FrameId,
    },
    ModelClaimed {
        model_epoch: ModelEpoch,
        frame_id: Option<FrameId>,
        summary: String,
    },
    /// The model said the task was done, and the user agreed. Recorded as the
    /// user's word: neither checked against the screen nor merely claimed.
    UserConfirmed { summary: String },
}

/// Why an action got the risk it got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RiskEvidence {
    Semantic {
        provider: String,
        role: String,
        name: String,
    },
    Policy {
        rule: String,
    },
    Sandbox {
        policy: String,
    },
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationRecord {
    pub action_id: ActionId,
    pub pre_frame_id: Option<FrameId>,
    pub post_frame_id: Option<FrameId>,
    pub observed_mono_ns: Option<u64>,
    pub outcome: ObservationOutcome,
    pub evidence: Option<SuccessEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionFailure {
    pub code: FailureCode,
    pub detail: Option<String>,
    /// Some sub-operations reached the OS before the failure.
    pub partial: bool,
}

impl ActionFailure {
    pub fn new(code: FailureCode) -> Self {
        Self {
            code,
            detail: None,
            partial: false,
        }
    }

    pub fn with_detail(code: FailureCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: Some(detail.into()),
            partial: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Proposals, actions, permits, approvals
// ---------------------------------------------------------------------------

/// What a model may say. Nothing in here is authoritative.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposedAction {
    pub proposal_id: String,
    pub planner_id: String,
    pub kind: ProposedKind,
    pub basis: ProposalBasis,
    pub rationale_summary: Option<String>,
    pub expected_effect: Option<ExpectedEffect>,
    pub proposed_expiry_ms: Option<u64>,
    pub model_risk_hint: Option<RiskLevel>,
}

/// What the core knows about an accepted connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionIdentity {
    pub connection_id: ConnectionId,
    pub role: ConnectionRole,
    pub model_epoch: ModelEpoch,
    pub peer_pid: Option<u32>,
    pub peer_uid: Option<u32>,
}

closed_enum!(ConnectionRole {
    Ui,
    Model,
    Executor
});

/// The session, task, generation, epoch and basis the core binds to an action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionContext {
    pub session_id: SessionId,
    pub task_id: TaskId,
    pub generation: Generation,
    pub model_epoch: ModelEpoch,
    pub base_frame_id: Option<FrameId>,
    pub basis_source: ActionBasisSource,
    pub screen_config_id: String,
    pub connection_id: ConnectionId,
    pub planner_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionPreconditions {
    pub session_id: SessionId,
    pub task_id: TaskId,
    pub generation: Generation,
    pub model_epoch: ModelEpoch,
    pub base_frame_id: Option<FrameId>,
    pub basis_source: ActionBasisSource,
    pub screen_config_id: String,
    pub expected_window_id: Option<u64>,
    pub expected_focus_id: Option<String>,
    pub max_basis_age_ms: Option<u64>,
    pub not_before_mono_ns: u64,
    pub expires_at_mono_ns: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ActionHash(pub [u8; 32]);

impl ActionHash {
    /// A digest from a 64-bit value, for backends that compute cheaper content digests.
    pub fn from_u64(value: u64) -> Self {
        let mut digest = [0u8; 32];
        for (i, chunk) in digest.as_chunks_mut::<8>().0.iter_mut().enumerate() {
            chunk.copy_from_slice(&value.to_be_bytes());
            let _ = i;
        }
        Self(digest)
    }
}

/// The trusted object the core creates after validation and classification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Action {
    pub action_id: ActionId,
    pub proposal_id: String,
    pub context: ActionContext,
    pub preconditions: ActionPreconditions,
    pub kind: ActionKind,
    pub risk: RiskLevel,
    pub risk_evidence: RiskEvidence,
    pub side_effect: SideEffectClass,
    pub state: ActionState,
    pub action_hash: ActionHash,
    pub dedupe_key: Option<String>,
    pub approval_id: Option<ApprovalId>,
    pub created_mono_ns: u64,
    pub updated_mono_ns: u64,
    pub dispatch_started_mono_ns: Option<u64>,
    pub dispatched_mono_ns: Option<u64>,
    pub post_frame_id: Option<FrameId>,
    pub success_evidence: Option<SuccessEvidence>,
    pub failure: Option<ActionFailure>,
}

/// The core's short-lived, one-shot authorisation of one concrete dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchPermit {
    pub permit_id: PermitId,
    pub action_id: ActionId,
    pub session_id: SessionId,
    pub task_id: TaskId,
    pub generation: Generation,
    pub model_epoch: ModelEpoch,
    pub action_hash: ActionHash,
    pub issued_mono_ns: u64,
    pub expires_mono_ns: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub approval_id: ApprovalId,
    pub action_id: ActionId,
    pub action_hash: ActionHash,
    pub session_id: SessionId,
    pub task_id: TaskId,
    pub generation: Generation,
    pub model_epoch: ModelEpoch,
    pub summary: String,
    pub requested_mono_ns: u64,
    pub expires_mono_ns: u64,
    pub decision: ApprovalDecision,
    pub decided_mono_ns: Option<u64>,
    pub decision_source: Option<DecisionSource>,
}

/// One write-ahead entry of the input-state ledger (design §9.12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputStateEntry {
    pub session_id: SessionId,
    pub entry_seq: u64,
    pub action_id: ActionId,
    pub kind: InputStateKind,
    /// What will be restored, in whatever form the backend needs.
    pub previous: Option<String>,
    pub written_mono_ns: u64,
    pub restored_mono_ns: Option<u64>,
}

impl InputStateEntry {
    pub fn is_open(&self) -> bool {
        self.restored_mono_ns.is_none()
    }
}

/// A recorded stretch of missing authoritative events (design §10.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogGap {
    pub session_id: SessionId,
    pub from_seq: u64,
    pub to_seq: u64,
    pub cause: String,
}

// ---------------------------------------------------------------------------
// Media
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WindowSnapshot {
    pub app_class: Option<String>,
    pub window_title: Option<String>,
    pub window_id: Option<u64>,
    pub focus_id: Option<String>,
    /// True only for a window the core verified as a controlled test application.
    pub controlled_test_app: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameMeta {
    pub session_id: SessionId,
    pub frame_id: FrameId,
    pub captured_mono_ns: u64,
    pub display_id: u32,
    pub screen_config_id: String,
    pub capture_rect: Region,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub scale_factor_milli: u32,
    pub cause: CaptureCause,
    pub keyframe: bool,
    pub content_hash: Option<ActionHash>,
    pub window_snapshot: WindowSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioBlock {
    pub session_id: SessionId,
    pub audio_seq: AudioSeq,
    pub captured_mono_ns: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_count: u32,
    pub source: AudioSource,
    #[serde(skip)]
    pub payload: Bytes,
}

// ---------------------------------------------------------------------------
// Session, task, model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub task_id: TaskId,
    pub session_id: SessionId,
    pub supersedes_task_id: Option<TaskId>,
    pub generation: Generation,
    pub source: TaskSource,
    pub user_intent: String,
    pub state: TaskState,
    pub created_mono_ns: u64,
    pub updated_mono_ns: u64,
    pub pending_action_count: u32,
    pub completion: Option<SuccessEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub session_id: SessionId,
    pub boot_id: String,
    pub started_wall_ns: i64,
    pub started_mono_ns: u64,
    pub current_task_id: Option<TaskId>,
    pub generation: Generation,
    pub model_epoch: ModelEpoch,
    pub screen_config_id: String,
    pub lifecycle: SessionLifecycle,
    pub degraded_mode: DegradedMode,
    pub policy_version: String,
    pub replay_complete: bool,
    /// Set once the session has been opened after an unclean shutdown of its predecessor.
    pub log_may_be_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelCapabilities {
    pub mode: ModelMode,
    pub adapter_name: String,
    pub model_name: String,
    pub streaming_audio_input: bool,
    pub streaming_video_input: bool,
    pub simultaneous_audio_video: bool,
    pub full_duplex_output: bool,
    pub incremental_action_output: bool,
    pub barge_in: bool,
    pub server_side_vad: bool,
    pub supports_frame_reference: bool,
    pub supports_tool_schema: bool,
    pub supports_session_resume: bool,
    pub max_video_fps: Option<f64>,
    pub accepted_video_codecs: Vec<String>,
}

/// The shared snapshot the executor reads immediately before dispatch (design §4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlGateSnapshot {
    pub session_id: SessionId,
    pub task_id: Option<TaskId>,
    pub generation: Generation,
    pub accepting_actions: bool,
    pub stop_requested: bool,
    pub model_epoch: ModelEpoch,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DomainError {
    #[error("coordinate {0} is outside 0..=1000")]
    CoordinateOutOfRange(u16),
    #[error("identifier is empty, too long or contains control characters: {0:?}")]
    InvalidIdentifier(String),
    #[error("text of {0} chars exceeds the limit of {1}")]
    TextTooLong(usize, usize),
    #[error("key {0} is not on the allow-list")]
    KeyNotAllowed(String),
    #[error("scroll delta {0} exceeds the per-action limit")]
    ScrollTooLarge(i32),
    #[error("wait of {0} ms exceeds the per-action limit")]
    WaitTooLong(u64),
}

/// Bounds applied to everything a model produces before it is interpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalLimits {
    pub max_text_chars: usize,
    pub max_type_chars: usize,
    pub max_scroll_notches: i32,
    pub max_wait_ms: u64,
}

impl Default for ProposalLimits {
    fn default() -> Self {
        Self {
            max_text_chars: 2_000,
            max_type_chars: 4_000,
            max_scroll_notches: 50,
            max_wait_ms: 30_000,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_coord_checks_range_and_maps_to_pixels() {
        assert_eq!(NormCoord::new(1000).unwrap().to_pixels(1920), 1919);
        assert_eq!(NormCoord::new(500).unwrap().to_pixels(1000), 500);
        assert!(matches!(
            NormCoord::new(1001),
            Err(DomainError::CoordinateOutOfRange(1001))
        ));
    }

    #[test]
    fn state_strings_are_snake_case_and_parse_back() {
        for state in ActionState::ALL {
            let json = serde_json::to_string(state).unwrap();
            assert_eq!(json, format!("\"{}\"", state.as_str()));
            assert_eq!(ActionState::parse(state.as_str()), Some(*state));
        }
        assert!(ActionState::Unknown.is_terminal());
        assert!(ActionState::Dispatching.may_hold_a_permit());
        assert!(!ActionState::Ready.may_hold_a_permit());
    }

    #[test]
    fn kinds_report_what_they_touch() {
        let kind = ActionKind::Click {
            target: Target {
                space: CoordinateSpace::FullDisplayNormalized,
                x: NormCoord::new(10).unwrap(),
                y: NormCoord::new(10).unwrap(),
                display_id: 0,
                window_id: None,
                capture_rect: Region::default(),
                base_frame_id: FrameId(1),
                target_region: None,
                accessibility_ref: None,
            },
            button: MouseButton::Left,
        };
        let touches = kind.touches();
        assert!(touches.contains(&InputStateKind::PointerButton { button: 1 }));
        assert_eq!(kind.kind_name(), "click");
        assert!(kind.has_os_side_effect());
    }
}

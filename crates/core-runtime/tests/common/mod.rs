//! Shared pieces of the core's integration tests: a virtual desktop with taps
//! a test can close, a scripted model driving the real inlets, and a way of
//! waiting on the core while its clock is paused.
//!
//! Nothing here bypasses the core. Every proposal goes in through the model
//! inlet, every Stop through the control inlet, and every assertion is made on
//! what the desktop received or what the log says.

#![allow(dead_code)]

use skydive_action::{ControlInfo, StaticProbe};
use skydive_core::{Core, CoreHandle, CoreSnapshot, FrameOut, ModelEvent, StorageChoice};
use skydive_desktop::{
    CapturedFrame, DesktopBackend, DesktopError, DispatchReceipt, DispatchRecord, RestoreReceipt,
    VirtualDesktop,
};
use skydive_media::MailboxReceiver;
use skydive_protocol::*;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

pub const WIDTH: u32 = 320;
pub const HEIGHT: u32 = 200;
/// The centre of the left widget, in pixels.
pub const LAMP: (u32, u32) = (80, 80);
/// The centre of the right widget. Its name contains "Send", which makes it high risk.
pub const SEND: (u32, u32) = (240, 80);
/// The region of the left widget.
pub const LAMP_REGION: Region = Region::new(40, 60, 80, 40);

/// How long a wait may take on the wall clock. A stalled storage thread sleeps
/// in real time, which a paused clock cannot shorten.
const REAL_DEADLINE: Duration = Duration::from_secs(30);
/// The most virtual time a single wait burns through before it only yields.
const VIRTUAL_BUDGET: Duration = Duration::from_secs(120);

static PROPOSALS: AtomicUsize = AtomicUsize::new(0);

/// What a test holds back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    /// Every capture waits.
    Captures,
    /// Every sub-operation waits before it reaches the desktop.
    Dispatches,
}

/// The virtual desktop behind taps. Whatever is held waits until it is released.
pub struct TappedDesktop {
    pub inner: Arc<VirtualDesktop>,
    clock: Arc<dyn Clock>,
    held: [AtomicBool; 2],
    published: watch::Sender<bool>,
    uncontrolled_window: AtomicBool,
    focus_moved: AtomicBool,
    capture_lag_ms: AtomicU64,
}

impl TappedDesktop {
    pub fn new(clock: Arc<dyn Clock>) -> Arc<Self> {
        let (published, _) = watch::channel(false);
        let clock: Arc<dyn Clock> = clock;
        Arc::new(Self {
            inner: Arc::new(VirtualDesktop::new(SessionId::new(), clock.clone())),
            clock,
            held: [AtomicBool::new(false), AtomicBool::new(false)],
            published,
            uncontrolled_window: AtomicBool::new(false),
            focus_moved: AtomicBool::new(false),
            capture_lag_ms: AtomicU64::new(0),
        })
    }

    pub fn hold(&self, what: Hold) {
        self.flag(what).store(true, Ordering::SeqCst);
        // published after the flag is set, so a reader that saw the flag also sees this as a change
        self.published.send_replace(true);
    }

    pub fn release(&self) {
        for flag in &self.held {
            flag.store(false, Ordering::SeqCst);
        }
        self.published.send_replace(false);
    }

    /// Makes every later frame report a window that is not a controlled test application.
    pub fn mark_uncontrolled(&self) {
        self.uncontrolled_window.store(true, Ordering::SeqCst);
    }

    /// Makes every later frame report that something else has keyboard focus.
    pub fn move_focus(&self) {
        self.focus_moved.store(true, Ordering::SeqCst);
    }

    /// Makes every later capture take `ms` of virtual time, as a slow capture or
    /// a slow encoder would. The frame is still stamped with when it began.
    pub fn lag_capture(&self, ms: u64) {
        self.capture_lag_ms.store(ms, Ordering::SeqCst);
    }

    fn flag(&self, what: Hold) -> &AtomicBool {
        &self.held[usize::from(what == Hold::Dispatches)]
    }

    async fn wait_while_held(&self, what: Hold) {
        // subscribed before the flag is read, so a release that lands in between is still seen
        let mut published = self.published.subscribe();
        while self.flag(what).load(Ordering::SeqCst) {
            if published.changed().await.is_err() {
                return;
            }
        }
    }
}

#[async_trait::async_trait]
impl DesktopBackend for TappedDesktop {
    fn name(&self) -> &'static str {
        "virtual, with taps"
    }

    async fn capture(&self, cause: CaptureCause) -> Result<CapturedFrame, DesktopError> {
        self.wait_while_held(Hold::Captures).await;
        let began_mono_ns = self.clock.now_mono_ns();
        let lag_ms = self.capture_lag_ms.load(Ordering::SeqCst);
        if lag_ms > 0 {
            tokio::time::sleep(Duration::from_millis(lag_ms)).await;
        }
        let mut frame = self.inner.capture(cause).await?;
        // capture time is when the capture began, on the capture thread, never when it ended
        frame.meta.captured_mono_ns = began_mono_ns;
        if self.uncontrolled_window.load(Ordering::SeqCst) {
            frame.meta.window_snapshot.controlled_test_app = false;
            frame.meta.window_snapshot.app_class = Some("some-unknown-app".to_owned());
        }
        if self.focus_moved.load(Ordering::SeqCst) {
            frame.meta.window_snapshot.focus_id = Some("some-other-control".to_owned());
        }
        Ok(frame)
    }

    async fn dispatch(
        &self,
        permit: &DispatchPermit,
        op: &skydive_desktop::ExecutableCommand,
    ) -> Result<DispatchReceipt, DesktopError> {
        self.wait_while_held(Hold::Dispatches).await;
        self.inner.dispatch(permit, op).await
    }

    async fn restore_input_state(
        &self,
        entries: &[InputStateEntry],
    ) -> Result<RestoreReceipt, DesktopError> {
        self.inner.restore_input_state(entries).await
    }
}

/// The semantic probe for the virtual desktop's two widgets.
pub fn probe() -> Arc<StaticProbe> {
    let control = |name: &str| ControlInfo {
        role: "push_button".to_owned(),
        name: name.to_owned(),
        states: vec!["off".to_owned(), "on".to_owned()],
        secure_input: false,
    };
    Arc::new(StaticProbe {
        provider: "virtual-accessibility",
        controls: vec![
            (Region::new(40, 60, 80, 40), control("Toggle lamp")),
            (Region::new(200, 60, 80, 40), control("Send report")),
        ],
        // nothing says what has focus, so text and keys stay without evidence here
        focus: vec![],
    })
}

/// The same probe, plus what has keyboard focus in the virtual desktop: an
/// entry called Message, or a secure one if `secure` is set.
pub fn focus_probe(secure: bool) -> Arc<StaticProbe> {
    Arc::new(StaticProbe {
        provider: "virtual-accessibility",
        controls: vec![
            (
                Region::new(40, 60, 80, 40),
                control_info("push_button", "Toggle lamp", false),
            ),
            (
                Region::new(200, 60, 80, 40),
                control_info("push_button", "Send report", false),
            ),
        ],
        focus: vec![(
            "test-app-main".to_owned(),
            control_info("entry", "Message", secure),
        )],
    })
}

fn control_info(role: &str, name: &str, secure_input: bool) -> ControlInfo {
    ControlInfo {
        role: role.to_owned(),
        name: name.to_owned(),
        states: vec![],
        secure_input,
    }
}

pub fn capabilities() -> ModelCapabilities {
    ModelCapabilities {
        mode: ModelMode::Duplex,
        adapter_name: "scripted".to_owned(),
        model_name: "scripted-1".to_owned(),
        streaming_audio_input: true,
        streaming_video_input: true,
        simultaneous_audio_video: true,
        full_duplex_output: true,
        incremental_action_output: true,
        barge_in: true,
        server_side_vad: true,
        supports_frame_reference: true,
        supports_tool_schema: true,
        supports_session_resume: false,
        max_video_fps: Some(10.0),
        accepted_video_codecs: vec!["rgba8".to_owned()],
    }
}

/// A pixel of the virtual desktop, as a model names it.
pub fn at((x, y): (u32, u32)) -> ProposalTarget {
    ProposalTarget {
        space: CoordinateSpace::FullDisplayNormalized,
        x: NormCoord::new(u16::try_from(x * 1000 / WIDTH).unwrap()).unwrap(),
        y: NormCoord::new(u16::try_from(y * 1000 / HEIGHT).unwrap()).unwrap(),
        accessibility_ref: None,
    }
}

/// A left click on a point, expected to change the 40×40 box around it.
pub fn click(point: (u32, u32)) -> (ProposedKind, ExpectedEffect) {
    let (x, y) = point;
    (
        ProposedKind::Click {
            target: at(point),
            button: MouseButton::Left,
        },
        ExpectedEffect::RegionChanged {
            region: Region::new(x.saturating_sub(20), y.saturating_sub(20), 40, 40),
        },
    )
}

/// The type names of the payloads, in order.
pub fn names(events: &[EventEnvelope]) -> Vec<&'static str> {
    events
        .iter()
        .map(|event| event.payload.type_name())
        .collect()
}

/// The index of the first event whose payload has this type name.
pub fn first(events: &[EventEnvelope], type_name: &str) -> usize {
    events
        .iter()
        .position(|event| event.payload.type_name() == type_name)
        .unwrap_or_else(|| panic!("no {type_name} in the log"))
}

/// Every state walk in the log is one the state machine allows, and no action
/// is created twice.
pub fn assert_walks_are_legal(events: &[EventEnvelope]) {
    let mut states: std::collections::HashMap<ActionId, ActionState> =
        std::collections::HashMap::new();
    for event in events {
        match &event.payload {
            CoreEvent::ActionCreated { action } => {
                assert_eq!(action.state, ActionState::Proposed);
                assert!(
                    states
                        .insert(action.action_id, ActionState::Proposed)
                        .is_none(),
                    "action {} is created twice",
                    action.action_id
                );
            }
            CoreEvent::ActionStateChanged {
                action_id,
                from,
                to,
                ..
            } => {
                assert_eq!(
                    states.get(action_id),
                    Some(from),
                    "action {action_id} was not in {from} before moving to {to}"
                );
                assert!(
                    skydive_action::TABLE
                        .iter()
                        .any(|(table_from, _, table_to)| table_from == from && table_to == to),
                    "the state table has no edge {from} -> {to}"
                );
                states.insert(*action_id, *to);
            }
            _ => {}
        }
    }
}

/// A core with its model connected and its outlets taken.
pub struct Harness {
    pub core: CoreHandle,
    pub desktop: Arc<VirtualDesktop>,
    pub tapped: Arc<TappedDesktop>,
    pub clock: Arc<VirtualClock>,
    frames: MailboxReceiver<FrameOut>,
    pub connection: ConnectionIdentity,
}

impl Harness {
    /// A fresh core: in-memory log, the scripted model connected.
    pub async fn start(clock: Arc<VirtualClock>) -> Harness {
        let tapped = TappedDesktop::new(clock.clone());
        Harness::launch(
            Core::new(clock.clone())
                .desktop(tapped.clone())
                .probe(probe()),
            tapped,
            clock,
        )
        .await
    }

    pub async fn launch(
        core: Core,
        tapped: Arc<TappedDesktop>,
        clock: Arc<VirtualClock>,
    ) -> Harness {
        let core = core.start().expect("the core starts");
        let frames = core.take_frames().expect("the frame outlet is taken once");
        let _tasks = core.take_tasks();
        let mut harness = Harness {
            core,
            desktop: tapped.inner.clone(),
            tapped,
            clock,
            frames,
            connection: Self::connection(ModelEpoch(0)),
        };
        harness.connect().await;
        harness
    }

    fn connection(model_epoch: ModelEpoch) -> ConnectionIdentity {
        ConnectionIdentity {
            connection_id: ConnectionId::new(),
            role: ConnectionRole::Model,
            model_epoch,
            peer_pid: Some(4242),
            peer_uid: Some(1000),
        }
    }

    /// The model connects and is accepted; its connection carries the epoch the core assigned.
    pub async fn connect(&mut self) {
        let connection = Self::connection(ModelEpoch(0));
        self.core
            .model()
            .send(ModelEvent::Capabilities {
                connection: connection.clone(),
                capabilities: capabilities(),
            })
            .await
            .expect("the core is listening");
        self.until(|snapshot| snapshot.model.connected).await;
        self.connection = ConnectionIdentity {
            model_epoch: self.core.gate().model_epoch(),
            ..connection
        };
    }

    /// The model's connection goes away.
    pub async fn disconnect(&mut self, reason: &str) {
        let connection_id = self.connection.connection_id;
        self.core
            .model()
            .send(ModelEvent::Disconnected {
                connection_id,
                reason: reason.to_owned(),
            })
            .await
            .expect("the core is listening");
        self.until(|snapshot| !snapshot.model.connected).await;
    }

    /// Takes every frame the model has not read yet, oldest first.
    pub fn take_all_frames(&mut self) -> Vec<FrameOut> {
        let mut frames = Vec::new();
        while let Some(frame) = self.frames.try_recv() {
            frames.push(frame);
        }
        frames
    }

    /// Takes every frame the model has not read yet, returning the newest.
    pub fn take_queued_frames(&mut self) -> Option<FrameOut> {
        self.take_all_frames().pop()
    }

    /// How many frames are waiting for the model.
    pub fn queued_frames(&self) -> usize {
        self.frames.len()
    }

    /// The newest frame on its way to the model, waiting for one if none is queued.
    pub async fn newest_frame(&mut self) -> FrameOut {
        let deadline = Instant::now() + REAL_DEADLINE;
        let mut spent = Duration::ZERO;
        loop {
            if let Some(frame) = self.take_queued_frames() {
                return frame;
            }
            assert!(
                Instant::now() < deadline,
                "the core never sent a frame to the model"
            );
            tokio::task::yield_now().await;
            if spent < VIRTUAL_BUDGET {
                tokio::time::advance(Duration::from_millis(1)).await;
                spent += Duration::from_millis(1);
            }
        }
    }

    /// Starts a task and returns the keyframe the model first sees.
    pub async fn start_task(&mut self, text: &str) -> FrameOut {
        self.take_queued_frames();
        self.core.start_task(text).await;
        let frame = self.newest_frame().await;
        assert_eq!(
            frame.meta.cause,
            CaptureCause::TaskStarted,
            "a new task begins with a keyframe"
        );
        frame
    }

    /// The scripted model proposes something, the way a gateway would deliver it.
    pub async fn propose_on(
        &self,
        kind: ProposedKind,
        basis: ProposalBasis,
        expected: Option<ExpectedEffect>,
        connection: &ConnectionIdentity,
        inferred_frame: Option<FrameId>,
    ) -> String {
        let proposal = ProposedAction {
            proposal_id: format!("proposal-{}", PROPOSALS.fetch_add(1, Ordering::SeqCst)),
            planner_id: "scripted".to_owned(),
            kind,
            basis,
            rationale_summary: None,
            expected_effect: expected,
            proposed_expiry_ms: None,
            model_risk_hint: None,
        };
        let proposal_id = proposal.proposal_id.clone();
        self.core
            .model()
            .send(ModelEvent::Proposal {
                proposal,
                connection: connection.clone(),
                received_mono_ns: self.clock.now_mono_ns(),
                inferred_frame,
            })
            .await
            .expect("the core is listening");
        proposal_id
    }

    /// Proposes something on the current connection, naming the frame it rests on.
    pub async fn propose(
        &self,
        kind: ProposedKind,
        basis: FrameId,
        expected: Option<ExpectedEffect>,
    ) -> String {
        self.propose_on(
            kind,
            ProposalBasis::DeclaredFrame(basis),
            expected,
            &self.connection.clone(),
            None,
        )
        .await
    }

    /// Lets `ms` of virtual time pass, the way an idle moment does.
    pub async fn pass_time(&mut self, ms: u64) {
        for _ in 0..ms {
            self.take_queued_frames();
            tokio::task::yield_now().await;
            tokio::time::advance(Duration::from_millis(1)).await;
        }
        self.take_queued_frames();
    }

    /// Waits until the core reports a state the condition accepts.
    ///
    /// Virtual time moves a millisecond at a time, so timers fire and nothing
    /// has to guess how long to wait. It stands still while a write is with
    /// storage: the disk is real and the clock is not, and on a slow one an
    /// action would expire waiting for its own audit record. If the condition
    /// never holds, the test fails with the state the core was actually in.
    pub async fn until(
        &mut self,
        mut condition: impl FnMut(&CoreSnapshot) -> bool,
    ) -> CoreSnapshot {
        let deadline = Instant::now() + REAL_DEADLINE;
        let mut spent = Duration::ZERO;
        loop {
            let snapshot = self.core.snapshot().await;
            if condition(&snapshot) {
                return snapshot;
            }
            self.take_queued_frames();
            assert!(
                Instant::now() < deadline,
                "the core never reached the expected state. Session: {:?}. Task: {:?}. Actions: {:?}. Gate: {:?}. Counters: {:?}",
                snapshot.session,
                snapshot.task.as_ref().map(|task| (task.state, task.completion.is_some())),
                snapshot
                    .actions
                    .iter()
                    .map(|action| (action.kind.kind_name(), action.state, action.failure.as_ref().map(|failure| failure.code)))
                    .collect::<Vec<_>>(),
                snapshot.gate,
                snapshot.counters,
            );
            if snapshot.writes_sent > snapshot.writes_acknowledged {
                // Not a yield: parked with nothing else to run, a paused clock moves on by itself.
                std::thread::sleep(Duration::from_micros(100));
                continue;
            }
            tokio::task::yield_now().await;
            if spent < VIRTUAL_BUDGET {
                tokio::time::advance(Duration::from_millis(1)).await;
                spent += Duration::from_millis(1);
            }
        }
    }

    /// The first action, once its state is terminal.
    pub async fn first_action_settled(&mut self) -> Action {
        self.until(|snapshot| {
            snapshot
                .actions
                .first()
                .is_some_and(|action| action.state.is_terminal())
        })
        .await
        .actions[0]
            .clone()
    }

    /// Waits until the core has persisted everything it has decided, then returns the whole log.
    pub async fn log(&self) -> Vec<EventEnvelope> {
        self.core.settled().await;
        self.core.events_from_log(1).await
    }

    /// Ends the session as a crash does: nothing flushed, nothing restored.
    pub async fn crash(&self) {
        self.core.clone().crash().await;
    }

    /// The sub-operations the desktop received.
    pub fn dispatches(&self) -> Vec<DispatchRecord> {
        self.desktop.dispatches()
    }
}

/// A core that keeps its log in a file, so a later process can recover from it.
pub fn core_on_file(
    clock: Arc<VirtualClock>,
    dir: &std::path::Path,
    tapped: Arc<TappedDesktop>,
) -> Core {
    Core::new(clock)
        .desktop(tapped)
        .probe(probe())
        .storage(StorageChoice::File(dir.join("skydive.sqlite3")))
}

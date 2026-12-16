//! The whole loop with nobody at the controls: the core, the gateway and the
//! scripted model, started by one task and left alone.

use skydive_action::{ControlInfo, StaticProbe};
use skydive_core::{Core, CoreConfig, CoreHandle, CoreSnapshot};
use skydive_desktop::VirtualDesktop;
use skydive_gateway::{
    run, run_with, scripted::ScriptedModel, scripted::Step, AdapterError, Feedback, FrameView,
    GatewayConfig, ModelAdapter, ModelOutput, TaskView,
};
use skydive_protocol::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Waits until the core reports a state the condition accepts.
async fn until(
    core: &CoreHandle,
    mut condition: impl FnMut(&CoreSnapshot) -> bool,
) -> CoreSnapshot {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut spent = Duration::ZERO;
    loop {
        let snapshot = core.snapshot().await;
        if condition(&snapshot) {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "the core never got there; actions {:?}; counters {:?}; task {:?}; outbox {}; storage error {:?}",
            snapshot.actions.iter().map(|action| (action.kind.kind_name(), action.state, action.failure.as_ref().map(|failure| failure.code))).collect::<Vec<_>>(),
            snapshot.counters,
            snapshot.task.as_ref().map(|task| task.state),
            snapshot.outbox_len,
            snapshot.storage_error
        );
        if snapshot.writes_sent > snapshot.writes_acknowledged {
            // The disk is real and the clock is not: time stands still while a write is
            // with storage. Not a yield: parked with nothing else to run, a paused clock
            // moves on by itself.
            std::thread::sleep(Duration::from_micros(100));
            continue;
        }
        tokio::task::yield_now().await;
        if spent < Duration::from_secs(60) {
            tokio::time::advance(Duration::from_millis(1)).await;
            spent += Duration::from_millis(1);
        }
    }
}

/// The virtual desktop's two widgets, as a semantic probe knows them.
fn probe() -> Arc<StaticProbe> {
    let control = |role: &str, name: &str| ControlInfo {
        role: role.into(),
        name: name.into(),
        states: vec![],
        secure_input: false,
    };
    Arc::new(StaticProbe {
        provider: "virtual-accessibility",
        controls: vec![
            (
                Region::new(40, 60, 80, 40),
                control("push_button", "Toggle lamp"),
            ),
            (Region::new(200, 60, 80, 40), control("entry", "Message")),
        ],
        focus: vec![("test-app-main".to_owned(), control("entry", "Message"))],
    })
}

#[tokio::test(start_paused = true)]
async fn a_scripted_model_carries_a_task_from_start_to_finish() {
    let clock = Arc::new(VirtualClock::new());
    let desktop = Arc::new(VirtualDesktop::new(SessionId::new(), clock.clone()));
    // Typed text goes to whatever has focus. The probe says that is the Message
    // entry and not a secure field, so on that evidence the core classes it
    // medium risk under the default policy, which means asking.
    let core = Core::new(clock.clone())
        .desktop(desktop.clone())
        .probe(probe())
        .start()
        .expect("the core starts");
    let model = ScriptedModel::new([
        Step::Click {
            x: 250,
            y: 400,
            expect_change: true,
        },
        Step::Type {
            text: "hello".to_owned(),
        },
        Step::Wait { duration_ms: 40 },
        Step::Done {
            summary: "the lamp is on and it says hello".to_owned(),
        },
    ]);
    tokio::spawn(run(core.clone(), clock, model.clone()));

    // The user asks for something, and answers the one question the core asks back.
    core.start_task("switch the lamp on, then type hello").await;
    let mut events = core.subscribe_events();
    let answering = core.clone();
    let approver = tokio::spawn(async move {
        while let Ok(envelope) = events.recv().await {
            if let CoreEvent::ApprovalRequested { approval_id, .. } = envelope.payload {
                answering.decide(approval_id, true).await;
            }
        }
    });

    let settled = until(&core, |snapshot| {
        snapshot.actions.len() == 4
            && snapshot
                .actions
                .iter()
                .all(|action| action.state.is_terminal())
    })
    .await;
    approver.abort();
    assert_eq!(model.remaining(), 0, "the script ran to its end");

    // what the model said would happen is what the desktop saw
    let states: Vec<ActionState> = settled.actions.iter().map(|action| action.state).collect();
    assert_eq!(
        states,
        vec![
            ActionState::Succeeded,
            ActionState::Succeeded,
            ActionState::Observed,
            ActionState::Succeeded
        ]
    );
    // The last step is the model's word that the task is done, which the core
    // puts to the user; the user here says yes, and that is what ends the task.
    assert_eq!(
        settled.actions[3].success_evidence,
        Some(SuccessEvidence::UserConfirmed {
            summary: "the lamp is on and it says hello".to_owned()
        })
    );
    for action in &settled.actions[..2] {
        assert!(
            matches!(
                action.success_evidence,
                Some(SuccessEvidence::MachineChecked { .. })
            ),
            "{:?}",
            action.kind
        );
    }
    assert!(desktop.widgets()[0].toggled);
    assert_eq!(desktop.typed_text(), "hello");
    // move, press, release; one chunk of text; one sleep. The claim of being done touches nothing.
    assert_eq!(desktop.dispatches().len(), 5);
    assert_eq!(settled.counters.proposals_rejected, 0);
    assert_eq!(settled.open_ledger_entries, 0);

    core.settled().await;
    let log = core.events_from_log(1).await;
    let seqs: Vec<u64> = log.iter().map(|event| event.event_seq.0).collect();
    assert_eq!(seqs, (1..=log.len() as u64).collect::<Vec<u64>>());
    let names: Vec<&str> = log.iter().map(|event| event.payload.type_name()).collect();
    assert_eq!(
        names
            .iter()
            .filter(|name| **name == "approval_requested")
            .count(),
        2,
        "asked about typing, and about whether the task is done"
    );
    assert!(names.contains(&"proposal_received"));
    core.shutdown().await;
}

/// A model that takes a while to set up a task, as a real model server does.
/// While it does, the frames meant for it wait.
struct SlowModel {
    inner: Arc<ScriptedModel>,
    setup: Duration,
    shown: AtomicUsize,
    delayed: AtomicUsize,
}

#[async_trait::async_trait]
impl ModelAdapter for SlowModel {
    fn describe(&self) -> (String, String) {
        self.inner.describe()
    }

    fn capabilities(&self) -> ModelCapabilities {
        self.inner.capabilities()
    }

    async fn task(&self, task: &TaskView) -> Result<(), AdapterError> {
        tokio::time::sleep(self.setup).await;
        self.inner.task(task).await
    }

    async fn frame(&self, frame: &FrameView) -> Result<(), AdapterError> {
        self.shown.fetch_add(1, Ordering::SeqCst);
        if frame.delayed {
            self.delayed.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.frame(frame).await
    }

    async fn feedback(&self, feedback: &Feedback) -> Result<(), AdapterError> {
        self.inner.feedback(feedback).await
    }

    async fn next_output(&self) -> Result<ModelOutput, AdapterError> {
        self.inner.next_output().await
    }
}

/// Frames wait in a bounded mailbox while the model is busy. What has grown
/// too old by the time the model can look is not shown; a keyframe that waited
/// is shown, flagged as delayed (design §5.6).
#[tokio::test(start_paused = true)]
async fn a_slow_model_is_never_shown_a_stale_frame() {
    let clock = Arc::new(VirtualClock::new());
    let desktop = Arc::new(VirtualDesktop::new(SessionId::new(), clock.clone()));
    // a slow screen: two frames a second, so a frame can wait a while and not be replaced
    let core = Core::new(clock.clone())
        .desktop(desktop.clone())
        .probe(probe())
        .config(CoreConfig {
            capture_fps: 2.0,
            // the basis may be as old as the keyframe that waited; that rule is not what this is about
            max_basis_age_ms: 2_000,
            // nor is the question the core asks about a claim of being done
            accept_model_claimed_success: true,
            ..CoreConfig::default()
        })
        .start()
        .expect("the core starts");
    let slow = Arc::new(SlowModel {
        inner: ScriptedModel::new([
            Step::Click {
                x: 250,
                y: 400,
                expect_change: true,
            },
            Step::Done {
                summary: "the lamp is on".to_owned(),
            },
        ]),
        setup: Duration::from_millis(900),
        shown: AtomicUsize::new(0),
        delayed: AtomicUsize::new(0),
    });
    tokio::spawn(run_with(
        GatewayConfig {
            max_frame_age_ms: 100,
        },
        core.clone(),
        clock,
        slow.clone(),
    ));

    core.start_task("switch the lamp on").await;
    let settled = until(&core, |snapshot| {
        snapshot.actions.len() == 2
            && snapshot
                .actions
                .iter()
                .all(|action| action.state.is_terminal())
    })
    .await;
    assert_eq!(
        settled.actions[0].state,
        ActionState::Succeeded,
        "the task is still carried to its end: {:?}",
        settled.actions[0].failure
    );
    assert!(
        settled.counters.frames_stale >= 1,
        "what the gateway kept back is counted: {:?}",
        settled.counters
    );
    assert!(
        slow.shown.load(Ordering::SeqCst) >= 2,
        "the model was still shown what it needed"
    );
    assert!(
        slow.delayed.load(Ordering::SeqCst) >= 1,
        "a keyframe that waited for the model arrived flagged as delayed"
    );
}

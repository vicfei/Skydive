//! The whole loop with nobody at the controls: the core, the gateway and the
//! scripted model, started by one task and left alone.

use skydive_action::{ControlInfo, RiskPolicy, StaticProbe};
use skydive_core::{Core, CoreConfig, CoreHandle, CoreSnapshot};
use skydive_desktop::VirtualDesktop;
use skydive_gateway::{run, scripted::ScriptedModel, scripted::Step};
use skydive_protocol::*;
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
    })
}

#[tokio::test(start_paused = true)]
async fn a_scripted_model_carries_a_task_from_start_to_finish() {
    let clock = Arc::new(VirtualClock::new());
    let desktop = Arc::new(VirtualDesktop::new(SessionId::new(), clock.clone()));
    // Typing aims at no control in particular, so the core cannot look it up: in a
    // controlled test application that is medium risk, which means asking.
    let config = CoreConfig {
        risk: RiskPolicy {
            allow_unknown_risk_in_sandbox: true,
            ..RiskPolicy::default()
        },
        ..CoreConfig::default()
    };
    let core = Core::new(clock.clone())
        .desktop(desktop.clone())
        .probe(probe())
        .config(config)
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
            ActionState::Observed
        ]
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
        1,
        "typing is the one thing that needed asking"
    );
    assert!(names.contains(&"proposal_received"));
    core.shutdown().await;
}

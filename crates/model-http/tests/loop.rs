//! The whole loop with a model that is talked to, not scripted in-process: the
//! core, the gateway and the adapter behind a chat API, on the virtual desktop.

mod common;

use common::*;
use skydive_action::{ControlInfo, StaticProbe};
use skydive_core::{Core, CoreConfig, CoreHandle, CoreSnapshot};
use skydive_desktop::VirtualDesktop;
use skydive_gateway::{run_with, GatewayConfig, ModelAdapter};
use skydive_model_http::{AdapterConfig, HttpModel, TransportError};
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
            "the core never got there; actions {:?}; model connected {}; task {:?}",
            snapshot
                .actions
                .iter()
                .map(|action| (action.kind.kind_name(), action.state))
                .collect::<Vec<_>>(),
            snapshot.model.connected,
            snapshot.task.as_ref().map(|task| task.state),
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

/// The virtual desktop's two widgets and its focus, as a semantic probe knows them.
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
            (
                Region::new(200, 60, 80, 40),
                control("push_button", "Send report"),
            ),
        ],
        focus: vec![("test-app-main".to_owned(), control("entry", "Message"))],
    })
}

#[tokio::test(start_paused = true)]
async fn a_model_behind_a_chat_api_carries_a_task_from_start_to_finish() {
    let clock = Arc::new(VirtualClock::new());
    let desktop = Arc::new(VirtualDesktop::new(SessionId::new(), clock.clone()));
    // A task on a virtual desktop has no real side effects, so here the model's
    // word that it is done is allowed to end the task (design 5.7).
    let core = Core::new(clock.clone())
        .desktop(desktop.clone())
        .probe(probe())
        .config(CoreConfig {
            accept_model_claimed_success: true,
            ..CoreConfig::default()
        })
        .start()
        .expect("the core starts");
    let transport = Scripted::new([
        Ok(CLICK.to_owned()),
        Ok(TYPE.to_owned()),
        Ok(DONE.to_owned()),
    ]);
    let adapter: Arc<dyn ModelAdapter> = HttpModel::new(
        "a-vision-model",
        transport.clone(),
        AdapterConfig::default(),
    );
    tokio::spawn(run_with(
        GatewayConfig::default(),
        core.clone(),
        clock,
        adapter,
    ));

    core.start_task("switch the lamp on, then type hello").await;
    // the one question the core asks back is answered with yes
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
        snapshot.actions.len() == 3
            && snapshot
                .actions
                .iter()
                .all(|action| action.state.is_terminal())
            // the core has accepted the model's claim of being done
            && snapshot
                .task
                .as_ref()
                .is_some_and(|task| task.completion.is_some())
    })
    .await;
    approver.abort();
    let states: Vec<ActionState> = settled.actions.iter().map(|action| action.state).collect();
    assert_eq!(
        states,
        vec![
            ActionState::Succeeded,
            ActionState::Succeeded,
            ActionState::Succeeded
        ]
    );
    for action in &settled.actions[..2] {
        assert!(
            matches!(
                action.success_evidence,
                Some(SuccessEvidence::MachineChecked { .. })
            ),
            "the click and the typing were checked against the screen: {:?}",
            action.kind
        );
    }
    assert!(
        matches!(
            settled.actions[2].success_evidence,
            Some(SuccessEvidence::ModelClaimed { .. })
        ),
        "being done is the model's word, recorded as such"
    );
    assert!(desktop.widgets()[0].toggled);
    assert_eq!(desktop.typed_text(), "hello");

    // one request per action, each told what became of the suggestions before it
    assert_eq!(transport.asked(), 3);
    let requests: Vec<(String, Vec<u8>)> = (0..3)
        .map(|which| shown(&transport.request(which)))
        .collect();
    for (text, _) in &requests {
        assert!(
            text.starts_with("TASK: switch the lamp on, then type hello\n"),
            "{text}"
        );
    }
    assert!(requests[0].0.contains("Nothing yet."));
    assert!(
        requests[1].0.contains(
            "\nYou click left at (250, 400): accepted.\nYou click left at (250, 400): succeeded."
        ),
        "{}",
        requests[1].0
    );
    assert!(
        requests[2]
            .0
            .contains("\nYou type \"hello\": accepted.\nYou type \"hello\": succeeded."),
        "{}",
        requests[2].0
    );
    // each screenshot is a JPEG of the virtual desktop, as large as the desktop itself
    for (_, jpeg) in &requests {
        assert_eq!(&jpeg[..3], &[0xFF, 0xD8, 0xFF]);
    }

    core.settled().await;
    let log = core.events_from_log(1).await;
    let seqs: Vec<u64> = log.iter().map(|event| event.event_seq.0).collect();
    assert_eq!(seqs, (1..=log.len() as u64).collect::<Vec<u64>>());
    assert_eq!(settled.counters.proposals_rejected, 0);
    assert_eq!(settled.open_ledger_entries, 0);
    core.shutdown().await;
}

/// The model's word that the task is done is put to the user (design §5.7, §8.4).
/// A no sends the model back to the screen, told so; a yes ends the task.
#[tokio::test(start_paused = true)]
async fn the_users_answer_to_the_models_word_decides_the_task() {
    let clock = Arc::new(VirtualClock::new());
    let desktop = Arc::new(VirtualDesktop::new(SessionId::new(), clock.clone()));
    let core = Core::new(clock.clone())
        .desktop(desktop.clone())
        .probe(probe())
        .start()
        .expect("the core starts");
    let transport = Scripted::new([
        Ok(CLICK.to_owned()),
        Ok(TYPE.to_owned()),
        Ok(DONE.to_owned()),
        Ok(DONE.to_owned()),
    ]);
    let adapter: Arc<dyn ModelAdapter> = HttpModel::new(
        "a-vision-model",
        transport.clone(),
        AdapterConfig::default(),
    );
    tokio::spawn(run_with(
        GatewayConfig::default(),
        core.clone(),
        clock,
        adapter,
    ));

    // The user allows typing, does not agree the first time the model says it
    // is done, and agrees the second time.
    let mut events = core.subscribe_events();
    let answering = core.clone();
    let user = tokio::spawn(async move {
        let mut disagreements = 0;
        while let Ok(envelope) = events.recv().await {
            if let CoreEvent::ApprovalRequested {
                approval_id,
                action_id,
            } = envelope.payload
            {
                let about_being_done = answering.snapshot().await.actions.iter().any(|action| {
                    action.action_id == action_id && matches!(action.kind, ActionKind::Done { .. })
                });
                let allow = if about_being_done {
                    disagreements += 1;
                    disagreements > 1
                } else {
                    true
                };
                answering.decide(approval_id, allow).await;
            }
        }
    });
    core.start_task("switch the lamp on, then type hello").await;

    let settled = until(&core, |snapshot| {
        snapshot.actions.len() == 4
            && snapshot
                .actions
                .iter()
                .all(|action| action.state.is_terminal())
            && snapshot
                .task
                .as_ref()
                .is_some_and(|task| task.completion.is_some())
    })
    .await;
    user.abort();

    assert_eq!(
        settled
            .actions
            .iter()
            .map(|action| action.state)
            .collect::<Vec<_>>(),
        vec![
            ActionState::Succeeded,
            ActionState::Succeeded,
            ActionState::Rejected,
            ActionState::Succeeded
        ]
    );
    assert_eq!(
        settled.actions[3].success_evidence,
        Some(SuccessEvidence::UserConfirmed {
            summary: "The lamp is on and it says hello.".to_owned()
        })
    );
    assert!(desktop.widgets()[0].toggled);
    assert_eq!(desktop.typed_text(), "hello");

    // asked once per turn: the click, the typing, the first claim, and again after the no
    assert_eq!(transport.asked(), 4);
    let (text, _) = shown(&transport.request(3));
    assert!(
        text.contains(
            "You say the task is done: the user does not agree that the task is done. Look at the screen again and keep going."
        ),
        "{text}"
    );
    core.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_model_that_cannot_be_reached_dispatches_nothing() {
    let clock = Arc::new(VirtualClock::new());
    let desktop = Arc::new(VirtualDesktop::new(SessionId::new(), clock.clone()));
    let core = Core::new(clock.clone())
        .desktop(desktop.clone())
        .probe(probe())
        .start()
        .expect("the core starts");
    let transport = Scripted::new([
        Err(TransportError::Timeout),
        Err(TransportError::Timeout),
        Err(TransportError::Timeout),
    ]);
    let adapter: Arc<dyn ModelAdapter> = HttpModel::new(
        "a-vision-model",
        transport.clone(),
        AdapterConfig {
            retry_after_bad_answer: Duration::from_millis(100),
            ..AdapterConfig::default()
        },
    );
    tokio::spawn(run_with(
        GatewayConfig::default(),
        core.clone(),
        clock,
        adapter,
    ));

    core.start_task("switch the lamp on").await;
    // three answers in a row that never came: the model is given up on
    let settled = until(&core, |snapshot| {
        !snapshot.model.connected && transport.asked() == 3
    })
    .await;
    assert_eq!(
        settled.actions.len(),
        0,
        "a proposal never reached the core"
    );
    assert!(
        desktop.dispatches().is_empty(),
        "nothing reached the desktop"
    );
    assert!(desktop.held().is_empty());
    assert_eq!(settled.open_ledger_entries, 0);
    core.shutdown().await;
}

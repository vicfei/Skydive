//! The P0 gate tests (design §18.2) and the baseline they rest on.
//!
//! Each gate is one thing that must hold before anything real is attached:
//! a fake model, the virtual desktop and a paused clock.

mod common;

use common::*;
use skydive_core::{Core, CrashPoint, ExecutorConfig, MediaEvent};
use skydive_desktop::DesktopBackend;
use skydive_protocol::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// The baseline every gate is a deviation from.
#[tokio::test(start_paused = true)]
async fn a_proposal_becomes_a_dispatch_and_its_effect_is_checked() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    let frame = harness.start_task("switch the lamp on").await;
    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;

    let settled = harness
        .until(|snapshot| {
            snapshot
                .actions
                .first()
                .is_some_and(|action| action.state.is_terminal())
        })
        .await;
    let action = &settled.actions[0];
    assert_eq!(action.state, ActionState::Succeeded, "{:?}", action.failure);
    assert!(
        matches!(
            action.success_evidence,
            Some(SuccessEvidence::MachineChecked { .. })
        ),
        "a success needs machine-checked evidence"
    );
    assert_eq!(
        settled.task.as_ref().map(|task| task.state),
        Some(TaskState::Observing)
    );
    assert_eq!(
        settled.open_ledger_entries, 0,
        "a settled action holds nothing"
    );
    assert!(
        harness.desktop.widgets()[0].toggled,
        "the click reached the desktop"
    );
    let dispatches = harness.dispatches();
    assert_eq!(dispatches.len(), 3, "move, press, release");
    assert!(dispatches
        .iter()
        .all(|record| record.action_id == action.action_id));

    // the latencies the design keeps apart were all measured
    let metrics = &settled.performance.metrics;
    for name in [
        "model_decision",
        "proposal_to_dispatch",
        "audit",
        "permit_to_l2",
    ] {
        assert!(metrics[name].samples >= 1, "{name} was not measured");
    }

    let log = harness.log().await;
    let state = "action_state_changed";
    assert_eq!(
        names(&log),
        vec![
            "session_started",
            "model_epoch_advanced",
            "model_connection_accepted",
            "task_created",
            "proposal_received",
            "action_created",
            state,
            state,
            "task_state_changed",
            "dispatch_permit_issued",
            "input_state_opened",
            "input_state_opened",
            state,
            "task_state_changed",
            "dispatch_started",
            "dispatch_completed",
            state,
            "input_state_restored",
            "input_state_restored",
            "task_state_changed",
            state,
            "observation_completed",
            state,
            "task_state_changed",
        ]
    );
    assert_walks_are_legal(&log);
    // every sequence number is used exactly once: nothing was lost on the way to the log
    let seqs: Vec<u64> = log.iter().map(|event| event.event_seq.0).collect();
    assert_eq!(seqs, (1..=log.len() as u64).collect::<Vec<u64>>());
}

/// **Gate 1.** Stop between a proposal and its permit: the desktop receives nothing.
#[tokio::test(start_paused = true)]
async fn gate_1_stop_between_a_proposal_and_its_permit() {
    // First while the core is waiting for one more look at the screen.
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    let frame = harness.start_task("switch the lamp on").await;
    // The model names no basis, so the core wants a fresh frame before the permit.
    harness.tapped.hold(Hold::Captures);
    let (kind, expected) = click(LAMP);
    let connection = harness.connection.clone();
    harness
        .propose_on(
            kind,
            ProposalBasis::Unspecified,
            Some(expected),
            &connection,
            Some(frame.meta.frame_id),
        )
        .await;
    harness
        .until(|snapshot| {
            snapshot
                .actions
                .first()
                .is_some_and(|action| action.state == ActionState::Ready)
        })
        .await;

    harness.core.stop("the user pressed Stop").await;
    let stopped = harness
        .until(|snapshot| snapshot.actions[0].state.is_terminal())
        .await;
    assert_eq!(stopped.actions[0].state, ActionState::Cancelled);
    assert_eq!(
        stopped.actions[0]
            .failure
            .as_ref()
            .map(|failure| failure.code),
        Some(FailureCode::GateClosed)
    );
    assert_eq!(
        stopped.gate.generation,
        Generation(1),
        "Stop advances the generation"
    );
    assert!(!stopped.gate.accepting_actions);
    harness.tapped.release();
    harness
        .until(|snapshot| snapshot.media.frames_received > stopped.media.frames_received)
        .await;
    assert!(
        harness.dispatches().is_empty(),
        "the desktop received nothing"
    );
    let log = harness.log().await;
    assert!(!names(&log).contains(&"dispatch_permit_issued"));
    assert_walks_are_legal(&log);

    // Then with the permit's audit record stuck in storage: Stop is handled
    // while storage is stalled, and the permit that comes back never leaves.
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    let frame = harness.start_task("switch the lamp on").await;
    harness.core.faults().stall_every_write_by_ms(200);
    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    harness
        .until(|snapshot| {
            snapshot
                .actions
                .first()
                .is_some_and(|action| action.state == ActionState::Dispatching)
        })
        .await;

    harness.core.stop("stop").await;
    let stopped = harness
        .until(|snapshot| snapshot.actions[0].state.is_terminal())
        .await;
    harness.core.faults().clear();
    assert_eq!(stopped.actions[0].state, ActionState::Cancelled);
    assert!(
        harness.dispatches().is_empty(),
        "a permit that never left the core cannot reach the desktop"
    );
    let log = harness.log().await;
    let names = names(&log);
    let permit = first(&log, "dispatch_permit_issued");
    let stop = first(&log, "stop_requested");
    assert!(permit < stop, "the permit was asked for before the Stop");
    assert_eq!(
        names
            .iter()
            .filter(|name| **name == "dispatch_permit_issued")
            .count(),
        1,
        "it is not asked for again"
    );
    assert!(!names.contains(&"dispatch_started"));
    assert_eq!(
        first(&log, "generation_advanced"),
        stop - 1,
        "the gate closes right before the Stop is recorded"
    );
    assert!(
        names.contains(&"input_state_restored"),
        "the ledger entries the permit opened are closed again"
    );
    assert_walks_are_legal(&log);
}

/// **Gate 2.** A late proposal from an old model epoch is refused by identity.
#[tokio::test(start_paused = true)]
async fn gate_2_a_late_proposal_from_an_old_model_epoch_is_refused() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    let frame = harness.start_task("switch the lamp on").await;
    let old = harness.connection.clone();

    // the model's connection goes away, which starts a new epoch
    harness.disconnect("the model process exited").await;
    assert_eq!(harness.core.gate().model_epoch(), ModelEpoch(2));

    let (kind, expected) = click(LAMP);
    harness
        .propose_on(
            kind.clone(),
            ProposalBasis::DeclaredFrame(frame.meta.frame_id),
            Some(expected.clone()),
            &old,
            None,
        )
        .await;
    let snapshot = harness
        .until(|snapshot| snapshot.counters.proposals_rejected == 1)
        .await;
    assert!(
        snapshot.actions.is_empty(),
        "a refused proposal never becomes an action"
    );

    // the model reconnects: a new connection on the new epoch
    harness.connect().await;
    let current = harness.connection.clone();
    assert_eq!(
        current.model_epoch,
        ModelEpoch(3),
        "every accepted connection is a new epoch"
    );

    // the same connection, claiming the epoch it had before
    let stale = ConnectionIdentity {
        model_epoch: ModelEpoch(2),
        ..current.clone()
    };
    harness
        .propose_on(
            kind.clone(),
            ProposalBasis::DeclaredFrame(frame.meta.frame_id),
            Some(expected.clone()),
            &stale,
            None,
        )
        .await;
    harness
        .until(|snapshot| snapshot.counters.proposals_rejected == 2)
        .await;

    // a connection the core has never accepted
    let stranger = ConnectionIdentity {
        connection_id: ConnectionId::new(),
        ..current.clone()
    };
    harness
        .propose_on(
            kind,
            ProposalBasis::DeclaredFrame(frame.meta.frame_id),
            Some(expected),
            &stranger,
            None,
        )
        .await;
    let snapshot = harness
        .until(|snapshot| snapshot.counters.proposals_rejected == 3)
        .await;
    assert_eq!(snapshot.actions, [] as [skydive_protocol::Action; 0]);
    assert_eq!(
        harness.dispatches(),
        [] as [skydive_desktop::DispatchRecord; 0]
    );

    let log = harness.log().await;
    let reasons: Vec<String> = log
        .iter()
        .filter_map(|event| match &event.payload {
            CoreEvent::ProposalRejected { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        reasons,
        vec![
            "the proposal arrived on a connection that is not the current model connection",
            "the proposal arrived on model epoch 2, the session is on 3",
            "the proposal arrived on a connection that is not the current model connection",
        ]
    );
    assert!(!names(&log).contains(&"proposal_received"));
}

/// **Gate 6.** Storage failure before a permit: no permit, no dispatch.
#[tokio::test(start_paused = true)]
async fn gate_6_storage_failure_before_a_permit() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    let frame = harness.start_task("switch the lamp on").await;
    harness.log().await; // nothing is in flight: the next write is the permit's transaction
    harness.core.faults().fail_next(u32::MAX);

    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    let failed = harness
        .until(|snapshot| snapshot.actions[0].state.is_terminal())
        .await;
    assert_eq!(failed.actions[0].state, ActionState::Failed);
    assert_eq!(
        failed.actions[0]
            .failure
            .as_ref()
            .map(|failure| failure.code),
        Some(FailureCode::StorageUnavailable)
    );
    assert!(failed.storage_unavailable);
    assert_eq!(
        failed.session.degraded_mode,
        DegradedMode::ObserveOnly,
        "the session is read-only while storage is down"
    );
    assert!(!failed.gate.accepting_actions);
    assert!(
        harness.dispatches().is_empty(),
        "without an audit record there is no dispatch"
    );

    // and while storage is down, nothing else is accepted either
    let frame = harness.newest_frame().await;
    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    let refused = harness
        .until(|snapshot| snapshot.counters.proposals_rejected == 1)
        .await;
    assert_eq!(
        refused.actions.len(),
        1,
        "a refused proposal never becomes an action"
    );

    // storage comes back on its own: the session accepts work again
    harness.core.faults().clear();
    let recovered = harness
        .until(|snapshot| !snapshot.storage_unavailable)
        .await;
    assert_eq!(recovered.session.degraded_mode, DegradedMode::Normal);
    assert!(recovered.gate.accepting_actions);

    let frame = harness.newest_frame().await;
    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    let settled = harness
        .until(|snapshot| snapshot.actions.len() == 2 && snapshot.actions[1].state.is_terminal())
        .await;
    assert_eq!(settled.actions[1].state, ActionState::Succeeded);
    assert_eq!(
        harness.dispatches().len(),
        3,
        "only the second action reached the desktop"
    );

    let log = harness.log().await;
    let names = names(&log);
    // the failed action's permit was issued in memory and withdrawn at once: nothing started
    let permit = first(&log, "dispatch_permit_issued");
    let withdrawn = log[permit..]
        .iter()
        .position(|event| {
            matches!(
                event.payload,
                CoreEvent::ActionStateChanged {
                    to: ActionState::Failed,
                    ..
                }
            )
        })
        .unwrap();
    assert!(
        !log[permit..permit + withdrawn]
            .iter()
            .any(|event| matches!(event.payload, CoreEvent::DispatchStarted { .. })),
        "no dispatch started for it"
    );
    assert_eq!(
        names
            .iter()
            .filter(|name| **name == "dispatch_permit_issued")
            .count(),
        2
    );
    assert_eq!(
        names
            .iter()
            .filter(|name| **name == "dispatch_started")
            .count(),
        1
    );
    assert!(names.contains(&"error_raised"));
    assert_walks_are_legal(&log);
}

/// **Gate 7.** `Unknown` risk without a policy: refused, and the task is blocked.
#[tokio::test(start_paused = true)]
async fn gate_7_unknown_risk_without_a_policy_is_refused() {
    let clock = Arc::new(VirtualClock::new());
    let tapped = TappedDesktop::new(clock.clone());
    // no semantic evidence at all, and a window nobody has vouched for
    let core = Core::new(clock.clone())
        .desktop(tapped.clone())
        .probe(Arc::new(skydive_action::NoProbe));
    let mut harness = Harness::launch(core, tapped, clock).await;
    harness.tapped.mark_uncontrolled();
    let frame = harness.start_task("click whatever is there").await;

    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    let blocked = harness
        .until(|snapshot| snapshot.counters.proposals_rejected == 1)
        .await;
    assert!(
        blocked.actions.is_empty(),
        "the proposal never became an action"
    );
    assert_eq!(
        blocked.task.as_ref().map(|task| task.state),
        Some(TaskState::BlockedBySafety)
    );
    assert_eq!(
        blocked.session.degraded_mode,
        DegradedMode::SafeStopped,
        "the core stops itself"
    );
    assert!(
        !blocked.gate.accepting_actions,
        "and accepts nothing more until the user says so"
    );
    assert_eq!(
        harness.dispatches(),
        [] as [skydive_desktop::DispatchRecord; 0]
    );

    let log = harness.log().await;
    assert!(
        matches!(&log[first(&log, "proposal_rejected")].payload, CoreEvent::ProposalRejected { reason, .. } if reason.contains("cannot tell"))
    );

    // an explicit continue is a new generation and an open gate
    harness.core.resume().await;
    let resumed = harness
        .until(|snapshot| snapshot.gate.accepting_actions)
        .await;
    assert_eq!(resumed.gate.generation, Generation(1));
    assert_eq!(
        resumed.task.as_ref().map(|task| task.state),
        Some(TaskState::Observing)
    );
}

/// **Gate 3.** A crash after the permit was issued: the action is `Unknown`
/// after recovery, and nothing reaches the desktop a second time.
#[tokio::test(start_paused = true)]
async fn gate_3_crash_after_permit_issuance() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(VirtualClock::new());
    let tapped = TappedDesktop::new(clock.clone());
    let mut harness = Harness::launch(
        core_on_file(clock.clone(), dir.path(), tapped.clone()),
        tapped.clone(),
        clock,
    )
    .await;
    let frame = harness.start_task("switch the lamp on").await;

    // The permit is issued and handed over, the desktop is slow, and the process dies.
    tapped.hold(Hold::Dispatches);
    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    let dispatched = harness
        .until(|snapshot| {
            snapshot.actions[0].state == ActionState::Dispatching
                && snapshot
                    .task
                    .as_ref()
                    .is_some_and(|task| task.state == TaskState::Executing)
        })
        .await;
    assert_eq!(
        dispatched.open_ledger_entries, 2,
        "the click holds the pointer position and the button"
    );
    harness.core.settled().await;
    harness.crash().await;
    assert!(
        harness.dispatches().is_empty(),
        "the sub-operation never reached the desktop"
    );

    // A new process opens the same log.
    let mut again = Harness::launch(
        core_on_file(next_boot(), dir.path(), tapped.clone()),
        tapped.clone(),
        next_boot(),
    )
    .await;
    let report = again.core.recovery();
    assert_eq!(report.actions.len(), 1);
    assert_eq!(
        report.actions[0].state,
        ActionState::Unknown,
        "nobody can say whether the click happened"
    );
    assert_eq!(
        report.actions[0]
            .failure
            .as_ref()
            .map(|failure| failure.code),
        Some(FailureCode::Crash)
    );
    let open: BTreeSet<InputStateKind> = report
        .open_ledger
        .iter()
        .map(|entry| entry.kind.clone())
        .collect();
    assert_eq!(
        open,
        BTreeSet::from([
            InputStateKind::PointerPosition,
            InputStateKind::PointerButton { button: 1 }
        ])
    );

    // exactly what was open is put back, and nothing is dispatched again
    let restored = again
        .until(|snapshot| snapshot.open_ledger_entries == 0)
        .await;
    assert_eq!(restored.gate.generation, Generation(0));
    assert!(
        !restored.gate.accepting_actions,
        "a recovered session starts with the gate closed"
    );
    let receipts = again.desktop.restores();
    let restored_kinds: BTreeSet<InputStateKind> =
        receipts.last().unwrap().restored.iter().cloned().collect();
    assert_eq!(
        restored_kinds, open,
        "exactly the open entries are restored"
    );
    assert!(again.desktop.held().is_empty());
    assert!(
        again.dispatches().is_empty(),
        "no second dispatch reaches the desktop"
    );

    let log = again.log().await;
    let recovered = log
        .iter()
        .find(|event| {
            matches!(
                event.payload,
                CoreEvent::ActionStateChanged {
                    to: ActionState::Unknown,
                    ..
                }
            )
        })
        .expect("the log explains the recovered state");
    assert_eq!(recovered.actor, ActorId::Replayer);
    assert_eq!(
        names(&log)
            .iter()
            .filter(|name| **name == "dispatch_permit_issued")
            .count(),
        1
    );
    // the new process continues the same log, without reusing a number
    let seqs: Vec<u64> = log.iter().map(|event| event.event_seq.0).collect();
    assert_eq!(seqs, (1..=log.len() as u64).collect::<Vec<_>>());
    assert_eq!(
        names(&log)
            .iter()
            .filter(|name| **name == "session_started")
            .count(),
        2
    );
    assert!(names(&log).contains(&"input_state_restored"));
    assert_walks_are_legal(&log);
}

/// **Gate 5.** Replaying the log rebuilds the action states and the exact sub-operations.
#[tokio::test(start_paused = true)]
async fn gate_5_replay_rebuilds_states_and_sub_operations() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    let frame = harness
        .start_task("toggle the lamp, select everything, then wait")
        .await;

    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    harness.first_action_settled().await;

    let frame = harness.newest_frame().await;
    let select_all = ProposedKind::Key {
        target: None,
        chord: KeyChord::with("A", ModifierSet::CTRL),
    };
    harness
        .propose(select_all.clone(), frame.meta.frame_id, None)
        .await;
    harness
        .until(|snapshot| snapshot.actions.len() == 2 && snapshot.actions[1].state.is_terminal())
        .await;

    let frame = harness.newest_frame().await;
    harness
        .propose(
            ProposedKind::Wait { duration_ms: 30 },
            frame.meta.frame_id,
            None,
        )
        .await;
    harness
        .until(|snapshot| snapshot.actions.len() == 3 && snapshot.actions[2].state.is_terminal())
        .await;

    // and one that Stop voids while the core is still waiting for one more look at the screen
    harness.tapped.hold(Hold::Captures);
    let connection = harness.connection.clone();
    harness
        .propose_on(
            select_all,
            ProposalBasis::Unspecified,
            None,
            &connection,
            Some(frame.meta.frame_id),
        )
        .await;
    harness
        .until(|snapshot| {
            snapshot.actions.len() == 4 && snapshot.actions[3].state == ActionState::Ready
        })
        .await;
    harness.core.stop("that is enough").await;
    let stopped = harness
        .until(|snapshot| {
            snapshot
                .actions
                .iter()
                .all(|action| action.state.is_terminal())
        })
        .await;
    harness.tapped.release();
    assert_eq!(stopped.actions[3].state, ActionState::Cancelled);

    let log = harness.log().await;
    let rebuilt = skydive_replay::fold(&log);
    let live: BTreeMap<ActionId, ActionState> = stopped
        .actions
        .iter()
        .map(|action| (action.action_id, action.state))
        .collect();
    skydive_replay::compare_states(&rebuilt, &live).unwrap();
    let from_log = skydive_replay::commands_from_log(&log);
    assert_eq!(
        from_log.len(),
        3 + 4 + 1,
        "click, chord with its modifiers, and the wait"
    );
    skydive_replay::compare_commands(&from_log, &harness.dispatches()).unwrap();
    assert_eq!(
        rebuilt.events_seen,
        log.len(),
        "every event in the log is part of the replay"
    );

    // a desktop that received something else is told apart from the log
    let mut tampered = harness.dispatches();
    tampered[1].command = skydive_desktop::ExecutableCommand::Key {
        code: "A".to_owned(),
        pressed: true,
    };
    assert!(skydive_replay::compare_commands(&from_log, &tampered).is_err());
    assert_walks_are_legal(&log);
}

/// **Gate 8.** The executor dies between press and release: recovery restores
/// exactly the entries that were open.
#[tokio::test(start_paused = true)]
async fn gate_8_crash_in_the_middle_of_an_action() {
    let dir = tempfile::tempdir().unwrap();
    let tapped = TappedDesktop::new(next_boot());
    // The executor ends once the pointer has moved and the button is down: before the release.
    let dying = ExecutorConfig {
        crash: Some(CrashPoint {
            action: None,
            after_sub_ops: 2,
        }),
    };
    let mut harness = Harness::launch(
        core_on_file(next_boot(), dir.path(), tapped.clone()).executor_config(dying),
        tapped.clone(),
        next_boot(),
    )
    .await;
    let frame = harness.start_task("switch the lamp on").await;
    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;

    let died = harness
        .until(|snapshot| {
            snapshot.session.degraded_mode == DegradedMode::SafeStopped
                && snapshot.actions[0].state == ActionState::Dispatching
        })
        .await;
    assert_eq!(
        harness.dispatches().len(),
        2,
        "move and press ran; the release never did"
    );
    assert_eq!(
        harness.desktop.held(),
        BTreeSet::from([InputStateKind::PointerButton { button: 1 }]),
        "the button is still down"
    );
    assert_eq!(died.open_ledger_entries, 2);
    assert_eq!(
        died.task.as_ref().map(|task| task.state),
        Some(TaskState::PausedByUser)
    );

    // The process is restarted on the same log.
    harness.crash().await;
    let mut again = Harness::launch(
        core_on_file(next_boot(), dir.path(), tapped.clone()),
        tapped,
        next_boot(),
    )
    .await;
    let report = again.core.recovery();
    assert_eq!(report.actions[0].state, ActionState::Unknown);
    let open: BTreeSet<InputStateKind> = report
        .open_ledger
        .iter()
        .map(|entry| entry.kind.clone())
        .collect();
    assert_eq!(
        open,
        BTreeSet::from([
            InputStateKind::PointerPosition,
            InputStateKind::PointerButton { button: 1 }
        ])
    );

    again
        .until(|snapshot| snapshot.open_ledger_entries == 0)
        .await;
    let restores = again.desktop.restores();
    let last: BTreeSet<InputStateKind> =
        restores.last().unwrap().restored.iter().cloned().collect();
    assert_eq!(
        last, open,
        "exactly the open entries are restored, and nothing else"
    );
    assert!(again.desktop.held().is_empty(), "the button is up again");
    assert_eq!(
        again.dispatches().len(),
        2,
        "the release is not invented after recovery: the action is Unknown, not completed"
    );

    let log = again.log().await;
    assert!(
        again.core.snapshot().await.storage_error.is_none(),
        "the restarted core can write its log"
    );
    // the log is one continuous story: the run, the recovery, and what the new process did with it
    let seqs: Vec<u64> = log.iter().map(|event| event.event_seq.0).collect();
    assert_eq!(seqs, (1..=log.len() as u64).collect::<Vec<_>>());
    assert_eq!(
        names(&log)
            .iter()
            .filter(|name| **name == "session_started")
            .count(),
        2
    );
    assert!(
        names(&log).contains(&"input_state_restored"),
        "the restore is on record"
    );
    assert!(
        !names(&log).contains(&"dispatch_completed"),
        "a release that never ran is not recorded as completed: {:?}",
        names(&log)
    );
    assert_walks_are_legal(&log);
}

/// **Gate 4.** Media queue saturation: frames are dropped by policy, the drops
/// are counted, no queue grows without a bound, and keyframes keep their own path.
#[tokio::test(start_paused = true)]
async fn gate_4_media_queue_saturation() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    harness.start_task("watch the screen").await;
    harness.take_queued_frames();
    // The periodic capture is held, so the frames below are the only ones the core sees.
    harness.tapped.hold(Hold::Captures);
    let desktop = harness.desktop.clone();

    let mut offered = Vec::new();
    for step in 0..14u32 {
        // five ordinary frames, a keyframe, five ordinary frames, a keyframe, two ordinary frames
        let cause = if step == 5 || step == 11 {
            CaptureCause::WindowGeometryChanged
        } else {
            CaptureCause::ContentChanged
        };
        let frame = desktop.capture(cause).await.unwrap();
        offered.push((frame.meta.frame_id, frame.meta.keyframe));
        harness
            .core
            .media()
            .send(MediaEvent::FrameCaptured {
                frame,
                for_action: None,
            })
            .await
            .unwrap();
        harness.core.settled().await;
        assert!(
            harness.queued_frames() <= 3,
            "at most two ordinary frames and one keyframe may wait"
        );
    }
    assert_eq!(offered.iter().filter(|(_, keyframe)| *keyframe).count(), 2);

    // the newest keyframe, then what came after it
    let delivered: Vec<FrameId> = harness
        .take_all_frames()
        .iter()
        .map(|frame| frame.meta.frame_id)
        .collect();
    assert_eq!(delivered, vec![offered[11].0, offered[12].0, offered[13].0]);
    let counters = harness.core.snapshot().await.counters;
    assert_eq!(
        counters.frames_dropped, 10,
        "every ordinary frame that did not fit is counted"
    );
    assert_eq!(
        counters.keyframes_dropped, 1,
        "a keyframe counts as dropped only when a newer one replaces it"
    );

    // nothing sticks: once the model keeps up again, frames flow as before
    harness.tapped.release();
    let frame = harness.newest_frame().await;
    assert_eq!(frame.meta.cause, CaptureCause::Periodic);
    assert_eq!(harness.queued_frames(), 0);
}

/// A clock for the process that comes after a crash.
fn next_boot() -> Arc<VirtualClock> {
    Arc::new(VirtualClock::with_boot_id(format!(
        "boot-{}",
        BOOT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    )))
}

static BOOT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

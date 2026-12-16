//! The control loop around the gates: what the user can do to a running session,
//! and what the core does with what the model says.

mod common;

use common::*;
use skydive_core::{Core, CoreConfig, CrashPoint, ExecutorConfig};
use skydive_desktop::DesktopBackend;
use skydive_protocol::*;
use std::sync::Arc;
use tokio::sync::broadcast::error::TryRecvError;

/// An action that has passed L2 runs through a Stop: its releases are owed to the desktop.
#[tokio::test(start_paused = true)]
async fn stop_after_the_point_of_no_return_lets_the_action_finish() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    let frame = harness.start_task("switch the lamp on").await;
    harness.tapped.hold(Hold::Dispatches);
    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    harness
        .until(|snapshot| snapshot.actions[0].dispatch_started_mono_ns.is_some())
        .await;

    harness.core.stop("stop").await;
    let stopped = harness
        .until(|snapshot| snapshot.gate.generation == Generation(1))
        .await;
    assert_eq!(
        stopped.actions[0].state,
        ActionState::Dispatching,
        "an action past L2 is not cancelled"
    );
    harness.tapped.release();
    let settled = harness
        .until(|snapshot| snapshot.actions[0].state.is_terminal())
        .await;
    assert_eq!(settled.actions[0].state, ActionState::Succeeded);
    assert_eq!(
        harness.dispatches().len(),
        3,
        "move, press and release all ran"
    );
    assert!(harness.desktop.held().is_empty());
    assert_eq!(
        settled.task.as_ref().map(|task| task.state),
        Some(TaskState::PausedByUser)
    );
    assert!(!settled.gate.accepting_actions);
    assert_eq!(settled.open_ledger_entries, 0);

    // nothing else goes out while paused, even if the model insists
    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    harness
        .until(|snapshot| snapshot.counters.proposals_rejected == 1)
        .await;
    assert_eq!(harness.dispatches().len(), 3);
}

/// A medium-risk action waits for the user, and a refusal is final.
#[tokio::test(start_paused = true)]
async fn an_approval_is_asked_for_and_never_assumed() {
    let clock = Arc::new(VirtualClock::new());
    let tapped = TappedDesktop::new(clock.clone());
    // no semantic evidence, but the window is a controlled test application: medium risk
    let mut config = CoreConfig::default();
    config.risk.allow_unknown_risk_in_sandbox = true;
    let core = Core::new(clock.clone())
        .desktop(tapped.clone())
        .probe(Arc::new(skydive_action::NoProbe))
        .config(config);
    let mut harness = Harness::launch(core, tapped, clock).await;
    let frame = harness.start_task("switch the lamp on").await;

    let (kind, expected) = click(LAMP);
    harness
        .propose(kind.clone(), frame.meta.frame_id, Some(expected.clone()))
        .await;
    let waiting = harness
        .until(|snapshot| !snapshot.approvals.is_empty())
        .await;
    assert_eq!(waiting.actions[0].state, ActionState::AwaitingApproval);
    assert_eq!(waiting.actions[0].risk, RiskLevel::Medium);
    assert_eq!(
        waiting.task.as_ref().map(|task| task.state),
        Some(TaskState::WaitingForApproval)
    );
    assert!(
        harness.dispatches().is_empty(),
        "nothing happens while the question is open"
    );

    // The user is given thirty seconds to answer, and an action's own clock is
    // two. Waiting for the user is not waiting for a permit: the question is
    // still open long after that clock would have run out (design §8.4).
    harness.pass_time(3_000).await;
    let still = harness.core.snapshot().await;
    assert_eq!(still.actions[0].state, ActionState::AwaitingApproval);
    assert_eq!(
        harness.dispatches(),
        [] as [skydive_desktop::DispatchRecord; 0]
    );

    // refusing it ends the action for good
    let approval_id = waiting.approvals[0].approval_id;
    harness.core.decide(approval_id, false).await;
    let refused = harness
        .until(|snapshot| snapshot.actions[0].state.is_terminal())
        .await;
    assert_eq!(refused.actions[0].state, ActionState::Rejected);
    assert_eq!(
        refused.actions[0]
            .failure
            .as_ref()
            .map(|failure| failure.code),
        Some(FailureCode::ApprovalDenied)
    );
    assert_eq!(
        harness.dispatches(),
        [] as [skydive_desktop::DispatchRecord; 0]
    );

    // the same action on a fresh basis is asked about again, and allowed this time
    harness.pass_time(120).await;
    let frame = harness.newest_frame().await;
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    let waiting = harness
        .until(|snapshot| {
            snapshot.actions.len() == 2
                && snapshot
                    .approvals
                    .iter()
                    .any(|a| a.decision == ApprovalDecision::Pending)
        })
        .await;
    assert_eq!(waiting.actions[1].state, ActionState::AwaitingApproval);
    let pending: Vec<ApprovalId> = waiting
        .approvals
        .iter()
        .filter(|a| a.decision == ApprovalDecision::Pending)
        .map(|a| a.approval_id)
        .collect();
    assert_eq!(pending.len(), 1);
    // answered just before the question would have expired
    harness.pass_time(26_000).await;
    let still = harness.core.snapshot().await;
    assert_eq!(still.actions[1].state, ActionState::AwaitingApproval);
    harness.core.decide(pending[0], true).await;
    // the action's clock started again with the answer: it runs, and is not expired on the spot
    let allowed = harness
        .until(|snapshot| snapshot.actions[1].state.is_terminal())
        .await;
    assert_eq!(allowed.actions[1].state, ActionState::Succeeded);
    assert_eq!(harness.dispatches().len(), 3);

    // a decision that arrives twice changes nothing
    harness.core.decide(pending[0], true).await;
    harness.pass_time(50).await;
    assert_eq!(harness.dispatches().len(), 3);
    let log = harness.log().await;
    assert_eq!(
        names(&log)
            .iter()
            .filter(|name| **name == "approval_requested")
            .count(),
        2
    );
    assert_walks_are_legal(&log);
}

/// Take-over and resume: every coordinate from before is void, and the session goes on.
#[tokio::test(start_paused = true)]
async fn take_over_voids_everything_and_resume_starts_over() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    let old_frame = harness.start_task("switch the lamp on").await;
    let (kind, expected) = click(LAMP);
    harness
        .propose(
            kind.clone(),
            old_frame.meta.frame_id,
            Some(expected.clone()),
        )
        .await;
    harness.first_action_settled().await;

    // the user grabs the mouse in the middle of the next action
    harness.tapped.hold(Hold::Captures);
    let connection = harness.connection.clone();
    harness
        .propose_on(
            kind.clone(),
            ProposalBasis::Unspecified,
            Some(expected.clone()),
            &connection,
            Some(old_frame.meta.frame_id),
        )
        .await;
    harness
        .until(|snapshot| {
            snapshot.actions.len() == 2 && snapshot.actions[1].state == ActionState::Ready
        })
        .await;
    harness.core.takeover("the user moved the mouse").await;
    let taken = harness
        .until(|snapshot| snapshot.actions[1].state.is_terminal())
        .await;
    harness.tapped.release();
    assert_eq!(taken.actions[1].state, ActionState::Cancelled);
    assert_eq!(taken.gate.generation, Generation(1));
    assert_eq!(taken.session.degraded_mode, DegradedMode::PausedByUser);

    harness.core.resume().await;
    let resumed = harness
        .until(|snapshot| snapshot.gate.accepting_actions)
        .await;
    assert_eq!(
        resumed.gate.generation,
        Generation(2),
        "resume is a new generation of its own"
    );
    let task = resumed.task.expect("the task is continued");
    assert_eq!(task.source, TaskSource::Resume);
    assert_eq!(
        task.supersedes_task_id,
        Some(taken.task.expect("there was a task").task_id)
    );

    // the model has to look again: the frame it had is from another epoch of the task
    let frame = harness.newest_frame().await;
    assert_eq!(frame.meta.cause, CaptureCause::ResumeFromInterruption);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    let done = harness
        .until(|snapshot| snapshot.actions.len() == 3 && snapshot.actions[2].state.is_terminal())
        .await;
    assert_eq!(done.actions[2].state, ActionState::Succeeded);
    assert_eq!(done.actions[2].context.generation, Generation(2));
    assert_eq!(
        harness.dispatches().len(),
        6,
        "the first and the third action reached the desktop"
    );

    let log = harness.log().await;
    assert_eq!(
        names(&log)
            .iter()
            .filter(|name| **name == "takeover_detected")
            .count(),
        1
    );
    assert!(log.iter().any(|event| matches!(
        &event.payload,
        CoreEvent::TaskStateChanged {
            state: TaskState::PausedByUser,
            ..
        }
    )));
    assert_walks_are_legal(&log);
}

/// A clean stop while an action is in flight: the action finishes, the input
/// state is put back, and the log ends with the session stopped.
#[tokio::test(start_paused = true)]
async fn a_clean_stop_leaves_nothing_held_and_ends_the_log() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    let frame = harness.start_task("switch the lamp on").await;
    harness.tapped.hold(Hold::Dispatches);
    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    harness
        .until(|snapshot| snapshot.actions[0].dispatch_started_mono_ns.is_some())
        .await;

    // The desktop answers a moment into the stop: the action runs through first,
    // then the restore the stop asked for.
    let tapped = harness.tapped.clone();
    tokio::spawn(async move {
        tokio::time::advance(std::time::Duration::from_millis(30)).await;
        tapped.release();
    });
    let storage = harness.core.storage().clone();
    harness.core.clone().shutdown().await;
    let log = storage.events_from(1).await.unwrap();
    assert!(
        matches!(log.last().unwrap().payload, CoreEvent::SessionStopped),
        "{:?}",
        names(&log)
    );
    assert!(harness.desktop.held().is_empty());
    let opened = names(&log)
        .iter()
        .filter(|name| **name == "input_state_opened")
        .count();
    let restored = names(&log)
        .iter()
        .filter(|name| **name == "input_state_restored")
        .count();
    assert_eq!(opened, restored, "every entry that was opened is closed");
    assert_eq!(harness.dispatches().len(), 3);
    assert_walks_are_legal(&log);
}

/// The event stream a UI subscribes to (§3) is the log as it happens: every
/// event the log has, in its order, and none of them twice. A dispatch writes
/// what was not yet persisted next to its permit (§11.3); storage's answer to
/// that transaction must not publish those events a second time.
#[tokio::test(start_paused = true)]
async fn a_live_subscriber_sees_the_log_each_event_once() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    let mut live = harness.core.subscribe_events();
    let frame = harness.start_task("switch the lamp on").await;
    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    harness.first_action_settled().await;

    let log = harness.log().await;
    let mut published = Vec::new();
    loop {
        match live.try_recv() {
            Ok(event) => published.push(event.event_seq.0),
            Err(TryRecvError::Empty) => break,
            Err(error) => panic!("the live stream was cut short: {error}"),
        }
    }
    let first = *published.first().expect("the core published something");
    let written: Vec<u64> = log
        .iter()
        .map(|event| event.event_seq.0)
        // what the log had before anyone was listening is not the stream's to repeat
        .filter(|seq| *seq >= first)
        .collect();
    assert!(
        names(&log).contains(&"dispatch_permit_issued"),
        "the action went through the pre-dispatch transaction: {:?}",
        names(&log)
    );
    assert_eq!(
        published, written,
        "the live stream and the log are the same events, each once"
    );
}

/// I12: when events would be lost because storage is down, the loss becomes a
/// recorded gap and the core stops itself instead of guessing.
#[tokio::test(start_paused = true)]
async fn events_that_cannot_be_persisted_become_a_recorded_gap() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(VirtualClock::new());
    let tapped = TappedDesktop::new(clock.clone());
    let config = CoreConfig {
        outbox_cap: 8,
        ..CoreConfig::default()
    };
    let core = core_on_file(clock.clone(), dir.path(), tapped.clone()).config(config);
    let mut harness = Harness::launch(core, tapped.clone(), clock).await;
    harness.start_task("switch the lamp on").await;
    harness.log().await;
    harness.core.faults().fail_next(u32::MAX);

    for _ in 0..8 {
        harness.core.stop("stop").await;
        harness.core.resume().await;
    }
    let stopped = harness
        .until(|snapshot| {
            snapshot.session.degraded_mode == DegradedMode::SafeStopped
                && !snapshot.gate.accepting_actions
        })
        .await;
    assert!(
        !stopped.session.replay_complete,
        "the session says its log is no longer complete"
    );
    assert!(!stopped.gate.accepting_actions);

    // storage comes back: the gap itself is on record
    harness.core.faults().clear();
    harness
        .until(|snapshot| !snapshot.storage_unavailable)
        .await;
    let log = harness.log().await;
    let gaps: Vec<(u64, u64, String)> = log
        .iter()
        .filter_map(|event| match &event.payload {
            CoreEvent::EventLogGap {
                from_seq,
                to_seq,
                cause,
            } => Some((*from_seq, *to_seq, cause.clone())),
            _ => None,
        })
        .collect();
    assert!(!gaps.is_empty(), "the loss is recorded");
    assert!(gaps
        .iter()
        .all(|gap| gap.2 == "storage_unavailable" && gap.0 <= gap.1));
    let seqs: Vec<u64> = log.iter().map(|event| event.event_seq.0).collect();
    let inside = |seq: u64| gaps.iter().any(|gap| seq >= gap.0 && seq <= gap.1);
    assert!(
        !seqs.iter().any(|seq| inside(*seq)),
        "no lost event is pretended to exist"
    );
    assert!(
        (1..=*seqs.last().unwrap()).all(|seq| seqs.contains(&seq) || inside(seq)),
        "every hole in the log is a recorded gap"
    );

    // and the next boot finds the hole on its own
    harness.core.clone().shutdown().await;
    let again = Harness::launch(
        core_on_file(next_boot(), dir.path(), tapped.clone()),
        tapped,
        next_boot(),
    )
    .await;
    let report = again.core.recovery();
    assert!(
        !report.log_gaps.is_empty(),
        "the next boot finds the hole on its own"
    );
    assert!(report
        .log_gaps
        .iter()
        .all(|gap| gap.cause == "missing_events"));
    // it needs no help from the records: every hole it finds lies within what was recorded as lost
    for hole in &report.log_gaps {
        assert!(
            (hole.from_seq..=hole.to_seq).all(&inside),
            "the next boot found a hole ({hole:?}) where nothing was recorded as lost"
        );
    }
    assert!(
        !again.core.snapshot().await.session.replay_complete,
        "a session that starts on a gapped log knows it"
    );
}

/// The model's word that the task is done is a claim, not evidence.
/// Under the default policy the model's word that the task is done is a claim,
/// and a claim is a question to the user (design §5.7, §8.4). Nothing is held
/// while it waits and it does not go stale: the user's answer is the record.
#[tokio::test(start_paused = true)]
async fn a_models_word_that_the_task_is_done_is_a_question_to_the_user() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    let frame = harness.start_task("switch the lamp on").await;
    let done = || ProposedKind::Done {
        summary: "the lamp is on".to_owned(),
    };
    harness.propose(done(), frame.meta.frame_id, None).await;

    let asked = harness
        .until(|snapshot| snapshot.actions[0].state == ActionState::AwaitingApproval)
        .await;
    assert_eq!(
        asked.task.as_ref().map(|task| task.state),
        Some(TaskState::WaitingForApproval)
    );
    let approval = asked.approvals[0].clone();
    assert_eq!(
        approval.summary, "The agent says the task is done: the lamp is on",
        "the question says what the model claimed"
    );
    assert_eq!(
        approval.expires_mono_ns,
        u64::MAX,
        "a completion confirmation does not go stale"
    );

    // far longer than an action's own clock and than an approval's: still open
    harness.pass_time(60_000).await;
    let waiting = harness.core.snapshot().await;
    assert_eq!(waiting.actions[0].state, ActionState::AwaitingApproval);
    assert!(waiting.actions[0].success_evidence.is_none());

    // the user does not agree: the claim is refused, and the task goes on
    harness.core.decide(approval.approval_id, false).await;
    let refused = harness
        .until(|snapshot| snapshot.actions[0].state.is_terminal())
        .await;
    assert_eq!(refused.actions[0].state, ActionState::Rejected);
    assert_eq!(
        refused.actions[0]
            .failure
            .as_ref()
            .map(|failure| failure.code),
        Some(FailureCode::ApprovalDenied)
    );
    assert_ne!(
        refused.task.as_ref().map(|task| task.state),
        Some(TaskState::Completed)
    );

    // asked again, the model says the same; this time the user agrees
    let frame = harness.newest_frame().await;
    harness.propose(done(), frame.meta.frame_id, None).await;
    let asked = harness
        .until(|snapshot| {
            snapshot.actions.len() == 2
                && snapshot
                    .approvals
                    .iter()
                    .any(|approval| approval.decision == ApprovalDecision::Pending)
        })
        .await;
    let pending: Vec<ApprovalId> = asked
        .approvals
        .iter()
        .filter(|approval| approval.decision == ApprovalDecision::Pending)
        .map(|approval| approval.approval_id)
        .collect();
    harness.core.decide(pending[0], true).await;
    let settled = harness
        .until(|snapshot| snapshot.actions[1].state.is_terminal())
        .await;
    assert_eq!(settled.actions[1].state, ActionState::Succeeded);
    // the user's word, neither checked against the screen nor merely claimed
    assert_eq!(
        settled.actions[1].success_evidence,
        Some(SuccessEvidence::UserConfirmed {
            summary: "the lamp is on".to_owned()
        })
    );
    assert_eq!(
        settled.task.unwrap().state,
        TaskState::Completed,
        "the user's agreement is what ends the task"
    );
    // saying it is done touches nothing, and neither does agreeing
    assert_eq!(
        harness.dispatches(),
        [] as [skydive_desktop::DispatchRecord; 0]
    );
    let log = harness.log().await;
    assert_eq!(
        names(&log)
            .iter()
            .filter(|name| **name == "approval_requested")
            .count(),
        2,
        "asked once per claim"
    );
    assert_walks_are_legal(&log);
}

/// Where the policy takes the model's word, a done action ends the task on it.
#[tokio::test(start_paused = true)]
async fn where_the_policy_takes_the_models_word_the_task_ends_on_it() {
    let clock = Arc::new(VirtualClock::new());
    let tapped = TappedDesktop::new(clock.clone());
    let config = CoreConfig {
        accept_model_claimed_success: true,
        ..CoreConfig::default()
    };
    let mut harness = Harness::launch(
        Core::new(clock.clone())
            .desktop(tapped.clone())
            .probe(probe())
            .config(config),
        tapped,
        clock,
    )
    .await;
    let frame = harness.start_task("switch the lamp on").await;
    harness
        .propose(
            ProposedKind::Done {
                summary: "the lamp is on".to_owned(),
            },
            frame.meta.frame_id,
            None,
        )
        .await;
    let settled = harness.first_action_settled().await;
    assert_eq!(settled.state, ActionState::Succeeded);
    assert!(
        matches!(
            settled.success_evidence,
            Some(SuccessEvidence::ModelClaimed { .. })
        ),
        "and it is recorded as the model's word"
    );
    assert!(settled.approval_id.is_none(), "nobody was asked");
    assert_eq!(
        harness
            .core
            .snapshot()
            .await
            .task
            .as_ref()
            .map(|task| task.state),
        Some(TaskState::Completed)
    );
}

/// A completion question is a question. Stop ends it like any other: the claim
/// is cancelled, not agreed to, and the task is parked for the user (§8.4).
#[tokio::test(start_paused = true)]
async fn a_completion_question_ends_with_stop_like_any_other_question() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    let frame = harness.start_task("switch the lamp on").await;
    harness
        .propose(
            ProposedKind::Done {
                summary: "the lamp is on".to_owned(),
            },
            frame.meta.frame_id,
            None,
        )
        .await;
    harness
        .until(|snapshot| snapshot.actions[0].state == ActionState::AwaitingApproval)
        .await;

    harness.core.stop("the user stopped it").await;
    let stopped = harness
        .until(|snapshot| snapshot.actions[0].state.is_terminal())
        .await;
    assert_eq!(stopped.actions[0].state, ActionState::Cancelled);
    assert!(stopped.actions[0].success_evidence.is_none());
    assert_eq!(
        stopped.task.as_ref().map(|task| task.state),
        Some(TaskState::PausedByUser)
    );
    assert!(
        stopped
            .approvals
            .iter()
            .all(|approval| approval.decision != ApprovalDecision::Pending),
        "no question is left open"
    );

    // an answer that comes after the stop agrees to nothing
    let approval_id = stopped.approvals[0].approval_id;
    harness.core.decide(approval_id, true).await;
    harness.pass_time(100).await;
    let after = harness.core.snapshot().await;
    assert_eq!(after.actions[0].state, ActionState::Cancelled);
    assert_ne!(
        after.task.as_ref().map(|task| task.state),
        Some(TaskState::Completed)
    );
    assert_eq!(
        harness.dispatches(),
        [] as [skydive_desktop::DispatchRecord; 0]
    );
    assert_walks_are_legal(&harness.log().await);
}

/// An approval that nobody answers goes stale on its own clock, and the action
/// with it: nothing is approved by waiting (design §8.4).
#[tokio::test(start_paused = true)]
async fn an_approval_nobody_answers_expires_on_its_own_clock() {
    let clock = Arc::new(VirtualClock::new());
    let tapped = TappedDesktop::new(clock.clone());
    let mut config = CoreConfig::default();
    config.risk.allow_unknown_risk_in_sandbox = true;
    let core = Core::new(clock.clone())
        .desktop(tapped.clone())
        .probe(Arc::new(skydive_action::NoProbe))
        .config(config);
    let mut harness = Harness::launch(core, tapped, clock).await;
    let frame = harness.start_task("switch the lamp on").await;
    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    harness
        .until(|snapshot| !snapshot.approvals.is_empty())
        .await;

    harness.pass_time(31_000).await;
    let expired = harness
        .until(|snapshot| snapshot.actions[0].state.is_terminal())
        .await;
    assert_eq!(expired.actions[0].state, ActionState::Expired);
    assert_eq!(
        expired.actions[0]
            .failure
            .as_ref()
            .map(|failure| failure.code),
        Some(FailureCode::ApprovalExpired)
    );
    assert!(matches!(
        expired.approvals[0].decision_source,
        Some(DecisionSource::Policy)
    ));
    assert!(matches!(
        expired.approvals[0].decision,
        ApprovalDecision::Denied
    ));
    assert_eq!(
        harness.dispatches(),
        [] as [skydive_desktop::DispatchRecord; 0]
    );
    // and it is the user's to ask again, not the core's to assume
    harness
        .core
        .decide(expired.approvals[0].approval_id, true)
        .await;
    harness.pass_time(100).await;
    assert_eq!(
        harness.dispatches(),
        [] as [skydive_desktop::DispatchRecord; 0]
    );
}

/// The executor's last read refuses a permit that expired, like one for a closed
/// gate. That refusal ends the action: nothing reached the OS, and the record says
/// so (design §7.6). It must not leave it in `Dispatching`, where nothing is in
/// flight and recovery would later call it `Unknown`.
#[tokio::test(start_paused = true)]
async fn a_permit_that_expires_before_its_last_read_ends_the_action() {
    let clock = Arc::new(VirtualClock::new());
    let tapped = TappedDesktop::new(clock.clone());
    let config = CoreConfig {
        permit_ttl_ms: 20,
        ..CoreConfig::default()
    };
    let mut harness = Harness::launch(
        Core::new(clock.clone())
            .desktop(tapped.clone())
            .probe(probe())
            .config(config),
        tapped,
        clock,
    )
    .await;
    let frame = harness.start_task("switch the lamp on").await;
    // Every write is slow, as a disk can be, until the permit's audit record is
    // with storage; then the clock does not wait for it.
    harness.core.faults().stall_every_write_by_ms(300);
    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    harness
        .until(|snapshot| {
            snapshot.actions[0].state == ActionState::Dispatching
                && snapshot.writes_sent > snapshot.writes_acknowledged
        })
        .await;
    harness.pass_time(200).await;
    let refused = harness
        .until(|snapshot| snapshot.actions[0].state.is_terminal())
        .await;
    harness.core.faults().clear();
    assert_eq!(refused.actions[0].state, ActionState::Cancelled);
    assert_eq!(
        refused.actions[0]
            .failure
            .as_ref()
            .map(|failure| failure.code),
        Some(FailureCode::Expired)
    );
    assert_eq!(
        harness.dispatches(),
        [] as [skydive_desktop::DispatchRecord; 0],
        "nothing reached the desktop"
    );
    assert!(harness.desktop.held().is_empty());
    assert_eq!(refused.open_ledger_entries, 0);
    let log = harness.log().await;
    assert!(names(&log).contains(&"permit_refused"));
    assert!(!names(&log).contains(&"dispatch_started"));
    assert_walks_are_legal(&log);

    // the task goes on: what follows is a new action, on a new basis
    let frame = harness.newest_frame().await;
    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    let next = harness
        .until(|snapshot| snapshot.actions.len() == 2 && snapshot.actions[1].state.is_terminal())
        .await;
    assert_eq!(next.actions[1].state, ActionState::Succeeded);
}

/// An action whose basis the gateway inferred is checked against a fresh frame first.
#[tokio::test(start_paused = true)]
async fn an_inferred_basis_is_looked_at_again_before_the_permit() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    let frame = harness.start_task("switch the lamp on").await;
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
    let waiting = harness
        .until(|snapshot| {
            snapshot
                .actions
                .first()
                .is_some_and(|action| action.state == ActionState::Ready)
        })
        .await;
    let action_id = waiting.actions[0].action_id;

    // while the core waits for its frame, the widget changes under the action's feet
    let permit = DispatchPermit {
        permit_id: PermitId::new(),
        action_id: ActionId::new(),
        session_id: harness.core.session_id(),
        task_id: TaskId::new(),
        generation: Generation(0),
        model_epoch: ModelEpoch(0),
        action_hash: ActionHash([0; 32]),
        issued_mono_ns: 0,
        expires_mono_ns: u64::MAX,
    };
    let (x, y) = LAMP;
    let _ = harness
        .desktop
        .dispatch(
            &permit,
            &skydive_desktop::ExecutableCommand::MovePointer { x, y },
        )
        .await;
    let _ = harness
        .desktop
        .dispatch(
            &permit,
            &skydive_desktop::ExecutableCommand::Button {
                button: 1,
                pressed: true,
            },
        )
        .await;
    let _ = harness
        .desktop
        .dispatch(
            &permit,
            &skydive_desktop::ExecutableCommand::Button {
                button: 1,
                pressed: false,
            },
        )
        .await;

    harness.tapped.release();
    let rejected = harness
        .until(|snapshot| snapshot.actions[0].state.is_terminal())
        .await;
    assert_eq!(rejected.actions[0].state, ActionState::Rejected);
    assert_eq!(
        rejected.actions[0]
            .failure
            .as_ref()
            .map(|failure| failure.code),
        Some(FailureCode::PreconditionFailed)
    );
    assert!(
        harness.desktop.dispatches_for(&action_id).is_empty(),
        "the core's action never reached the desktop"
    );
    assert_eq!(
        harness.dispatches().len(),
        3,
        "only the three sub-operations the test itself injected"
    );
}

/// A basis the core cannot vouch for is refused before anything else is looked at.
#[tokio::test(start_paused = true)]
async fn a_stale_or_unknown_basis_is_refused() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    let frame = harness.start_task("switch the lamp on").await;
    let (kind, expected) = click(LAMP);

    harness
        .propose(kind.clone(), FrameId(9_999), Some(expected.clone()))
        .await;
    harness
        .until(|snapshot| snapshot.counters.proposals_rejected == 1)
        .await;

    harness.pass_time(1_500).await;
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    let refused = harness
        .until(|snapshot| snapshot.counters.proposals_rejected == 2)
        .await;
    assert_eq!(refused.actions, [] as [skydive_protocol::Action; 0]);
    let reasons: Vec<String> = harness
        .log()
        .await
        .iter()
        .filter_map(|event| match &event.payload {
            CoreEvent::ProposalRejected { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(reasons[0], "frame 9999 is not known to this session");
    assert!(
        reasons[1].starts_with("frame 2 is 15")
            && reasons[1].ends_with("ms old; a basis may be at most 1000 ms old"),
        "{}",
        reasons[1]
    );
}

/// An executor that dies mid-action leaves the button down; the core stops
/// itself and says so, and a later clean stop still closes the session.
#[tokio::test(start_paused = true)]
async fn an_executor_that_dies_stops_the_core_and_the_session_can_still_be_closed() {
    let clock = Arc::new(VirtualClock::new());
    let tapped = TappedDesktop::new(clock.clone());
    let dying = ExecutorConfig {
        crash: Some(CrashPoint {
            action: None,
            after_sub_ops: 2,
        }),
    };
    let mut harness = Harness::launch(
        Core::new(clock.clone())
            .desktop(tapped.clone())
            .probe(probe())
            .executor_config(dying),
        tapped,
        clock,
    )
    .await;
    let frame = harness.start_task("switch the lamp on").await;
    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    let died = harness
        .until(|snapshot| snapshot.session.degraded_mode == DegradedMode::SafeStopped)
        .await;
    assert_eq!(died.actions[0].state, ActionState::Dispatching);
    assert_eq!(died.open_ledger_entries, 2);

    let storage = harness.core.storage().clone();
    harness.core.clone().shutdown().await;
    let log = storage.events_from(1).await.unwrap();
    assert!(matches!(
        log.last().unwrap().payload,
        CoreEvent::SessionStopped
    ));
    assert!(names(&log).contains(&"session_started"));
}

/// The harness's own promise, on which the tests above rely: a wait does not let
/// the paused clock outrun the disk. A permit lives for `permit_ttl_ms` from its
/// issue, and its audit record must be durable before it leaves the core (§11.3).
/// On a disk slower than the clock, a wait that kept time moving would spend the
/// permit's life before the executor ever read it.
#[tokio::test(start_paused = true)]
async fn a_wait_does_not_let_the_clock_outrun_a_slow_disk() {
    let clock = Arc::new(VirtualClock::new());
    let tapped = TappedDesktop::new(clock.clone());
    let config = CoreConfig {
        permit_ttl_ms: 50,
        ..CoreConfig::default()
    };
    let mut harness = Harness::launch(
        Core::new(clock.clone())
            .desktop(tapped.clone())
            .probe(probe())
            .config(config),
        tapped,
        clock,
    )
    .await;
    let frame = harness.start_task("switch the lamp on").await;
    // a tenth of a second of real time for every write, where a permit lives for 50 ms
    harness.core.faults().stall_every_write_by_ms(100);
    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;
    let settled = harness.first_action_settled().await;
    harness.core.faults().clear();
    assert_eq!(
        settled.state,
        ActionState::Succeeded,
        "the permit reached the executor while it was still valid"
    );
    assert_eq!(harness.dispatches().len(), 3);
}

/// A clock for the process that comes after a stop.
fn next_boot() -> Arc<VirtualClock> {
    Arc::new(VirtualClock::with_boot_id("next-boot".to_owned()))
}

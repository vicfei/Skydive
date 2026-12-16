//! Typed text goes to whatever has keyboard focus. So the core has to know
//! what that is before it may class the action, and it may only let the text
//! go while that is still true (design §7.5, §7.7, §7.9).

mod common;

use common::*;
use skydive_core::Core;
use skydive_protocol::*;
use std::sync::Arc;

fn typing(text: &str) -> (ProposedKind, Option<ExpectedEffect>) {
    (
        ProposedKind::Type {
            text: text.to_owned(),
            input_mode: TextInputMode::Keystroke,
        },
        Some(ExpectedEffect::TextPresent {
            region: None,
            text: text.to_owned(),
        }),
    )
}

/// A core that can say what has focus in the virtual desktop.
async fn start(clock: Arc<VirtualClock>, secure: bool) -> Harness {
    let tapped = TappedDesktop::new(clock.clone());
    Harness::launch(
        Core::new(clock.clone())
            .desktop(tapped.clone())
            .probe(focus_probe(secure)),
        tapped,
        clock,
    )
    .await
}

/// The evidence the core recorded for the first action.
fn evidence_of(action: &Action) -> RiskEvidence {
    action.risk_evidence.clone()
}

#[tokio::test(start_paused = true)]
async fn text_is_classified_from_what_has_focus() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = start(clock, false).await;
    let frame = harness.start_task("type hello into Message").await;
    let (kind, expected) = typing("hello");
    harness.propose(kind, frame.meta.frame_id, expected).await;

    // medium risk on evidence, under the default policy: that means asking
    let waiting = harness
        .until(|snapshot| !snapshot.approvals.is_empty())
        .await;
    assert_eq!(waiting.actions[0].state, ActionState::AwaitingApproval);
    assert_eq!(waiting.actions[0].risk, RiskLevel::Medium);
    assert_eq!(
        evidence_of(&waiting.actions[0]),
        RiskEvidence::Semantic {
            provider: "virtual-accessibility".to_owned(),
            role: "entry".to_owned(),
            name: "Message".to_owned(),
        }
    );
    assert_eq!(
        waiting.actions[0]
            .preconditions
            .expected_focus_id
            .as_deref(),
        Some("test-app-main"),
        "the action is bound to the focus it was classified against"
    );
    assert!(
        harness.dispatches().is_empty(),
        "nothing happens while the question is open"
    );

    harness
        .core
        .decide(waiting.approvals[0].approval_id, true)
        .await;
    let done = harness.first_action_settled().await;
    assert_eq!(done.state, ActionState::Succeeded);
    assert!(
        matches!(
            done.success_evidence,
            Some(SuccessEvidence::MachineChecked { .. })
        ),
        "the text was found on screen; the model's word was not needed"
    );
    let log = harness.log().await;
    assert_walks_are_legal(&log);
}

/// Waits until the frames on their way to the model report `focus` as having focus.
async fn wait_for_focus(harness: &mut Harness, focus: &str) {
    loop {
        let seen = harness.newest_frame().await;
        if seen.meta.window_snapshot.focus_id.as_deref() == Some(focus) {
            return;
        }
    }
}

/// A proposal the core refuses never becomes an action: there is a rejected
/// proposal in the log, and nothing else.
async fn refuse_reason(harness: &mut Harness) -> String {
    harness
        .until(|snapshot| snapshot.counters.proposals_rejected >= 1)
        .await;
    let log = harness.log().await;
    let event = &log[first(&log, "proposal_rejected")].payload;
    let CoreEvent::ProposalRejected { reason, .. } = event else {
        unreachable!("checked by first()")
    };
    assert!(
        harness.core.snapshot().await.actions.is_empty(),
        "a refused proposal never becomes an action"
    );
    assert!(
        harness.dispatches().is_empty(),
        "a refused proposal dispatches nothing"
    );
    reason.clone()
}

#[tokio::test(start_paused = true)]
async fn text_is_refused_where_a_secure_field_has_focus() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = start(clock, true).await;
    let frame = harness.start_task("type the password again").await;
    let (kind, expected) = typing("hunter2");
    harness.propose(kind, frame.meta.frame_id, expected).await;

    let reason = refuse_reason(&mut harness).await;
    assert!(reason.contains("prohibited"), "{reason}");
    let snapshot = harness.core.snapshot().await;
    assert!(
        snapshot.approvals.is_empty(),
        "a prohibited action is never put to the user as a question"
    );
    assert_eq!(
        snapshot.task.as_ref().map(|task| task.state),
        Some(TaskState::Observing),
        "nothing was blocked: the model may try something else"
    );
}

#[tokio::test(start_paused = true)]
async fn text_without_evidence_about_focus_fails_closed() {
    let clock = Arc::new(VirtualClock::new());
    // the usual harness probe knows what is under a point, but not what has focus
    let mut harness = Harness::start(clock).await;
    let frame = harness.start_task("type hello").await;
    let (kind, expected) = typing("hello");
    harness.propose(kind, frame.meta.frame_id, expected).await;

    let reason = refuse_reason(&mut harness).await;
    assert!(reason.contains("cannot tell"), "{reason}");
    let snapshot = harness.core.snapshot().await;
    assert_eq!(
        snapshot.task.as_ref().map(|task| task.state),
        Some(TaskState::BlockedBySafety)
    );
    assert!(!snapshot.gate.accepting_actions);
}

#[tokio::test(start_paused = true)]
async fn text_does_not_go_where_focus_was_not() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = start(clock, false).await;
    let frame = harness.start_task("type hello into Message").await;
    let (kind, expected) = typing("hello");
    harness.propose(kind, frame.meta.frame_id, expected).await;
    let waiting = harness
        .until(|snapshot| !snapshot.approvals.is_empty())
        .await;

    // while the question is open, the user clicks somewhere else
    harness.tapped.move_focus();
    wait_for_focus(&mut harness, "some-other-control").await;

    harness
        .core
        .decide(waiting.approvals[0].approval_id, true)
        .await;
    let refused = harness.first_action_settled().await;
    assert_eq!(
        refused.state,
        ActionState::Rejected,
        "the evidence said Message; focus says otherwise"
    );
    assert_eq!(
        refused.failure.as_ref().map(|failure| failure.code),
        Some(FailureCode::PreconditionFailed)
    );
    assert!(harness.dispatches().is_empty(), "no OS call was made");
    let snapshot = harness.core.snapshot().await;
    assert_eq!(
        snapshot.task.as_ref().map(|task| task.state),
        Some(TaskState::Observing),
        "the session goes on; the model looks at the screen again"
    );
    let log = harness.log().await;
    assert_eq!(
        names(&log)
            .iter()
            .filter(|name| **name == "dispatch_permit_issued")
            .count(),
        0,
        "no permit existed for text that would have landed somewhere else"
    );
    assert_walks_are_legal(&log);
}

/// A click aims at a point of its own, so focus is not a precondition for it,
/// and the core does not refuse it when focus moves.
#[tokio::test(start_paused = true)]
async fn a_click_does_not_depend_on_what_has_focus() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = start(clock, false).await;
    harness.start_task("switch the lamp on").await;
    harness.tapped.move_focus();
    wait_for_focus(&mut harness, "some-other-control").await;
    let frame = harness.newest_frame().await;
    let (kind, expected) = click(LAMP);
    harness
        .propose(kind, frame.meta.frame_id, Some(expected))
        .await;

    let done = harness.first_action_settled().await;
    assert_eq!(done.state, ActionState::Succeeded, "{:?}", done.failure);
    assert_eq!(done.preconditions.expected_focus_id, None);
    assert_eq!(harness.dispatches().len(), 3);
}

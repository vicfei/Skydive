//! Property tests (design §18.3): random combinations of what can happen to a
//! session, checked against what must always hold.
//!
//! The scripts are deliberately rude: Stop in the middle of a click, the model
//! leaving and coming back, storage failing or stalling, tasks replaced by new
//! ones. None of it may let a voided action through, or leave the desktop
//! holding something, or put a step in the log the state table does not have.

mod common;

use common::*;
use proptest::prelude::*;
use skydive_protocol::*;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

/// One thing that can happen to a session.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// The model names the frame it reasoned about.
    ClickLamp,
    /// The model names no basis; the gateway infers the newest frame.
    ClickInferred,
    /// A click on a control called "Send": high risk, never allowed.
    ClickSend,
    Pause(u64),
    Stop,
    Takeover,
    Resume,
    NewTask,
    Disconnect,
    Reconnect,
    StorageFails,
    StorageStalls(u64),
    StorageHeals,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        10 => Just(Step::ClickLamp),
        6 => Just(Step::ClickInferred),
        4 => Just(Step::ClickSend),
        8 => (0u64..120).prop_map(Step::Pause),
        6 => Just(Step::Stop),
        4 => Just(Step::Takeover),
        5 => Just(Step::Resume),
        3 => Just(Step::NewTask),
        3 => Just(Step::Disconnect),
        3 => Just(Step::Reconnect),
        4 => Just(Step::StorageFails),
        2 => (10u64..40).prop_map(Step::StorageStalls),
        4 => Just(Step::StorageHeals),
    ]
}

fn script() -> impl Strategy<Value = Vec<Step>> {
    prop::collection::vec(step(), 4..28)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    #[test]
    fn nothing_forbidden_happens_in_any_session(script in script()) {
        // every case gets its own paused clock
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().unwrap();
        let (log, dispatches, held, actions) = runtime.block_on(run(script)).map_err(|case| TestCaseError::fail(case.as_str().to_owned()))?;
        check(&log, &dispatches, &held, &actions).map_err(TestCaseError::fail)?;
    }
}

type Checked = Result<
    (
        Vec<EventEnvelope>,
        Vec<skydive_desktop::DispatchRecord>,
        BTreeSet<InputStateKind>,
        Vec<Action>,
    ),
    String,
>;

/// Plays a script on a real core, then shuts the session down cleanly.
async fn run(script: Vec<Step>) -> Checked {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    let first = harness.start_task("switch the lamp on").await;
    let mut last_frame = first.meta.frame_id;
    let storage = harness.core.storage().clone();

    for step in &script {
        let (kind, expected) = match step {
            Step::ClickSend => click(SEND),
            _ => click(LAMP),
        };
        match step {
            Step::ClickInferred => {
                let connection = harness.connection.clone();
                harness
                    .propose_on(
                        kind,
                        ProposalBasis::Unspecified,
                        Some(expected),
                        &connection,
                        Some(last_frame),
                    )
                    .await;
            }
            Step::ClickLamp | Step::ClickSend => {
                harness.propose(kind, last_frame, Some(expected)).await;
            }
            Step::Pause(ms) => {
                harness.pass_time(*ms).await;
                if let Some(frame) = harness.take_queued_frames() {
                    last_frame = frame.meta.frame_id;
                }
            }
            Step::Stop => harness.core.stop("the user pressed Stop").await,
            Step::Takeover => harness.core.takeover("the user moved the mouse").await,
            Step::Resume => harness.core.resume().await,
            Step::NewTask => harness.core.start_task("now do it again").await,
            Step::Disconnect => harness.disconnect("the model process exited").await,
            Step::Reconnect => harness.connect().await,
            Step::StorageFails => harness.core.faults().fail_next(1),
            Step::StorageStalls(ms) => harness.core.faults().stall_every_write_by_ms(*ms),
            Step::StorageHeals => harness.core.faults().clear(),
        }
    }

    // Wind down: whatever is broken is repaired, whatever is paused is resumed,
    // and the session is stopped the clean way, so nothing may be left open.
    harness.core.faults().clear();
    if !harness.core.snapshot().await.model.connected {
        harness.connect().await;
    }
    harness.core.resume().await;
    harness.pass_time(600).await;
    let desktop = harness.desktop.clone();
    let actions = harness.core.snapshot().await.actions;
    harness.core.clone().shutdown().await;
    let log = storage
        .events_from(1)
        .await
        .map_err(|error| format!("the log could not be read: {error}"))?;
    // whatever the desktop still holds now, the clean stop failed to put back
    Ok((log, desktop.dispatches(), desktop.held(), actions))
}

/// Everything that must hold, whatever happened.
fn check(
    log: &[EventEnvelope],
    dispatches: &[skydive_desktop::DispatchRecord],
    held: &BTreeSet<InputStateKind>,
    actions_at_end: &[Action],
) -> Result<(), String> {
    let fail = |what: String| Err(what);
    let mut states: HashMap<ActionId, ActionState> = HashMap::new();
    let mut created_at: HashMap<ActionId, usize> = HashMap::new();
    let mut actions: HashMap<ActionId, Action> = HashMap::new();
    let mut permits: HashMap<ActionId, usize> = HashMap::new();
    let mut starts: HashMap<ActionId, usize> = HashMap::new();
    let mut completions: HashMap<ActionId, usize> = HashMap::new();
    let mut approvals_allowed: HashMap<ActionId, Vec<usize>> = HashMap::new();

    for (index, event) in log.iter().enumerate() {
        match &event.payload {
            CoreEvent::ActionCreated { action } => {
                if states
                    .insert(action.action_id, ActionState::Proposed)
                    .is_some()
                {
                    return fail(format!("action {} is created twice", action.action_id));
                }
                created_at.insert(action.action_id, index);
                actions.insert(action.action_id, action.clone());
            }
            CoreEvent::ActionStateChanged {
                action_id,
                from,
                to,
                ..
            } => {
                if states.get(action_id) != Some(from) {
                    return fail(format!(
                        "action {action_id} was not in {from} before moving to {to}"
                    ));
                }
                let legal = skydive_action::TABLE
                    .iter()
                    .any(|(table_from, _, table_to)| table_from == from && table_to == to);
                if !legal {
                    return fail(format!("the state table has no edge {from} -> {to}"));
                }
                states.insert(*action_id, *to);
            }
            CoreEvent::ApprovalDecided {
                action_id,
                allow: true,
                ..
            } => {
                approvals_allowed.entry(*action_id).or_default().push(index);
            }
            CoreEvent::DispatchPermitIssued { action_id, .. } => {
                *permits.entry(*action_id).or_default() = index;
                let action = &actions[action_id];
                // no permit for a generation the user has moved past
                if event.generation != Some(action.context.generation) {
                    return fail(format!(
                        "action {action_id} of generation {:?} got a permit in generation {:?}",
                        action.context.generation, event.generation
                    ));
                }
                // nothing risky is dispatched without an approval
                let approved = approvals_allowed
                    .get(action_id)
                    .is_some_and(|at| at.iter().any(|at| *at < index));
                match action.risk {
                    RiskLevel::None | RiskLevel::Low => {}
                    RiskLevel::Medium | RiskLevel::High if approved => {}
                    _ => {
                        return fail(format!(
                            "action {action_id} at risk {:?} got a permit without an approval",
                            action.risk
                        ))
                    }
                }
            }
            CoreEvent::DispatchStarted { action_id } => {
                let Some(permit) = permits.get(action_id).copied() else {
                    return fail(format!("action {action_id} started without a permit"));
                };
                if permit > index {
                    return fail(format!("action {action_id} started before its permit"));
                }
                if starts.insert(*action_id, index).is_some() {
                    return fail(format!("action {action_id} dispatched twice"));
                }
            }
            CoreEvent::DispatchCompleted { action_id } => {
                if starts.get(action_id).is_none_or(|start| *start > index) {
                    return fail(format!(
                        "action {action_id} completed without having started"
                    ));
                }
                if completions.insert(*action_id, index).is_some() {
                    return fail(format!("action {action_id} completed twice"));
                }
            }
            _ => {}
        }
    }

    // what reached the desktop is what the log says reached it, and only that
    let recorded: BTreeMap<ActionId, Vec<skydive_desktop::ExecutableCommand>> = dispatches
        .iter()
        .fold(BTreeMap::new(), |mut by_action, record| {
            by_action
                .entry(record.action_id)
                .or_default()
                .push(record.command.clone());
            by_action
        });
    for (action_id, commands) in &recorded {
        if !starts.contains_key(action_id) {
            return fail(format!(
                "action {action_id} reached the desktop without a dispatch on record"
            ));
        }
        let plan: Vec<skydive_desktop::ExecutableCommand> =
            skydive_desktop::plan(&actions[action_id].kind)
                .into_iter()
                .map(|op| op.command)
                .collect();
        let is_prefix = commands.len() <= plan.len()
            && commands.iter().zip(&plan).all(|(got, want)| got == want);
        if !is_prefix {
            return fail(format!(
                "action {action_id} received sub-operations that are not its own plan's prefix"
            ));
        }
        if completions.contains_key(action_id) && commands.len() != plan.len() {
            return fail(format!("action {action_id} is recorded as completed but the desktop received less than its plan"));
        }
    }
    for action_id in starts.keys() {
        if !recorded.contains_key(action_id) {
            return fail(format!(
                "action {action_id} is recorded as dispatched but the desktop received nothing"
            ));
        }
    }

    // every terminal state can explain how it was entered: a reason for not
    // having worked out, or evidence that it did
    for action in actions_at_end {
        let explained = match action.state {
            ActionState::Succeeded => action.success_evidence.is_some(),
            ActionState::Observed => true,
            state if state.is_terminal() => action.failure.is_some(),
            _ => true,
        };
        if !explained {
            return fail(format!(
                "action {} ended {:?} with neither a reason nor evidence",
                action.action_id, action.state
            ));
        }
    }

    // after a completed stop, no ledger entry is left open
    if !held.is_empty() {
        return fail(format!(
            "the desktop is still holding {held:?} after a clean stop"
        ));
    }
    let open = log
        .iter()
        .filter(|event| matches!(event.payload, CoreEvent::InputStateOpened { .. }))
        .count();
    let closed = log
        .iter()
        .filter(|event| matches!(event.payload, CoreEvent::InputStateRestored { .. }))
        .count();
    if closed < open {
        return fail(format!(
            "{open} ledger entries were opened but only {closed} are closed on record"
        ));
    }

    // the log has no holes
    let seqs: Vec<u64> = log.iter().map(|event| event.event_seq.0).collect();
    if seqs != (1..=log.len() as u64).collect::<Vec<u64>>() {
        return fail("the log has a hole".to_owned());
    }
    Ok(())
}

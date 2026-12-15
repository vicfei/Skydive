//! Deterministic replay of the authoritative event log (design §10.5, §14.4).
//!
//! The log alone must be enough to rebuild what happened. This crate folds the
//! events back into action states and regenerates the sub-operations that
//! reached the desktop, so a test can compare the rebuild with what the live
//! system actually did.

use skydive_desktop::{DispatchRecord, ExecutableCommand};
use skydive_protocol::{ActionId, ActionKind, ActionState, CoreEvent, EventEnvelope};
use std::collections::BTreeMap;

/// An action as the log alone rebuilds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebuiltAction {
    pub action_id: ActionId,
    pub kind: ActionKind,
    pub state: ActionState,
}

/// The state the log rebuilds to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rebuilt {
    pub actions: BTreeMap<ActionId, RebuiltAction>,
    pub permits_refused: Vec<ActionId>,
    pub generation: Option<u64>,
    pub model_epoch: Option<u64>,
    pub events_seen: usize,
}

/// Folds the events, in order, into the states they produce.
pub fn fold(events: &[EventEnvelope]) -> Rebuilt {
    let mut rebuilt = Rebuilt::default();
    for event in events {
        rebuilt.events_seen += 1;
        match &event.payload {
            CoreEvent::ActionCreated { action } => {
                rebuilt.actions.insert(
                    action.action_id,
                    RebuiltAction {
                        action_id: action.action_id,
                        kind: action.kind.clone(),
                        state: action.state,
                    },
                );
            }
            CoreEvent::ActionStateChanged { action_id, to, .. } => {
                if let Some(action) = rebuilt.actions.get_mut(action_id) {
                    action.state = *to;
                }
            }
            CoreEvent::PermitRefused { action_id, .. } => rebuilt.permits_refused.push(*action_id),
            CoreEvent::GenerationAdvanced { new, .. } => rebuilt.generation = Some(*new),
            CoreEvent::ModelEpochAdvanced { new, .. } => rebuilt.model_epoch = Some(*new),
            _ => {}
        }
    }
    rebuilt
}

/// The sub-operations the log says reached the desktop, in order.
///
/// A `DispatchStarted` without a matching `DispatchCompleted` means the
/// executor died part-way; its sub-operations are not claimed.
pub fn commands_from_log(events: &[EventEnvelope]) -> Vec<(ActionId, ExecutableCommand)> {
    let mut kinds = BTreeMap::new();
    for event in events {
        if let CoreEvent::ActionCreated { action } = &event.payload {
            kinds.insert(action.action_id, action.kind.clone());
        }
    }
    events
        .iter()
        .filter_map(|event| match &event.payload {
            CoreEvent::DispatchCompleted { action_id } => Some(action_id),
            _ => None,
        })
        .filter_map(|action_id| kinds.get(action_id).map(|kind| (*action_id, kind)))
        .flat_map(|(action_id, kind)| {
            skydive_desktop::plan(kind)
                .into_iter()
                .map(move |op| (action_id, op.command))
        })
        .collect()
}

/// How a replay diverged from the run it is checked against.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReplayDivergence {
    #[error("the log implies {expected} sub-operations, the desktop received {actual}")]
    Length { expected: usize, actual: usize },
    #[error("sub-operation {index} differs: log says {expected:?}, desktop received {actual:?}")]
    Command {
        index: usize,
        expected: String,
        actual: String,
    },
    #[error("action {action_id} ended {rebuilt} in the log but {live} in the live run")]
    State {
        action_id: String,
        rebuilt: ActionState,
        live: ActionState,
    },
    #[error("the live run has {count} action(s) the log knows nothing about")]
    UnknownLiveActions { count: usize },
}

/// Compares the sub-operations the log implies with what the desktop recorded.
pub fn compare_commands(
    from_log: &[(ActionId, ExecutableCommand)],
    recorded: &[DispatchRecord],
) -> Result<(), ReplayDivergence> {
    if from_log.len() != recorded.len() {
        return Err(ReplayDivergence::Length {
            expected: from_log.len(),
            actual: recorded.len(),
        });
    }
    for (index, ((expected_id, expected), actual)) in from_log.iter().zip(recorded).enumerate() {
        if expected_id != &actual.action_id || expected != &actual.command {
            return Err(ReplayDivergence::Command {
                index,
                expected: format!("{expected_id} {expected:?}"),
                actual: format!("{} {:?}", actual.action_id, actual.command),
            });
        }
    }
    Ok(())
}

/// Compares rebuilt action states with the live run's states.
pub fn compare_states(
    rebuilt: &Rebuilt,
    live: &BTreeMap<ActionId, ActionState>,
) -> Result<(), ReplayDivergence> {
    let unknown = live
        .keys()
        .filter(|id| !rebuilt.actions.contains_key(*id))
        .count();
    if unknown > 0 {
        return Err(ReplayDivergence::UnknownLiveActions { count: unknown });
    }
    for (action_id, state) in live {
        let Some(action) = rebuilt.actions.get(action_id) else {
            continue;
        };
        if action.state != *state {
            return Err(ReplayDivergence::State {
                action_id: action_id.to_string(),
                rebuilt: action.state,
                live: *state,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use skydive_protocol::{
        ActorId, EventId, EventSeq, Generation, ModelEpoch, MouseButton, NormCoord, Region,
        SessionId, Target, TraceId,
    };

    fn envelope(seq: u64, payload: CoreEvent) -> EventEnvelope {
        EventEnvelope {
            event_id: EventId::new(),
            event_seq: EventSeq(seq),
            session_id: SessionId::new(),
            task_id: None,
            generation: Some(Generation(1)),
            model_epoch: Some(ModelEpoch(1)),
            monotonic_ns: seq,
            wall_time_ns: 0,
            trace_id: TraceId::new(),
            causation_id: None,
            correlation_id: None,
            actor: ActorId::Core,
            schema_version: 1,
            payload,
        }
    }

    fn click() -> ActionKind {
        ActionKind::Click {
            target: Target {
                space: skydive_protocol::CoordinateSpace::FullDisplayNormalized,
                x: NormCoord::new(500).unwrap(),
                y: NormCoord::new(500).unwrap(),
                display_id: 0,
                window_id: None,
                capture_rect: Region::new(0, 0, 1000, 1000),
                base_frame_id: skydive_protocol::FrameId(1),
                target_region: Some(Region::new(480, 480, 40, 40)),
                accessibility_ref: None,
            },
            button: MouseButton::Left,
        }
    }

    #[test]
    fn the_log_rebuilds_states_and_sub_operations() {
        let id = ActionId::new();
        let action = Action {
            action_id: id,
            proposal_id: "p".into(),
            context: context(),
            preconditions: preconditions(),
            kind: click(),
            risk: skydive_protocol::RiskLevel::Low,
            risk_evidence: skydive_protocol::RiskEvidence::Policy {
                rule: "test".into(),
            },
            side_effect: skydive_protocol::SideEffectClass::ExternalEffect,
            state: ActionState::Validated,
            action_hash: skydive_protocol::ActionHash([0; 32]),
            dedupe_key: None,
            approval_id: None,
            created_mono_ns: 0,
            updated_mono_ns: 0,
            dispatch_started_mono_ns: None,
            dispatched_mono_ns: None,
            post_frame_id: None,
            success_evidence: None,
            failure: None,
        };
        let events = vec![
            envelope(1, CoreEvent::ActionCreated { action }),
            envelope(
                2,
                CoreEvent::ActionStateChanged {
                    action_id: id,
                    from: ActionState::Validated,
                    to: ActionState::Ready,
                },
            ),
            envelope(
                3,
                CoreEvent::ActionStateChanged {
                    action_id: id,
                    from: ActionState::Ready,
                    to: ActionState::Dispatching,
                },
            ),
            envelope(4, CoreEvent::DispatchStarted { action_id: id }),
            envelope(5, CoreEvent::DispatchCompleted { action_id: id }),
            envelope(
                6,
                CoreEvent::ActionStateChanged {
                    action_id: id,
                    from: ActionState::Dispatching,
                    to: ActionState::Dispatched,
                },
            ),
        ];
        let rebuilt = fold(&events);
        assert_eq!(rebuilt.actions[&id].state, ActionState::Dispatched);
        let commands = commands_from_log(&events);
        assert_eq!(commands.len(), 3, "move, press, release");
        assert!(commands.iter().all(|(action_id, _)| action_id == &id));

        let recorded: Vec<DispatchRecord> = commands
            .iter()
            .enumerate()
            .map(|(i, (action_id, command))| DispatchRecord {
                action_id: *action_id,
                permit_id: skydive_protocol::PermitId::new(),
                command: command.clone(),
                at_mono_ns: i as u64,
            })
            .collect();
        assert!(compare_commands(&commands, &recorded).is_ok());
        let mut diverged = recorded.clone();
        diverged[1].command = ExecutableCommand::Button {
            button: 3,
            pressed: true,
        };
        assert!(matches!(
            compare_commands(&commands, &diverged),
            Err(ReplayDivergence::Command { index: 1, .. })
        ));
        assert!(matches!(
            compare_commands(&commands, &recorded[..2]),
            Err(ReplayDivergence::Length {
                expected: 3,
                actual: 2
            })
        ));

        let live = BTreeMap::from([(id, ActionState::Succeeded)]);
        assert!(matches!(
            compare_states(&rebuilt, &live),
            Err(ReplayDivergence::State { .. })
        ));
        assert!(compare_states(&rebuilt, &BTreeMap::from([(id, ActionState::Dispatched)])).is_ok());
    }

    #[test]
    fn an_interrupted_dispatch_claims_nothing() {
        let id = ActionId::new();
        let events = vec![envelope(1, CoreEvent::DispatchStarted { action_id: id })];
        assert_eq!(
            commands_from_log(&events),
            [] as [(
                skydive_protocol::ActionId,
                skydive_desktop::ExecutableCommand
            ); 0]
        );
    }

    use skydive_protocol::{Action, ActionContext, ActionPreconditions, ConnectionId, TaskId};

    fn context() -> ActionContext {
        ActionContext {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            generation: Generation(1),
            model_epoch: ModelEpoch(1),
            base_frame_id: Some(skydive_protocol::FrameId(1)),
            basis_source: skydive_protocol::ActionBasisSource::ModelDeclared,
            screen_config_id: "cfg".into(),
            connection_id: ConnectionId::new(),
            planner_id: "fast".into(),
        }
    }

    fn preconditions() -> ActionPreconditions {
        ActionPreconditions {
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            generation: Generation(1),
            model_epoch: ModelEpoch(1),
            base_frame_id: Some(skydive_protocol::FrameId(1)),
            basis_source: skydive_protocol::ActionBasisSource::ModelDeclared,
            screen_config_id: "cfg".into(),
            expected_window_id: None,
            expected_focus_id: None,
            max_basis_age_ms: Some(1_000),
            not_before_mono_ns: 0,
            expires_at_mono_ns: u64::MAX,
        }
    }
}

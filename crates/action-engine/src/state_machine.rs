//! The action state machine (design §7.6).
//!
//! The whole machine is one table. Everything else in the system asks this
//! table whether a step is legal, so the document, the tests and the actor
//! cannot drift apart.

use skydive_protocol::ActionState;

/// One legal step of an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Transition {
    /// A proposal passed schema validation and was stamped with its connection identity.
    SchemaAccepted,
    /// Validation, classification or policy refused the action.
    Reject,
    /// An expiry passed before the action could go further.
    Expire,
    /// The action was normalised and bound to its context.
    Validate,
    /// Policy requires an approval.
    NeedApproval,
    /// No approval is needed, or a valid one was given.
    MarkReady,
    /// A permit was issued, in one transaction.
    IssuePermit,
    /// Stop, take-over or a new generation.
    Cancel,
    /// Replaced by a newer plan.
    Supersede,
    /// The OS calls returned (L3).
    Complete,
    /// The action did not take effect.
    Fail,
    /// Recovery found an action that may or may not have reached the OS.
    RecoverUnknown,
    /// A post-action observation was requested.
    RequestObservation,
    /// Evidence was recorded.
    RecordEvidence,
    /// A post-action frame exists and there was nothing to verify.
    MarkObserved,
    /// Timeout or undecidable.
    EffectUndetermined,
    /// Recovery found an action whose effect can no longer be determined.
    RecoverEffectUnknown,
}

impl Transition {
    /// Transitions that only crash recovery may perform.
    pub const fn is_recovery_only(self) -> bool {
        matches!(
            self,
            Transition::RecoverUnknown | Transition::RecoverEffectUnknown
        )
    }
}

/// A step the table does not allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("illegal transition from {from} via {transition:?}")]
pub struct IllegalTransition {
    pub from: ActionState,
    pub transition: Transition,
}

/// The transition table: `(from, transition, to)`.
pub const TABLE: &[(ActionState, Transition, ActionState)] = &[
    (
        ActionState::Proposed,
        Transition::Reject,
        ActionState::Rejected,
    ),
    (
        ActionState::Proposed,
        Transition::Expire,
        ActionState::Expired,
    ),
    (
        ActionState::Proposed,
        Transition::Validate,
        ActionState::Validated,
    ),
    // Stop, take-over or a new generation may reach an action in any undispatched state.
    (
        ActionState::Proposed,
        Transition::Cancel,
        ActionState::Cancelled,
    ),
    (
        ActionState::Validated,
        Transition::Cancel,
        ActionState::Cancelled,
    ),
    (
        ActionState::AwaitingApproval,
        Transition::Cancel,
        ActionState::Cancelled,
    ),
    (
        ActionState::Validated,
        Transition::NeedApproval,
        ActionState::AwaitingApproval,
    ),
    (
        ActionState::Validated,
        Transition::MarkReady,
        ActionState::Ready,
    ),
    (
        ActionState::Validated,
        Transition::Reject,
        ActionState::Rejected,
    ),
    (
        ActionState::Validated,
        Transition::Expire,
        ActionState::Expired,
    ),
    (
        ActionState::AwaitingApproval,
        Transition::MarkReady,
        ActionState::Ready,
    ),
    (
        ActionState::AwaitingApproval,
        Transition::Reject,
        ActionState::Rejected,
    ),
    (
        ActionState::AwaitingApproval,
        Transition::Expire,
        ActionState::Expired,
    ),
    (
        ActionState::Ready,
        Transition::IssuePermit,
        ActionState::Dispatching,
    ),
    (
        ActionState::Ready,
        Transition::Cancel,
        ActionState::Cancelled,
    ),
    (
        ActionState::Ready,
        Transition::Supersede,
        ActionState::Superseded,
    ),
    (ActionState::Ready, Transition::Expire, ActionState::Expired),
    // The pre-dispatch audit record could not be persisted (I8).
    (ActionState::Ready, Transition::Fail, ActionState::Failed),
    // The core looked at the screen again before the permit and did not find what the action aimed at.
    (
        ActionState::Ready,
        Transition::Reject,
        ActionState::Rejected,
    ),
    (
        ActionState::Dispatching,
        Transition::Complete,
        ActionState::Dispatched,
    ),
    (
        ActionState::Dispatching,
        Transition::Fail,
        ActionState::Failed,
    ),
    // The executor's final checks refused the permit before L2.
    (
        ActionState::Dispatching,
        Transition::Cancel,
        ActionState::Cancelled,
    ),
    (
        ActionState::Dispatching,
        Transition::RecoverUnknown,
        ActionState::Unknown,
    ),
    (
        ActionState::Dispatched,
        Transition::RequestObservation,
        ActionState::Observing,
    ),
    (
        ActionState::Dispatched,
        Transition::RecoverEffectUnknown,
        ActionState::EffectUnknown,
    ),
    (
        ActionState::Observing,
        Transition::RecordEvidence,
        ActionState::Succeeded,
    ),
    (
        ActionState::Observing,
        Transition::MarkObserved,
        ActionState::Observed,
    ),
    (
        ActionState::Observing,
        Transition::Fail,
        ActionState::Failed,
    ),
    (
        ActionState::Observing,
        Transition::EffectUndetermined,
        ActionState::EffectUnknown,
    ),
    (
        ActionState::Observing,
        Transition::RecoverEffectUnknown,
        ActionState::EffectUnknown,
    ),
];

/// The state an action is in when it is created from an accepted proposal.
pub const INITIAL: ActionState = ActionState::Proposed;

/// Applies one transition, if the table allows it.
pub fn step(from: ActionState, transition: Transition) -> Result<ActionState, IllegalTransition> {
    TABLE
        .iter()
        .find(|(f, t, _)| *f == from && *t == transition)
        .map(|(_, _, to)| *to)
        .ok_or(IllegalTransition { from, transition })
}

/// Applies one transition on behalf of the running core. Recovery-only steps are refused here.
pub fn step_live(
    from: ActionState,
    transition: Transition,
) -> Result<ActionState, IllegalTransition> {
    if transition.is_recovery_only() {
        return Err(IllegalTransition { from, transition });
    }
    step(from, transition)
}

/// Where recovery moves an action that was in `state` when the process died (design §11.5).
pub fn recovery_target(state: ActionState) -> Option<(Transition, ActionState)> {
    use ActionState::{
        AwaitingApproval, Cancelled, Dispatched, Dispatching, EffectUnknown, Expired, Failed,
        Observed, Observing, Proposed, Ready, Rejected, Succeeded, Superseded, Unknown, Validated,
    };
    match state {
        Proposed | Validated | Ready => Some((Transition::Cancel, Cancelled)),
        AwaitingApproval => Some((Transition::Expire, Expired)),
        Dispatching => Some((Transition::RecoverUnknown, Unknown)),
        Dispatched | Observing => Some((Transition::RecoverEffectUnknown, EffectUnknown)),
        Succeeded | Observed | Failed | Cancelled | Expired | Rejected | Superseded
        | EffectUnknown | Unknown => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ActionState::*;

    #[test]
    fn every_table_entry_steps_to_its_target() {
        for (from, transition, to) in TABLE {
            assert_eq!(step(*from, *transition).unwrap(), *to);
        }
    }

    #[test]
    fn terminal_states_have_no_exit() {
        for state in ActionState::ALL {
            if state.is_terminal() {
                for (from, transition, _) in TABLE {
                    assert_ne!(
                        *from, *state,
                        "{state} must not have an exit ({transition:?})"
                    );
                }
            }
        }
    }

    #[test]
    fn an_unknown_action_never_becomes_ready() {
        // there is no edge out of Unknown at all, so no transition can revive it
        for transition in [
            Transition::Validate,
            Transition::MarkReady,
            Transition::IssuePermit,
            Transition::Complete,
        ] {
            assert!(step(Unknown, transition).is_err());
        }
    }

    #[test]
    fn cancelled_is_never_followed_by_a_permit() {
        assert!(step(Cancelled, Transition::IssuePermit).is_err());
        assert!(step(Rejected, Transition::IssuePermit).is_err());
        assert!(step(Expired, Transition::IssuePermit).is_err());
    }

    #[test]
    fn the_live_core_cannot_perform_recovery_steps() {
        assert!(step_live(Dispatching, Transition::RecoverUnknown).is_err());
        assert_eq!(
            step(Dispatching, Transition::RecoverUnknown).unwrap(),
            Unknown
        );
    }

    #[test]
    fn the_happy_path_walks_the_documented_states() {
        let path = [
            (Proposed, Transition::Validate),
            (Validated, Transition::MarkReady),
            (Ready, Transition::IssuePermit),
            (Dispatching, Transition::Complete),
            (Dispatched, Transition::RequestObservation),
            (Observing, Transition::RecordEvidence),
        ];
        let mut state = INITIAL;
        for (expected_from, transition) in path {
            assert_eq!(state, expected_from);
            state = step_live(state, transition).unwrap();
        }
        assert_eq!(state, Succeeded);
        assert!(state.is_terminal());
    }

    #[test]
    fn recovery_follows_the_recovery_table() {
        assert_eq!(
            recovery_target(Ready),
            Some((Transition::Cancel, Cancelled))
        );
        assert_eq!(
            recovery_target(AwaitingApproval),
            Some((Transition::Expire, Expired))
        );
        assert_eq!(
            recovery_target(Dispatching),
            Some((Transition::RecoverUnknown, Unknown))
        );
        assert_eq!(
            recovery_target(Observing),
            Some((Transition::RecoverEffectUnknown, EffectUnknown))
        );
        assert_eq!(recovery_target(Succeeded), None);
        for (state, (transition, to)) in ActionState::ALL
            .iter()
            .filter_map(|s| recovery_target(*s).map(|t| (*s, t)))
        {
            assert_eq!(step(state, transition).unwrap(), to);
        }
    }

    #[test]
    fn a_permit_refused_before_l2_ends_as_cancelled() {
        let refused = step_live(Dispatching, Transition::Cancel).unwrap();
        assert_eq!(refused, Cancelled);
        assert!(!refused.may_hold_a_permit());
    }
}

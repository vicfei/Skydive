//! Proposal validation (design §7.1): the schema and bounds check that runs
//! before anything is interpreted.

use skydive_protocol::{
    external_id_is_valid, ActionFailure, FailureCode, KeyChord, ProposalBasis, ProposalLimits,
    ProposedAction, ProposedKind,
};
use std::collections::BTreeSet;

/// Which keys `Key` may press. Everything else is `Prohibited` (design §7.10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyPolicy {
    pub navigation: BTreeSet<String>,
    pub shortcuts: Vec<KeyChord>,
}

impl KeyPolicy {
    pub fn first_release() -> Self {
        let navigation = [
            "Enter",
            "Tab",
            "Escape",
            "Backspace",
            "Up",
            "Down",
            "Left",
            "Right",
            "Home",
            "End",
            "PageUp",
            "PageDown",
            "Delete",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let shortcuts = [
            KeyChord::plain("Tab"),
            KeyChord::with("Tab", skydive_protocol::ModifierSet::SHIFT),
            KeyChord::with("S", skydive_protocol::ModifierSet::CTRL),
            KeyChord::with("Z", skydive_protocol::ModifierSet::CTRL),
            KeyChord::with("A", skydive_protocol::ModifierSet::CTRL),
        ]
        .into_iter()
        .collect();
        Self {
            navigation,
            shortcuts,
        }
    }

    pub fn allows(&self, chord: &KeyChord) -> bool {
        if chord.modifiers == skydive_protocol::ModifierSet::NONE {
            return self.navigation.contains(&chord.key);
        }
        self.shortcuts.contains(chord)
    }
}

const MAX_BASIS_TEXT: usize = 256;
const MAX_FREE_TEXT: usize = 4_000;

/// Checks a proposal against the schema bounds and the key policy.
///
/// This is deliberately dumb: sizes, identifiers, allow-lists. It never looks
/// at screen content, and it never decides whether an action is a good idea.
pub fn validate(
    proposal: &ProposedAction,
    limits: &ProposalLimits,
    keys: &KeyPolicy,
) -> Result<(), ActionFailure> {
    if !external_id_is_valid(&proposal.proposal_id) {
        return Err(ActionFailure::with_detail(
            FailureCode::SchemaInvalid,
            "proposal_id",
        ));
    }
    if !external_id_is_valid(&proposal.planner_id) {
        return Err(ActionFailure::with_detail(
            FailureCode::SchemaInvalid,
            "planner_id",
        ));
    }
    if let Some(text) = &proposal.rationale_summary {
        if text.chars().count() > MAX_FREE_TEXT {
            return Err(ActionFailure::with_detail(
                FailureCode::SchemaInvalid,
                "rationale_summary",
            ));
        }
    }
    if let skydive_protocol::ProposalBasis::NonVisual(basis) = &proposal.basis {
        if basis.trim().is_empty() || basis.len() > MAX_BASIS_TEXT {
            return Err(ActionFailure::with_detail(
                FailureCode::SchemaInvalid,
                "non_visual_basis",
            ));
        }
    }
    if let skydive_protocol::ProposalBasis::Unspecified = proposal.basis {
        // Allowed on the wire: the gateway infers. It must never reach an action unbound.
    }
    if let Some(expiry) = proposal.proposed_expiry_ms {
        if expiry == 0 || expiry > 60_000 {
            return Err(ActionFailure::with_detail(
                FailureCode::SchemaInvalid,
                "proposed_expiry_ms",
            ));
        }
    }
    check_target_and_kind(proposal, limits, keys)
}

fn check_target_and_kind(
    proposal: &ProposedAction,
    limits: &ProposalLimits,
    keys: &KeyPolicy,
) -> Result<(), ActionFailure> {
    use ProposedKind::{Click, Done, Key, Label, Scroll, Type, Wait};
    let check_text = |text: &str, max: usize, what: &str| -> Result<(), ActionFailure> {
        if text.chars().count() > max {
            return Err(ActionFailure::with_detail(FailureCode::SchemaInvalid, what));
        }
        Ok(())
    };
    let check_target =
        |target: &Option<skydive_protocol::ProposalTarget>| -> Result<(), ActionFailure> {
            if let Some(t) = target {
                if let Some(reference) = &t.accessibility_ref {
                    if reference.len() > MAX_BASIS_TEXT {
                        return Err(ActionFailure::with_detail(
                            FailureCode::SchemaInvalid,
                            "accessibility_ref",
                        ));
                    }
                }
            }
            Ok(())
        };
    match &proposal.kind {
        Label { text, target } => {
            check_text(text, limits.max_text_chars, "label text")?;
            check_target(target)
        }
        Click { target, .. } => check_target(&Some(target.clone())),
        Key { target, chord } => {
            check_target(target)?;
            if !keys.allows(chord) {
                return Err(ActionFailure::with_detail(
                    FailureCode::RiskProhibited,
                    format!("key {}", chord.key),
                ));
            }
            Ok(())
        }
        Type { text, .. } => {
            if text.chars().count() > limits.max_type_chars {
                return Err(ActionFailure::with_detail(
                    FailureCode::SchemaInvalid,
                    "type text",
                ));
            }
            // Control characters belong to `Key`, where they are visible and auditable.
            if text.chars().any(|c| c.is_control() && c != ' ') {
                return Err(ActionFailure::with_detail(
                    FailureCode::SchemaInvalid,
                    "control character in type text",
                ));
            }
            Ok(())
        }
        Scroll {
            target,
            delta_x,
            delta_y,
        } => {
            check_target(target)?;
            if delta_x.unsigned_abs() > limits.max_scroll_notches.unsigned_abs()
                || delta_y.unsigned_abs() > limits.max_scroll_notches.unsigned_abs()
            {
                return Err(ActionFailure::with_detail(
                    FailureCode::SchemaInvalid,
                    "scroll delta",
                ));
            }
            if *delta_x == 0 && *delta_y == 0 {
                return Err(ActionFailure::with_detail(
                    FailureCode::SchemaInvalid,
                    "empty scroll",
                ));
            }
            Ok(())
        }
        Wait { duration_ms } => {
            if *duration_ms == 0 || *duration_ms > limits.max_wait_ms {
                return Err(ActionFailure::with_detail(
                    FailureCode::SchemaInvalid,
                    "wait duration",
                ));
            }
            Ok(())
        }
        Done { summary } => check_text(summary, MAX_FREE_TEXT, "done summary"),
    }
}

/// Whether a proposal stated its basis explicitly. An unspecified basis must be
/// inferred by the gateway before it can become an action (design §5.6).
pub fn basis_is_explicit(proposal: &ProposedAction) -> bool {
    !matches!(proposal.basis, ProposalBasis::Unspecified)
}

#[cfg(test)]
mod tests {
    use super::*;
    use skydive_protocol::{MouseButton, NormCoord, ProposalTarget};

    fn target() -> ProposalTarget {
        ProposalTarget {
            space: skydive_protocol::CoordinateSpace::FullDisplayNormalized,
            x: NormCoord::new(500).unwrap(),
            y: NormCoord::new(400).unwrap(),
            accessibility_ref: None,
        }
    }

    fn proposal(kind: ProposedKind) -> ProposedAction {
        ProposedAction {
            proposal_id: "p1".into(),
            planner_id: "fast".into(),
            kind,
            basis: ProposalBasis::Unspecified,
            rationale_summary: None,
            expected_effect: None,
            proposed_expiry_ms: Some(2_000),
            model_risk_hint: None,
        }
    }

    #[test]
    fn a_plain_click_passes() {
        let kind = ProposedKind::Click {
            target: target(),
            button: MouseButton::Left,
        };
        assert!(validate(
            &proposal(kind),
            &ProposalLimits::default(),
            &KeyPolicy::first_release()
        )
        .is_ok());
    }

    #[test]
    fn control_characters_cannot_hide_in_typed_text() {
        let kind = ProposedKind::Type {
            text: "hello\r\n".into(),
            input_mode: skydive_protocol::TextInputMode::Keystroke,
        };
        let err = validate(
            &proposal(kind),
            &ProposalLimits::default(),
            &KeyPolicy::first_release(),
        )
        .unwrap_err();
        assert_eq!(err.code, FailureCode::SchemaInvalid);
    }

    #[test]
    fn keys_outside_the_allow_list_are_prohibited() {
        let allowed = ProposedKind::Key {
            target: None,
            chord: KeyChord::with("S", skydive_protocol::ModifierSet::CTRL),
        };
        assert!(validate(
            &proposal(allowed),
            &ProposalLimits::default(),
            &KeyPolicy::first_release()
        )
        .is_ok());
        let shell = ProposedKind::Key {
            target: None,
            chord: KeyChord::plain("F4"),
        };
        let err = validate(
            &proposal(shell),
            &ProposalLimits::default(),
            &KeyPolicy::first_release(),
        )
        .unwrap_err();
        assert_eq!(err.code, FailureCode::RiskProhibited);
    }

    #[test]
    fn bounds_are_enforced() {
        let (limits, keys) = (ProposalLimits::default(), KeyPolicy::first_release());
        let long = ProposedKind::Type {
            text: "x".repeat(limits.max_type_chars + 1),
            input_mode: skydive_protocol::TextInputMode::Paste,
        };
        assert!(validate(&proposal(long), &limits, &keys).is_err());
        let far = ProposedKind::Scroll {
            target: None,
            delta_x: 0,
            delta_y: limits.max_scroll_notches + 1,
        };
        assert!(validate(&proposal(far), &limits, &keys).is_err());
        let empty = ProposedKind::Scroll {
            target: None,
            delta_x: 0,
            delta_y: 0,
        };
        assert!(validate(&proposal(empty), &limits, &keys).is_err());
        let forever = ProposedKind::Wait {
            duration_ms: limits.max_wait_ms + 1,
        };
        assert!(validate(&proposal(forever), &limits, &keys).is_err());
        let mut bad_id = proposal(ProposedKind::Wait { duration_ms: 10 });
        bad_id.proposal_id = String::new();
        assert!(validate(&bad_id, &limits, &keys).is_err());
    }

    #[test]
    fn an_unspecified_basis_is_flagged_for_inference() {
        let p = proposal(ProposedKind::Wait { duration_ms: 10 });
        assert!(!basis_is_explicit(&p));
    }
}

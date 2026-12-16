//! Between the wire and the domain (design §12.3, §12.5).
//!
//! A wire proposal carries no session, task, generation or epoch, and none is
//! added here: the core binds those. A wire envelope's `model_epoch` is ignored
//! wherever it arrives from (I11).

use skydive_protocol::pb::control::v1 as wire;
use skydive_protocol::pb::control::v1::expected_effect::Kind as EffectKind;
use skydive_protocol::pb::control::v1::proposed_action::Kind as ProposalKind;
use skydive_protocol::*;

/// Turns what a model said on the socket into what the core listens to.
pub fn proposal_from_wire(proposal: &wire::ProposedAction) -> Result<ProposedAction, String> {
    let kind = match proposal.kind.as_ref() {
        None => return Err("the proposal names no action kind".to_owned()),
        Some(ProposalKind::Click(click)) => ProposedKind::Click {
            target: target_from_wire(click.target.as_ref())?,
            button: MouseButton::parse(click.button.as_str())
                .ok_or_else(|| format!("{:?} is not a mouse button", click.button))?,
        },
        Some(ProposalKind::Key(key)) => {
            let chord = key
                .chord
                .as_ref()
                .ok_or_else(|| "a key proposal carries no chord".to_owned())?;
            ProposedKind::Key {
                target: match key.target.as_ref() {
                    Some(target) => Some(target_from_wire(Some(target))?),
                    None => None,
                },
                chord: KeyChord {
                    key: chord.key.clone(),
                    modifiers: modifiers_from_wire(&chord.modifiers)?,
                },
            }
        }
        Some(ProposalKind::Type(text)) => ProposedKind::Type {
            text: text.text.clone(),
            input_mode: TextInputMode::parse(text.input_mode.as_str())
                .ok_or_else(|| format!("{:?} is not a text input mode", text.input_mode))?,
        },
        Some(ProposalKind::Scroll(scroll)) => ProposedKind::Scroll {
            target: match scroll.target.as_ref() {
                Some(target) => Some(target_from_wire(Some(target))?),
                None => None,
            },
            delta_x: scroll.delta_x,
            delta_y: scroll.delta_y,
        },
        Some(ProposalKind::Wait(wait)) => ProposedKind::Wait {
            duration_ms: wait.duration_ms,
        },
        Some(ProposalKind::Label(label)) => ProposedKind::Label {
            text: label.text.clone(),
            target: match label.target.as_ref() {
                Some(target) => Some(target_from_wire(Some(target))?),
                None => None,
            },
        },
        Some(ProposalKind::Done(done)) => ProposedKind::Done {
            summary: done.summary.clone(),
        },
    };
    let basis = match (proposal.frame_ref, proposal.non_visual_basis.as_deref()) {
        (Some(frame_id), _) => ProposalBasis::DeclaredFrame(FrameId(frame_id)),
        (None, Some(why)) => ProposalBasis::NonVisual(why.to_owned()),
        (None, None) => ProposalBasis::Unspecified,
    };
    Ok(ProposedAction {
        proposal_id: proposal.proposal_id.clone(),
        planner_id: proposal.planner_id.clone(),
        kind,
        basis,
        rationale_summary: proposal.rationale_summary.clone(),
        expected_effect: proposal
            .expected_effect
            .as_ref()
            .map(effect_from_wire)
            .transpose()?,
        proposed_expiry_ms: proposal.proposed_expiry_ms,
        model_risk_hint: proposal
            .model_risk_hint
            .as_deref()
            .and_then(RiskLevel::parse),
    })
}

fn target_from_wire(target: Option<&wire::ProposalTarget>) -> Result<ProposalTarget, String> {
    let target = target.ok_or_else(|| "the proposal names no target".to_owned())?;
    let x = coordinate(target.x, 'x')?;
    let y = coordinate(target.y, 'y')?;
    let space = match target.space() {
        wire::CoordinateSpace::FullDisplayNormalized => CoordinateSpace::FullDisplayNormalized,
        wire::CoordinateSpace::WindowNormalized => CoordinateSpace::WindowNormalized,
        wire::CoordinateSpace::AccessibilityElement => CoordinateSpace::AccessibilityElement,
        wire::CoordinateSpace::Unspecified => {
            return Err("the target names no coordinate space".to_owned());
        }
    };
    Ok(ProposalTarget {
        space,
        x,
        y,
        accessibility_ref: (!target.accessibility_ref.is_empty())
            .then(|| target.accessibility_ref.clone()),
    })
}

fn coordinate(value: u32, which: char) -> Result<NormCoord, String> {
    u16::try_from(value)
        .ok()
        .and_then(|value| NormCoord::new(value).ok())
        .ok_or_else(|| format!("the target's {which} is out of range"))
}

fn modifiers_from_wire(names: &[String]) -> Result<ModifierSet, String> {
    let mut set = ModifierSet::NONE;
    for name in names {
        set = match name.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => ModifierSet(set.0 | ModifierSet::CTRL.0),
            "shift" => ModifierSet(set.0 | ModifierSet::SHIFT.0),
            "alt" => ModifierSet(set.0 | ModifierSet::ALT.0),
            "super" | "meta" => ModifierSet(set.0 | ModifierSet::SUPER.0),
            other => return Err(format!("{other:?} is not a modifier")),
        };
    }
    Ok(set)
}

fn region_from_wire(region: &wire::Region) -> Region {
    Region::new(region.x, region.y, region.w, region.h)
}

fn effect_from_wire(effect: &wire::ExpectedEffect) -> Result<ExpectedEffect, String> {
    Ok(match effect.kind.as_ref() {
        None => return Err("the expected effect names nothing".to_owned()),
        Some(EffectKind::RegionChanged(region)) => ExpectedEffect::RegionChanged {
            region: region_from_wire(region),
        },
        Some(EffectKind::WindowChanged(_)) => ExpectedEffect::WindowChanged,
        Some(EffectKind::FocusChanged(expected)) => ExpectedEffect::FocusChanged {
            expected_focus: expected.clone(),
        },
        Some(EffectKind::TextPresent(text)) => ExpectedEffect::TextPresent {
            region: text.region.as_ref().map(region_from_wire),
            text: text.text.clone(),
        },
        Some(EffectKind::NoUnexpectedChange(_)) => ExpectedEffect::NoUnexpectedChange,
        Some(EffectKind::ModelValidationRequired(_)) => ExpectedEffect::ModelValidationRequired,
    })
}

/// What the model said it can do, in the core's words.
pub fn capabilities_from_wire(report: &wire::CapabilityReport) -> ModelCapabilities {
    ModelCapabilities {
        // the wire report says nothing of modes; the core treats every model as one it can talk to at any time
        mode: ModelMode::Duplex,
        adapter_name: report.adapter_name.clone(),
        model_name: report.model_name.clone(),
        streaming_audio_input: report.streaming_audio_input,
        streaming_video_input: report.streaming_video_input,
        simultaneous_audio_video: report.simultaneous_audio_video,
        full_duplex_output: report.full_duplex_output,
        incremental_action_output: report.incremental_action_output,
        barge_in: report.barge_in,
        server_side_vad: report.server_side_vad,
        supports_frame_reference: report.supports_frame_reference,
        supports_tool_schema: report.supports_tool_schema,
        supports_session_resume: report.supports_session_resume,
        max_video_fps: report.max_video_fps,
        accepted_video_codecs: report.accepted_video_codecs.clone(),
    }
}

/// One core event as the UI's timeline shows it.
pub fn event_view(event: &EventEnvelope) -> wire::EventView {
    wire::EventView {
        event_seq: event.event_seq.0,
        mono_ns: event.monotonic_ns,
        actor: event.actor.to_string(),
        r#type: event.payload.type_name().to_owned(),
        action_id: String::new(),
        // one line for a human, then the whole event as it is persisted, so
        // nothing the log knows is hidden from the UI
        detail: format!(
            "{} {}",
            event.describe(),
            serde_json::to_string(&event.payload).unwrap_or_default()
        ),
        severity: event.severity().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn click() -> wire::ProposedAction {
        wire::ProposedAction {
            proposal_id: "p1".into(),
            planner_id: "scripted".into(),
            kind: Some(ProposalKind::Click(wire::ClickProposal {
                target: Some(wire::ProposalTarget {
                    space: wire::CoordinateSpace::FullDisplayNormalized as i32,
                    x: 250,
                    y: 400,
                    accessibility_ref: String::new(),
                }),
                button: "left".into(),
            })),
            frame_ref: Some(7),
            expected_effect: Some(wire::ExpectedEffect {
                kind: Some(EffectKind::RegionChanged(wire::Region {
                    x: 40,
                    y: 60,
                    w: 80,
                    h: 40,
                })),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_click_carries_its_basis_its_target_and_what_it_expects() {
        let proposal = proposal_from_wire(&click()).unwrap();
        assert_eq!(proposal.basis, ProposalBasis::DeclaredFrame(FrameId(7)));
        assert_eq!(proposal.planner_id, "scripted");
        assert_eq!(
            proposal.kind,
            ProposedKind::Click {
                target: ProposalTarget {
                    space: CoordinateSpace::FullDisplayNormalized,
                    x: NormCoord::new(250).unwrap(),
                    y: NormCoord::new(400).unwrap(),
                    accessibility_ref: None,
                },
                button: MouseButton::Left,
            }
        );
        assert_eq!(
            proposal.expected_effect,
            Some(ExpectedEffect::RegionChanged {
                region: Region::new(40, 60, 80, 40)
            })
        );
    }

    #[test]
    fn a_proposal_that_names_nothing_is_refused_by_name() {
        let mut proposal = click();
        proposal.kind = None;
        assert!(proposal_from_wire(&proposal).unwrap_err().contains("kind"));
        let mut proposal = click();
        proposal.kind = Some(ProposalKind::Click(wire::ClickProposal {
            target: None,
            button: "left".into(),
        }));
        assert!(proposal_from_wire(&proposal)
            .unwrap_err()
            .contains("target"));
        let mut proposal = click();
        if let Some(ProposalKind::Click(click)) = proposal.kind.as_mut() {
            click.button = "thumb".into();
        }
        assert!(proposal_from_wire(&proposal)
            .unwrap_err()
            .contains("mouse button"));
    }

    #[test]
    fn no_basis_named_is_a_basis_the_gateway_must_infer() {
        let mut proposal = click();
        proposal.frame_ref = None;
        assert_eq!(
            proposal_from_wire(&proposal).unwrap().basis,
            ProposalBasis::Unspecified
        );
        proposal.non_visual_basis = Some("voice".into());
        assert_eq!(
            proposal_from_wire(&proposal).unwrap().basis,
            ProposalBasis::NonVisual("voice".to_owned())
        );
    }

    #[test]
    fn a_key_carries_its_modifiers() {
        let proposal = wire::ProposedAction {
            kind: Some(ProposalKind::Key(wire::KeyProposal {
                target: None,
                chord: Some(wire::KeyChord {
                    key: "s".into(),
                    modifiers: vec!["Ctrl".into(), "shift".into()],
                }),
            })),
            ..Default::default()
        };
        let ProposedKind::Key { chord, target } = proposal_from_wire(&proposal).unwrap().kind
        else {
            unreachable!()
        };
        assert!(target.is_none());
        assert_eq!(chord.key, "s");
        assert!(chord.modifiers.contains(ModifierSet::CTRL));
        assert!(chord.modifiers.contains(ModifierSet::SHIFT));
        assert!(!chord.modifiers.contains(ModifierSet::ALT));
    }
}

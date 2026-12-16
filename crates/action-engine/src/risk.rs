//! Risk classification (design §7.5).
//!
//! The core classifies on its own. From a normalised coordinate alone it
//! cannot: a point does not say whether it hits *Send* or *Cancel*. So the
//! classification consumes semantic evidence from a pluggable probe, and when
//! there is no evidence the risk is `Unknown`, which never dispatches outside
//! a controlled window.

use skydive_protocol::{ActionKind, RiskEvidence, RiskLevel, SideEffectClass, WindowSnapshot};
use std::time::Duration;

/// What the probe knows about the control under a point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlInfo {
    pub role: String,
    pub name: String,
    pub states: Vec<String>,
    pub secure_input: bool,
}

/// Answers "what is under this point in this window?".
///
/// `None` means no evidence. An implementation must answer within a bounded
/// time or return `None`; the caller applies the timeout (design §16.2).
#[async_trait::async_trait]
pub trait SemanticProbe: Send + Sync {
    /// What is under this point in this window.
    async fn hit_test(&self, window: &WindowSnapshot, point: (u32, u32)) -> Option<ControlInfo>;

    /// What has keyboard focus in this window.
    ///
    /// Typed text and keys go to whatever has focus, so for them no point can
    /// be asked about: the evidence has to come from here (design §7.9). `None`
    /// means no evidence, and the risk stays `Unknown`.
    async fn focused_control(&self, window: &WindowSnapshot) -> Option<ControlInfo> {
        let _ = window;
        None
    }

    fn provider_name(&self) -> &'static str;
}

/// A probe that knows nothing: the pure-visual mode.
pub struct NoProbe;

#[async_trait::async_trait]
impl SemanticProbe for NoProbe {
    async fn hit_test(&self, _: &WindowSnapshot, _: (u32, u32)) -> Option<ControlInfo> {
        None
    }

    fn provider_name(&self) -> &'static str {
        "none"
    }
}

/// A probe with fixed answers for tests and virtual desktops.
pub struct StaticProbe {
    pub provider: &'static str,
    /// What is under a region of the window.
    pub controls: Vec<(skydive_protocol::Region, ControlInfo)>,
    /// What has focus, by the focus id the window snapshot reports.
    pub focus: Vec<(String, ControlInfo)>,
}

#[async_trait::async_trait]
impl SemanticProbe for StaticProbe {
    async fn hit_test(&self, _: &WindowSnapshot, point: (u32, u32)) -> Option<ControlInfo> {
        self.controls
            .iter()
            .find(|(region, _)| region.contains(point.0, point.1))
            .map(|(_, info)| info.clone())
    }

    async fn focused_control(&self, window: &WindowSnapshot) -> Option<ControlInfo> {
        let focus = window.focus_id.as_deref()?;
        self.focus
            .iter()
            .find(|(id, _)| id == focus)
            .map(|(_, info)| info.clone())
    }

    fn provider_name(&self) -> &'static str {
        self.provider
    }
}

/// How long the core waits for the probe before treating the answer as absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeBudget(pub Duration);

impl Default for ProbeBudget {
    fn default() -> Self {
        Self(Duration::from_millis(50))
    }
}

/// Policy inputs to the classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskPolicy {
    /// High-risk actions are forbidden outright unless this is set, and it is not set in the first release.
    pub allow_high_risk: bool,
    /// Whether windows verified as controlled test applications may dispatch without semantic evidence.
    pub allow_unknown_risk_in_sandbox: bool,
    /// The lowest risk that needs an explicit approval.
    pub approval_threshold: RiskLevel,
    /// Substrings of control names that raise a click to high risk.
    pub high_risk_terms: Vec<String>,
}

impl Default for RiskPolicy {
    fn default() -> Self {
        let high_risk_terms = [
            "send",
            "delete",
            "remove",
            "pay",
            "purchase",
            "checkout",
            "submit",
            "transfer",
            "publish",
            "post",
            "sign in",
            "log in",
            "password",
            "authorise",
            "authorize",
            "grant",
            "allow access",
            "confirm purchase",
        ]
        .map(str::to_owned)
        .to_vec();
        Self {
            allow_high_risk: false,
            allow_unknown_risk_in_sandbox: false,
            approval_threshold: RiskLevel::Medium,
            high_risk_terms,
        }
    }
}

/// The outcome of classifying one action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    pub risk: RiskLevel,
    pub side_effect: SideEffectClass,
    pub evidence: RiskEvidence,
    pub needs_approval: bool,
}

/// Classifies a bound action kind. `semantic` is the probe's answer for the target point, if any.
pub fn classify(
    kind: &ActionKind,
    window: &WindowSnapshot,
    semantic: Option<(&ControlInfo, &str)>,
    policy: &RiskPolicy,
) -> Classification {
    use ActionKind::{Click, Done, Key, Label, Scroll, Type, Wait};
    let side_effect = if kind.has_os_side_effect() {
        SideEffectClass::ExternalEffect
    } else {
        SideEffectClass::None
    };
    let sandbox = window.controlled_test_app && policy.allow_unknown_risk_in_sandbox;
    let policy_rule = |rule: &str| RiskEvidence::Policy {
        rule: rule.to_owned(),
    };
    let semantic_evidence = |info: &ControlInfo, provider: &str| RiskEvidence::Semantic {
        provider: provider.to_owned(),
        role: info.role.clone(),
        name: info.name.clone(),
    };

    let (risk, evidence) = match kind {
        Label { .. } | Wait { .. } | Done { .. } => (RiskLevel::None, policy_rule("no_os_effect")),
        Scroll { .. } => (RiskLevel::Low, policy_rule("scroll_in_allowed_region")),
        // Keys outside the allow-list never get this far: validation rejects them.
        Key { .. } => (RiskLevel::Low, policy_rule("key_allow_list")),
        Click { .. } => match semantic {
            Some((info, provider)) if is_high_risk(info, policy) => {
                (RiskLevel::High, semantic_evidence(info, provider))
            }
            Some((info, provider)) => (RiskLevel::Low, semantic_evidence(info, provider)),
            None if sandbox => (
                RiskLevel::Medium,
                RiskEvidence::Sandbox {
                    policy: "controlled_test_app".to_owned(),
                },
            ),
            None => (RiskLevel::Unknown, RiskEvidence::None),
        },
        Type { .. } => match semantic {
            Some((info, provider)) if info.secure_input => {
                (RiskLevel::Prohibited, semantic_evidence(info, provider))
            }
            Some((info, provider)) => (RiskLevel::Medium, semantic_evidence(info, provider)),
            None if sandbox => (
                RiskLevel::Medium,
                RiskEvidence::Sandbox {
                    policy: "controlled_test_app".to_owned(),
                },
            ),
            None => (RiskLevel::Unknown, RiskEvidence::None),
        },
    };

    let risk = if risk == RiskLevel::High && !policy.allow_high_risk {
        RiskLevel::Prohibited
    } else {
        risk
    };

    let needs_approval =
        matches!(risk, RiskLevel::Medium | RiskLevel::High) && policy.approval_threshold <= risk;

    Classification {
        risk,
        side_effect,
        evidence,
        needs_approval,
    }
}

fn is_high_risk(info: &ControlInfo, policy: &RiskPolicy) -> bool {
    let haystack = format!("{} {}", info.role, info.name).to_lowercase();
    policy
        .high_risk_terms
        .iter()
        .any(|term| haystack.contains(term.as_str()))
}

/// Whether the policy lets an action with this risk proceed at all.
pub fn is_permitted(risk: RiskLevel) -> bool {
    !matches!(risk, RiskLevel::Prohibited)
}

#[cfg(test)]
mod tests {
    use super::*;
    use skydive_protocol::{MouseButton, NormCoord, Region, Target};

    fn click() -> ActionKind {
        ActionKind::Click {
            target: Target {
                space: skydive_protocol::CoordinateSpace::FullDisplayNormalized,
                x: NormCoord::new(500).unwrap(),
                y: NormCoord::new(500).unwrap(),
                display_id: 0,
                window_id: Some(7),
                capture_rect: Region::new(0, 0, 1000, 1000),
                base_frame_id: skydive_protocol::FrameId(1),
                target_region: None,
                accessibility_ref: None,
            },
            button: MouseButton::Left,
        }
    }

    fn window(controlled: bool) -> WindowSnapshot {
        WindowSnapshot {
            controlled_test_app: controlled,
            ..Default::default()
        }
    }

    fn info(name: &str) -> ControlInfo {
        ControlInfo {
            role: "button".into(),
            name: name.into(),
            states: vec![],
            secure_input: false,
        }
    }

    #[test]
    fn without_evidence_a_click_is_unknown() {
        let c = classify(&click(), &window(false), None, &RiskPolicy::default());
        assert_eq!(c.risk, RiskLevel::Unknown);
        assert_eq!(c.evidence, RiskEvidence::None);
        assert!(!c.needs_approval);
    }

    #[test]
    fn a_controlled_window_may_dispatch_without_evidence_but_needs_approval() {
        let policy = RiskPolicy {
            allow_unknown_risk_in_sandbox: true,
            ..RiskPolicy::default()
        };
        let c = classify(&click(), &window(true), None, &policy);
        assert_eq!(c.risk, RiskLevel::Medium);
        assert!(matches!(c.evidence, RiskEvidence::Sandbox { .. }));
        assert!(c.needs_approval);
        // the same policy does not help outside the sandbox
        assert_eq!(
            classify(&click(), &window(false), None, &policy).risk,
            RiskLevel::Unknown
        );
    }

    #[test]
    fn semantic_evidence_lowers_risk_unless_the_control_is_dangerous() {
        let policy = RiskPolicy::default();
        let ok = info("Cancel");
        let c = classify(&click(), &window(false), Some((&ok, "test")), &policy);
        assert_eq!(c.risk, RiskLevel::Low);
        assert!(!c.needs_approval);

        let send = info("Send message");
        let c = classify(&click(), &window(false), Some((&send, "test")), &policy);
        assert_eq!(
            c.risk,
            RiskLevel::Prohibited,
            "high risk is prohibited in the first release"
        );
        assert!(matches!(c.evidence, RiskEvidence::Semantic { .. }));
    }

    #[test]
    fn typing_into_a_secure_field_is_prohibited() {
        let kind = ActionKind::Type {
            text: "hunter2".into(),
            input_mode: skydive_protocol::TextInputMode::Keystroke,
        };
        let secure = ControlInfo {
            role: "text".into(),
            name: "Password".into(),
            states: vec![],
            secure_input: true,
        };
        let c = classify(
            &kind,
            &window(false),
            Some((&secure, "test")),
            &RiskPolicy::default(),
        );
        assert_eq!(c.risk, RiskLevel::Prohibited);
        assert!(!is_permitted(c.risk));
    }

    #[test]
    fn actions_without_os_effect_carry_no_risk() {
        let policy = RiskPolicy::default();
        for kind in [
            ActionKind::Wait { duration_ms: 5 },
            ActionKind::Done {
                summary: String::new(),
            },
            ActionKind::Label {
                text: "x".into(),
                target: None,
            },
        ] {
            let c = classify(&kind, &window(false), None, &policy);
            assert_eq!(c.risk, RiskLevel::None);
            assert_eq!(c.side_effect, SideEffectClass::None);
        }
    }

    #[tokio::test]
    async fn the_static_probe_answers_only_inside_its_regions() {
        let probe = StaticProbe {
            provider: "static",
            controls: vec![(Region::new(10, 10, 20, 20), info("Ok"))],
            focus: vec![("field-a".to_owned(), info("Entry"))],
        };
        assert_eq!(
            probe.hit_test(&window(false), (15, 15)).await.unwrap().name,
            "Ok"
        );
        assert!(probe.hit_test(&window(false), (50, 50)).await.is_none());
        assert!(NoProbe.hit_test(&window(false), (0, 0)).await.is_none());
        // what has focus is answered by the focus id the window reports, and by nothing else
        let mut focused = window(false);
        focused.focus_id = Some("field-a".to_owned());
        assert_eq!(probe.focused_control(&focused).await.unwrap().name, "Entry");
        focused.focus_id = Some("field-b".to_owned());
        assert!(probe.focused_control(&focused).await.is_none());
        assert!(NoProbe.focused_control(&focused).await.is_none());
    }
}

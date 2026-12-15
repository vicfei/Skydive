//! Binding what a model said to what the core knows about the screen (design §7.3).

use skydive_protocol::{
    ActionFailure, ActionKind, FailureCode, FrameMeta, MouseButton, ProposalTarget, ProposedKind,
    Region, Target,
};

/// Half the width, in pixels, of the region the core re-verifies before dispatch.
pub const TARGET_REGION_RADIUS_PX: u32 = 24;

/// Turns a proposed target into a bound target using the frame it was based on.
pub fn bind_target(proposed: &ProposalTarget, frame: &FrameMeta) -> Result<Target, ActionFailure> {
    if frame.capture_rect.w == 0 || frame.capture_rect.h == 0 {
        return Err(ActionFailure::with_detail(
            FailureCode::PreconditionFailed,
            "empty capture rect",
        ));
    }
    let (px, py) = pixel_position(proposed, frame);
    let r = TARGET_REGION_RADIUS_PX;
    Ok(Target {
        space: proposed.space,
        x: proposed.x,
        y: proposed.y,
        display_id: frame.display_id,
        window_id: frame.window_snapshot.window_id,
        capture_rect: frame.capture_rect,
        base_frame_id: frame.frame_id,
        target_region: Some(Region::new(
            px.saturating_sub(r),
            py.saturating_sub(r),
            2 * r,
            2 * r,
        )),
        accessibility_ref: proposed.accessibility_ref.clone(),
    })
}

/// Binds every target of a proposed kind to `frame`.
pub fn bind_kind(proposed: &ProposedKind, frame: &FrameMeta) -> Result<ActionKind, ActionFailure> {
    let bind = |t: &Option<ProposalTarget>| t.as_ref().map(|t| bind_target(t, frame)).transpose();
    Ok(match proposed {
        ProposedKind::Label { text, target } => ActionKind::Label {
            text: text.clone(),
            target: bind(target)?,
        },
        ProposedKind::Click { target, button } => ActionKind::Click {
            target: bind_target(target, frame)?,
            button: match button {
                MouseButton::Left | MouseButton::Right | MouseButton::Middle => *button,
            },
        },
        ProposedKind::Key { target, chord } => ActionKind::Key {
            target: bind(target)?,
            chord: chord.clone(),
        },
        ProposedKind::Type { text, input_mode } => ActionKind::Type {
            text: text.clone(),
            input_mode: *input_mode,
        },
        ProposedKind::Scroll {
            target,
            delta_x,
            delta_y,
        } => ActionKind::Scroll {
            target: bind(target)?,
            delta_x: *delta_x,
            delta_y: *delta_y,
        },
        ProposedKind::Wait { duration_ms } => ActionKind::Wait {
            duration_ms: *duration_ms,
        },
        ProposedKind::Done { summary } => ActionKind::Done {
            summary: summary.clone(),
        },
    })
}

/// The pixel a normalised coordinate refers to inside a frame.
pub fn pixel_position(proposed: &ProposalTarget, frame: &FrameMeta) -> (u32, u32) {
    (
        frame.capture_rect.x + proposed.x.to_pixels(frame.capture_rect.w),
        frame.capture_rect.y + proposed.y.to_pixels(frame.capture_rect.h),
    )
}

/// The pixel centre of a bound target, if it has one.
pub fn target_pixel(kind: &ActionKind) -> Option<(u32, u32)> {
    let target = match kind {
        ActionKind::Label { target, .. }
        | ActionKind::Key { target, .. }
        | ActionKind::Scroll { target, .. } => target.as_ref()?,
        ActionKind::Click { target, .. } => target,
        ActionKind::Type { .. } | ActionKind::Wait { .. } | ActionKind::Done { .. } => return None,
    };
    let region = target.target_region?;
    Some((region.x + region.w / 2, region.y + region.h / 2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use skydive_protocol::{CaptureCause, NormCoord, WindowSnapshot};

    fn frame() -> FrameMeta {
        FrameMeta {
            session_id: skydive_protocol::SessionId::new(),
            frame_id: skydive_protocol::FrameId(3),
            captured_mono_ns: 0,
            display_id: 1,
            screen_config_id: "cfg".into(),
            capture_rect: Region::new(100, 200, 1000, 500),
            pixel_width: 1000,
            pixel_height: 500,
            scale_factor_milli: 1000,
            cause: CaptureCause::TaskStarted,
            keyframe: true,
            content_hash: None,
            window_snapshot: WindowSnapshot {
                window_id: Some(9),
                ..Default::default()
            },
        }
    }

    #[test]
    fn a_click_binds_to_the_frame_and_a_region() {
        let proposed = ProposedKind::Click {
            target: ProposalTarget {
                space: skydive_protocol::CoordinateSpace::FullDisplayNormalized,
                x: NormCoord::new(500).unwrap(),
                y: NormCoord::new(400).unwrap(),
                accessibility_ref: None,
            },
            button: MouseButton::Left,
        };
        let bound = bind_kind(&proposed, &frame()).unwrap();
        let ActionKind::Click { target, .. } = &bound else {
            panic!("not a click")
        };
        assert_eq!(target.base_frame_id, skydive_protocol::FrameId(3));
        assert_eq!(target.display_id, 1);
        assert_eq!(target.window_id, Some(9));
        assert_eq!(target_pixel(&bound), Some((600, 400)));
    }

    #[test]
    fn actions_without_targets_bind_without_a_frame_position() {
        let wait = bind_kind(&ProposedKind::Wait { duration_ms: 5 }, &frame()).unwrap();
        assert_eq!(target_pixel(&wait), None);
    }
}

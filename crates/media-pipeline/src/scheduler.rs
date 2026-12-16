//! The frame scheduler and the frame-age rule (design §5.4, §5.5, §5.6).
//!
//! Capture and the model's input rate are two settings. Capture notices change
//! promptly; this decides which of the captured frames are worth the model's
//! attention, which of them travel as keyframes, and which are too old to send.

use skydive_protocol::{CaptureCause, FrameMeta, WindowSnapshot};

/// What the core does with a frame on its way to the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// Fresh enough to go as it is.
    Send,
    /// A keyframe that is late. It still goes, because the model needs it, but flagged as delayed.
    SendDelayed { age_ms: u64 },
    /// An ordinary frame that is too old to be worth the model's attention.
    Drop { age_ms: u64 },
}

/// The frame-age rule: an ordinary frame older than `max_age_ms` is not sent;
/// a late keyframe is kept and flagged.
///
/// `now_mono_ns` is the moment the frame would be sent; `captured_mono_ns` on
/// the frame is the moment it was taken, on the capture thread.
pub fn admit(meta: &FrameMeta, now_mono_ns: u64, max_age_ms: u64) -> Admission {
    let age_ms = now_mono_ns.saturating_sub(meta.captured_mono_ns) / 1_000_000;
    if age_ms <= max_age_ms {
        Admission::Send
    } else if meta.keyframe {
        Admission::SendDelayed { age_ms }
    } else {
        Admission::Drop { age_ms }
    }
}

/// How one frame is scheduled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// The model must see this one: it starts or resynchronises its view.
    Keyframe,
    /// An ordinary frame, within the model's frame rate.
    Ordinary,
    /// Nothing the model needs that it was shown a moment ago.
    Skip,
}

/// What the model was last shown of the screen it is looking at.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Scene {
    app_class: Option<String>,
    window_id: Option<u64>,
    focus_id: Option<String>,
    screen_config_id: String,
}

impl Scene {
    fn of(meta: &FrameMeta) -> Self {
        let WindowSnapshot {
            app_class,
            window_id,
            focus_id,
            ..
        } = &meta.window_snapshot;
        Self {
            app_class: app_class.clone(),
            window_id: *window_id,
            focus_id: focus_id.clone(),
            screen_config_id: meta.screen_config_id.clone(),
        }
    }
}

/// Decides, frame by frame, what the model is shown (design §5.4, §5.5).
///
/// A frame is a keyframe when it was captured as one, or when the window, the
/// focus or the screen configuration is not what the model was last shown: a
/// keystroke lands where focus is, so a model shown a stale focus is shown a
/// lie. Keyframes are never rate-limited.
///
/// The ceiling of `max_fps` throttles polling: periodic frames are the ones
/// held to it. A frame captured because something happened carries news, and
/// arrives no faster than the capture layer produces frames anyway.
#[derive(Debug, Clone)]
pub struct FrameScheduler {
    last_scene: Option<Scene>,
    min_interval_ns: u64,
    last_ordinary_mono_ns: Option<u64>,
}

impl FrameScheduler {
    /// `max_fps` is the ceiling for ordinary frames per second. Zero or lower
    /// means no ceiling.
    pub fn new(max_fps: f64) -> Self {
        Self {
            last_scene: None,
            min_interval_ns: Self::interval_ns(max_fps),
            last_ordinary_mono_ns: None,
        }
    }

    /// Lowers or raises the ceiling, as when a model reports what it can take.
    pub fn set_max_fps(&mut self, max_fps: f64) {
        self.min_interval_ns = Self::interval_ns(max_fps);
    }

    // A frame interval is a whole number of nanoseconds by construction: the
    // value is finite and positive here, and a screen's frame rate puts it far
    // below what a u64 holds. The truncation is the rounding the rule wants.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn interval_ns(max_fps: f64) -> u64 {
        if max_fps.is_finite() && max_fps > 0.0 {
            (1_000_000_000.0 / max_fps) as u64
        } else {
            0
        }
    }

    pub fn decide(&mut self, meta: &FrameMeta) -> Decision {
        let scene = Scene::of(meta);
        // the first frame after a start or a reset is a change: the model has been shown nothing
        let changed = self.last_scene.as_ref().is_none_or(|last| *last != scene);
        self.last_scene = Some(scene);
        if meta.keyframe || changed {
            return Decision::Keyframe;
        }
        if meta.cause != CaptureCause::Periodic {
            return Decision::Ordinary;
        }
        match self.last_ordinary_mono_ns {
            Some(last) if meta.captured_mono_ns.saturating_sub(last) < self.min_interval_ns => {
                Decision::Skip
            }
            _ => {
                self.last_ordinary_mono_ns = Some(meta.captured_mono_ns);
                Decision::Ordinary
            }
        }
    }

    /// Forgets what the model was shown, so the next frame is a keyframe: after
    /// a reconnect, the model's view of the screen starts over.
    pub fn reset(&mut self) {
        self.last_scene = None;
        self.last_ordinary_mono_ns = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skydive_protocol::{CaptureCause, FrameId, Region, SessionId};

    fn frame(id: u64, captured_ms: u64) -> FrameMeta {
        FrameMeta {
            session_id: SessionId::new(),
            frame_id: FrameId(id),
            captured_mono_ns: captured_ms * 1_000_000,
            display_id: 0,
            screen_config_id: "display-0".to_owned(),
            capture_rect: Region::new(0, 0, 320, 200),
            pixel_width: 320,
            pixel_height: 200,
            scale_factor_milli: 1000,
            cause: CaptureCause::Periodic,
            keyframe: false,
            content_hash: None,
            window_snapshot: WindowSnapshot {
                app_class: Some("app".to_owned()),
                window_id: Some(1),
                focus_id: Some("field-a".to_owned()),
                window_title: None,
                controlled_test_app: true,
            },
        }
    }

    #[test]
    fn a_fresh_frame_goes_and_a_late_ordinary_frame_does_not() {
        let meta = frame(1, 10_000);
        assert_eq!(admit(&meta, 10_500_000_000, 1_000), Admission::Send);
        assert_eq!(admit(&meta, 11_000_000_000, 1_000), Admission::Send);
        assert_eq!(
            admit(&meta, 11_001_000_000, 1_000),
            Admission::Drop { age_ms: 1_001 }
        );
        // a clock that runs backwards proves nothing and drops nothing
        assert_eq!(admit(&meta, 9_000_000_000, 1_000), Admission::Send);
    }

    #[test]
    fn a_late_keyframe_is_kept_and_flagged() {
        let mut meta = frame(1, 10_000);
        meta.keyframe = true;
        assert_eq!(
            admit(&meta, 11_500_000_000, 1_000),
            Admission::SendDelayed { age_ms: 1_500 }
        );
    }

    #[test]
    fn the_first_frame_and_every_change_of_scene_is_a_keyframe() {
        let mut scheduler = FrameScheduler::new(0.0);
        assert_eq!(scheduler.decide(&frame(1, 0)), Decision::Keyframe);
        assert_eq!(scheduler.decide(&frame(2, 100)), Decision::Ordinary);

        let mut moved = frame(3, 200);
        moved.window_snapshot.focus_id = Some("field-b".to_owned());
        assert_eq!(scheduler.decide(&moved), Decision::Keyframe);
        moved.frame_id = FrameId(4);
        moved.captured_mono_ns = 300_000_000;
        assert_eq!(scheduler.decide(&moved), Decision::Ordinary);

        let mut other_window = frame(5, 400);
        other_window.window_snapshot.window_id = Some(2);
        assert_eq!(scheduler.decide(&other_window), Decision::Keyframe);

        let mut other_display = frame(6, 500);
        other_display.screen_config_id = "display-1".to_owned();
        assert_eq!(scheduler.decide(&other_display), Decision::Keyframe);

        scheduler.reset();
        assert_eq!(
            scheduler.decide(&frame(7, 600)),
            Decision::Keyframe,
            "after a reset the model's view starts over"
        );
    }

    #[test]
    fn a_frame_captured_as_a_keyframe_is_one_whatever_the_scene() {
        let mut scheduler = FrameScheduler::new(0.0);
        let mut meta = frame(1, 0);
        meta.keyframe = true;
        assert_eq!(scheduler.decide(&meta), Decision::Keyframe);
        meta.frame_id = FrameId(2);
        meta.captured_mono_ns = 1_000_000;
        assert_eq!(scheduler.decide(&meta), Decision::Keyframe);
    }

    #[test]
    fn ordinary_frames_are_held_to_the_ceiling_and_keyframes_are_not() {
        // a ceiling of five a second, with the screen polled ten times a second
        let mut scheduler = FrameScheduler::new(5.0);
        assert_eq!(scheduler.decide(&frame(1, 0)), Decision::Keyframe);
        assert_eq!(scheduler.decide(&frame(2, 100)), Decision::Ordinary);
        assert_eq!(scheduler.decide(&frame(3, 200)), Decision::Skip);
        assert_eq!(scheduler.decide(&frame(4, 300)), Decision::Ordinary);
        assert_eq!(scheduler.decide(&frame(5, 400)), Decision::Skip);
        let mut forced = frame(6, 350);
        forced.keyframe = true;
        assert_eq!(scheduler.decide(&forced), Decision::Keyframe);
    }

    #[test]
    fn a_frame_captured_because_something_happened_is_not_throttled() {
        let mut scheduler = FrameScheduler::new(5.0);
        scheduler.decide(&frame(1, 0));
        for id in 2..12 {
            let mut news = frame(id, 100 + id * 10);
            news.cause = CaptureCause::ContentChanged;
            assert_eq!(scheduler.decide(&news), Decision::Ordinary);
        }
        // the polling that follows is still held to the ceiling
        assert_eq!(scheduler.decide(&frame(12, 100)), Decision::Ordinary);
        assert_eq!(scheduler.decide(&frame(13, 150)), Decision::Skip);
        assert_eq!(scheduler.decide(&frame(14, 300)), Decision::Ordinary);
    }

    #[test]
    fn no_ceiling_means_no_frame_is_skipped() {
        let mut scheduler = FrameScheduler::new(f64::INFINITY);
        scheduler.decide(&frame(1, 0));
        for id in 2..20 {
            assert_eq!(scheduler.decide(&frame(id, id * 10)), Decision::Ordinary);
        }
    }
}

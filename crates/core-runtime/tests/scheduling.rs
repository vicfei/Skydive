//! What the model is shown, and when: the scheduler in front of the mailbox,
//! and the frame-age rule (design §5.4, §5.5, §5.6).

mod common;

use common::*;
use skydive_core::{Core, CoreConfig, FrameOut, MediaEvent};
use skydive_desktop::DesktopBackend;
use skydive_protocol::*;
use std::sync::Arc;

/// A core whose model is polled at no more than `fps` frames a second.
async fn start_polled(clock: Arc<VirtualClock>, fps: f64) -> Harness {
    let tapped = TappedDesktop::new(clock.clone());
    let config = CoreConfig {
        max_model_fps: fps,
        ..CoreConfig::default()
    };
    Harness::launch(
        Core::new(clock.clone())
            .desktop(tapped.clone())
            .probe(probe())
            .config(config),
        tapped,
        clock,
    )
    .await
}

#[tokio::test(start_paused = true)]
async fn polling_is_held_to_the_models_frame_rate() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = start_polled(clock, 5.0).await;
    harness.start_task("watch the screen").await;
    let before = harness.core.snapshot().await;

    // the screen is polled ten times a second; a model with a ceiling of five is shown half of that
    harness.pass_time(2_000).await;
    let after = harness.core.snapshot().await;
    let shown = after.media.frames_sent_to_model - before.media.frames_sent_to_model;
    assert!(
        (8..=12).contains(&shown),
        "about ten frames in two seconds, not {shown}"
    );
    assert!(
        after.counters.frames_skipped >= 8,
        "what was held back is counted: {:?}",
        after.counters
    );
    assert_eq!(after.counters.frames_stale, 0);
}

#[tokio::test(start_paused = true)]
async fn a_late_ordinary_frame_is_not_shown_and_a_late_keyframe_is_flagged() {
    let clock = Arc::new(VirtualClock::new());
    // a frame may be at most 400 ms old when it is sent; no frame-rate ceiling here
    let tapped = TappedDesktop::new(clock.clone());
    let config = CoreConfig {
        max_frame_age_ms: 400,
        max_model_fps: f64::INFINITY,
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
    harness.start_task("watch the screen").await;
    harness.pass_time(500).await;
    let before = harness.core.snapshot().await;

    // every capture now takes 600 ms, so every periodic frame is 600 ms old when it arrives
    harness.tapped.lag_capture(600);
    harness.pass_time(2_500).await;
    let after = harness.core.snapshot().await;
    assert!(
        after.media.frames_received >= before.media.frames_received + 3,
        "the frames arrive: {:?}",
        after.media
    );
    assert_eq!(
        after.media.frames_sent_to_model, before.media.frames_sent_to_model,
        "nothing that old reaches the model"
    );
    assert!(
        after.counters.frames_stale >= before.counters.frames_stale + 3,
        "and it is counted: {:?}",
        after.counters
    );

    // a keyframe that is late still goes: the model has nothing newer to look at
    let mut late = harness
        .desktop
        .capture(CaptureCause::ModelRequested)
        .await
        .unwrap();
    late.meta.captured_mono_ns = late.meta.captured_mono_ns.saturating_sub(600_000_000);
    harness
        .core
        .media()
        .send(MediaEvent::FrameCaptured {
            frame: late,
            for_action: None,
        })
        .await
        .unwrap();
    let shown = harness.newest_frame().await;
    assert!(
        shown.meta.keyframe,
        "it travels as the keyframe it is, so the model can tell"
    );
    let delayed = before.counters.keyframes_delayed + 1;
    let flagged = harness
        .until(|snapshot| snapshot.counters.keyframes_delayed == delayed)
        .await;
    assert_eq!(
        flagged.media.frames_sent_to_model,
        before.media.frames_sent_to_model + 1
    );

    // the age of what was sent is on record, and so is the warning
    let age = flagged.performance.metrics["frame_age_at_send"];
    assert!(
        age.samples > before.performance.metrics["frame_age_at_send"].samples,
        "{age:?}"
    );
    let log = harness.log().await;
    assert!(log.iter().any(|event| matches!(
        &event.payload,
        CoreEvent::ErrorRaised { code, severity: Severity::Warning } if code.starts_with("keyframe_delayed")
    )));
}

#[tokio::test(start_paused = true)]
async fn a_change_of_window_or_focus_is_shown_as_a_keyframe() {
    let clock = Arc::new(VirtualClock::new());
    let mut harness = Harness::start(clock).await;
    harness.start_task("watch the screen").await;

    harness.tapped.mark_uncontrolled();
    let other_window = shown_when(&mut harness, |frame| {
        !frame.meta.window_snapshot.controlled_test_app
    })
    .await;
    assert!(
        other_window.meta.keyframe,
        "a periodic frame that shows another window is not an ordinary frame"
    );
    assert_eq!(other_window.meta.cause, CaptureCause::Periodic);

    harness.tapped.move_focus();
    let other_focus = shown_when(&mut harness, |frame| {
        frame.meta.window_snapshot.focus_id.as_deref() == Some("some-other-control")
    })
    .await;
    assert!(other_focus.meta.keyframe);
}

/// The first frame on its way to the model that `seen` accepts.
async fn shown_when(harness: &mut Harness, seen: impl Fn(&FrameOut) -> bool) -> FrameOut {
    loop {
        let frame = harness.newest_frame().await;
        if seen(&frame) {
            return frame;
        }
    }
}

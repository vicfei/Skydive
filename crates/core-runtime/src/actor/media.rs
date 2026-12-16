//! What the screen shows: frames in, and what the actor does with them (design §5).

use super::{CoreActor, FRAME_REGISTRY_CAP, RECENT_FRAMES};
use crate::ingress::{FrameOut, MediaEvent};
use skydive_action::Transition;
use skydive_desktop::{region_digest, CapturedFrame};
use skydive_media::scheduler::{admit, Admission, Decision};
use skydive_protocol::*;
use skydive_telemetry::{Counter, Metric};

impl CoreActor {
    pub(super) fn on_media(&mut self, event: MediaEvent) {
        match event {
            MediaEvent::FrameCaptured { frame, for_action } => self.on_frame(&frame, for_action),
            MediaEvent::AudioGap { from, to } => {
                self.telemetry.bump(Counter::AudioGaps);
                self.emit(CoreEvent::MediaGapDetected {
                    kind: "audio".to_owned(),
                    from,
                    to,
                });
            }
            MediaEvent::UserSpeech { started } => {
                if started {
                    self.emit(CoreEvent::UserSpeechStarted);
                } else {
                    self.emit(CoreEvent::UserSpeechEnded);
                }
            }
        }
    }

    fn on_frame(&mut self, frame: &CapturedFrame, for_action: Option<ActionId>) {
        let meta = frame.meta.clone();
        self.frame_registry.insert(
            meta.frame_id,
            (meta.captured_mono_ns, self.session.model_epoch),
        );
        while self.frame_registry.len() > FRAME_REGISTRY_CAP {
            // the oldest entries cannot be a valid basis any more
            if let Some(oldest) = self.frame_registry.keys().next().copied() {
                self.frame_registry.remove(&oldest);
            }
        }
        self.recent_frames.push_back(frame.clone());
        while self.recent_frames.len() > RECENT_FRAMES {
            self.recent_frames.pop_front();
        }
        self.latest_frame = Some(meta.clone());
        self.frames_received += 1;

        // Perception keeps flowing to the model whether or not an action is executing (I1),
        // but not while the user has paused the agent or the core has stopped itself:
        // nothing of the screen leaves the machine then.
        let watching = self.session.lifecycle == SessionLifecycle::Running
            && self.model_connected
            && !self.shutdown_pending
            && !matches!(
                self.session.degraded_mode,
                DegradedMode::PausedByUser | DegradedMode::SafeStopped
            );
        if watching {
            // The scheduler decides what the model is shown. What it keeps back
            // is still a frame to the core: an action may be waiting on it.
            let mut meta = meta.clone();
            let mut shown = true;
            match self.scheduler.decide(&meta) {
                Decision::Keyframe => meta.keyframe = true,
                Decision::Ordinary => {}
                // the model was shown this screen a moment ago, within its frame rate
                Decision::Skip => {
                    self.telemetry.bump(Counter::FramesSkipped);
                    shown = false;
                }
            }
            // The frame-age rule (design §5.6): a late ordinary frame is worth
            // nothing to the model; a late keyframe is worth a warning.
            let now = self.now();
            if shown {
                match admit(&meta, now, self.config.max_frame_age_ms) {
                    Admission::Send => {}
                    Admission::SendDelayed { age_ms } => {
                        self.telemetry.bump(Counter::KeyframesDelayed);
                        self.emit(CoreEvent::ErrorRaised {
                            code: format!(
                                "keyframe_delayed: frame {} was {age_ms} ms old when it was sent",
                                meta.frame_id
                            ),
                            severity: Severity::Warning,
                        });
                    }
                    Admission::Drop { .. } => {
                        self.telemetry.bump(Counter::FramesStale);
                        shown = false;
                    }
                }
            }
            if shown {
                // never a wait: what the model cannot keep up with is dropped and counted
                self.frames_out.offer(
                    FrameOut {
                        meta: meta.clone(),
                        pixels: frame.pixels.clone(),
                        model_epoch: self.session.model_epoch,
                    },
                    meta.keyframe,
                );
                self.frames_sent += 1;
                self.telemetry
                    .record_ns(Metric::FrameAgeAtSend, meta.captured_mono_ns, now);
            }
        }

        match meta.cause {
            CaptureCause::BeforeActionDispatch => {
                if let Some(action_id) = for_action {
                    self.on_pre_dispatch_frame(action_id, frame);
                }
            }
            _ => {
                // any frame taken after an action's OS calls returned can settle its observation
                if let Some(action_id) = for_action.or(self.in_flight) {
                    self.complete_observation(action_id, frame);
                }
            }
        }
    }

    /// An action whose basis the gateway inferred: before the permit, the target
    /// region is compared with a frame taken now. A difference means the screen
    /// the model reasoned about is gone, so the action is refused (design §7.7).
    fn on_pre_dispatch_frame(&mut self, action_id: ActionId, frame: &CapturedFrame) {
        if !self.awaiting_pre_frame.remove(&action_id) {
            return;
        }
        let Some(action) = self.actions.get(&action_id).cloned() else {
            return;
        };
        if action.state != ActionState::Ready {
            return;
        }
        let region = match &action.kind {
            ActionKind::Click { target, .. } => target.target_region,
            ActionKind::Scroll { target, .. }
            | ActionKind::Key { target, .. }
            | ActionKind::Label { target, .. } => {
                target.as_ref().and_then(|target| target.target_region)
            }
            _ => None,
        };
        let basis = action.context.base_frame_id.and_then(|id| {
            self.recent_frames
                .iter()
                .find(|frame| frame.meta.frame_id == id)
        });
        let verified = match (region, basis) {
            // nothing on screen to compare: the action does not aim at a region
            (None, _) => true,
            (Some(region), Some(basis)) => {
                region_digest(&basis.pixels, basis.meta.pixel_width, &region)
                    == region_digest(&frame.pixels, frame.meta.pixel_width, &region)
            }
            // the basis frame is gone, so the comparison is impossible: fail closed
            (Some(_), None) => false,
        };
        if verified {
            self.begin_dispatch(action_id);
            return;
        }
        let mut sink = Vec::new();
        if self
            .transition(action_id, Transition::Reject, &mut sink)
            .is_ok()
        {
            self.fail(
                action_id,
                ActionFailure::with_detail(
                    FailureCode::PreconditionFailed,
                    "target region changed since the basis frame",
                ),
            );
            self.push_action(action_id);
            self.set_task_state(TaskState::Observing);
        }
        self.commit(sink);
    }
}

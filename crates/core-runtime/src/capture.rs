//! The capture driver: turns capture requests and the periodic tick into frames.
//!
//! Frames flow continuously, whether or not an action is executing (I1). The
//! scheduler in the media pipeline decides which of them are worth the model's
//! attention; this driver only produces them.

use crate::ingress::{CaptureRequest, MediaEvent};
use skydive_desktop::DesktopBackend;
use skydive_protocol::CaptureCause;
use skydive_telemetry::{Counter, Telemetry};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};

/// Drives capture until `requests` closes.
pub async fn run(
    mut requests: mpsc::Receiver<CaptureRequest>,
    desktop: Arc<dyn DesktopBackend>,
    fps: f64,
    running: watch::Receiver<bool>,
    ingress: mpsc::Sender<MediaEvent>,
    counters: Arc<Telemetry>,
) {
    let period = Duration::from_secs_f64(1.0 / fps.clamp(0.5, 120.0));
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let request = tokio::select! {
            request = requests.recv() => match request {
                Some(request) => Some(request),
                None => return,
            },
            _ = ticker.tick() => {
                // continuous input only while the session is running
                if *running.borrow() {
                    Some(CaptureRequest { cause: CaptureCause::Periodic, for_action: None })
                } else {
                    None
                }
            }
        };
        let Some(request) = request else { continue };
        match desktop.capture(request.cause).await {
            Ok(frame) => {
                let keyframe = frame.meta.keyframe;
                let event = MediaEvent::FrameCaptured {
                    frame,
                    for_action: request.for_action,
                };
                // the media channel is bounded: a frame that does not fit is dropped rather than waited for
                if ingress.try_send(event).is_err() {
                    counters.bump(if keyframe {
                        Counter::KeyframesDropped
                    } else {
                        Counter::FramesDropped
                    });
                }
            }
            Err(error) => tracing::warn!(%error, "capture failed"),
        }
    }
}

//! A model that follows a script.
//!
//! This is the fake model of design §18.1: deterministic, honest about being
//! fake, and good enough to drive the whole loop. It does what a careful model
//! should do: one proposal at a time, each on the newest frame it was shown,
//! and nothing more until the core has decided about the last one.

use super::{AdapterError, Feedback, FrameView, ModelAdapter, ModelOutput, TaskView};
use skydive_action::pixel_position;
use skydive_protocol::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, Mutex as AsyncMutex};

/// One thing the scripted model does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Click a point in normalised 0..=1000 coordinates. With `expect_change`,
    /// the model says it expects the box around the point to change.
    Click { x: u16, y: u16, expect_change: bool },
    /// Press a key chord.
    Press { chord: KeyChord },
    /// Type text, expecting it to become visible.
    Type { text: String },
    /// Do nothing for a while.
    Wait { duration_ms: u64 },
    /// Say the task is done. A claim; the core decides what it is worth.
    Done { summary: String },
}

#[derive(Default)]
struct Progress {
    /// What is left to do.
    script: VecDeque<Step>,
    /// The proposal the core has not decided on yet.
    in_flight: Option<String>,
    /// The newest frame the model was shown.
    frame: Option<FrameMeta>,
    /// Whether a task is open.
    task_open: bool,
}

/// A model that runs a fixed script against what it is shown.
pub struct ScriptedModel {
    progress: Mutex<Progress>,
    spoken: mpsc::UnboundedSender<ModelOutput>,
    heard: AsyncMutex<mpsc::UnboundedReceiver<ModelOutput>>,
    proposals: AtomicU64,
}

impl ScriptedModel {
    pub fn new(steps: impl IntoIterator<Item = Step>) -> Arc<Self> {
        let (spoken, heard) = mpsc::unbounded_channel();
        Arc::new(Self {
            progress: Mutex::new(Progress {
                script: steps.into_iter().collect(),
                ..Progress::default()
            }),
            spoken,
            heard: AsyncMutex::new(heard),
            proposals: AtomicU64::new(1),
        })
    }

    /// How many steps are left.
    pub fn remaining(&self) -> usize {
        self.progress
            .lock()
            .expect("scripted model lock")
            .script
            .len()
    }

    /// Says the next thing the script calls for, if the moment is right.
    fn advance(&self, progress: &mut Progress) {
        // One proposal at a time, and only on a frame the model has actually seen.
        if !progress.task_open || progress.in_flight.is_some() {
            return;
        }
        let Some(frame) = progress.frame.clone() else {
            return;
        };
        let Some(step) = progress.script.pop_front() else {
            return;
        };
        let (kind, expected) = match step {
            Step::Click {
                x,
                y,
                expect_change,
            } => {
                let target = ProposalTarget {
                    space: CoordinateSpace::FullDisplayNormalized,
                    x: NormCoord::new(x.min(NormCoord::MAX)).expect("clamped to the valid range"),
                    y: NormCoord::new(y.min(NormCoord::MAX)).expect("clamped to the valid range"),
                    accessibility_ref: None,
                };
                let expected = expect_change.then(|| {
                    let (px, py) = pixel_position(&target, &frame);
                    ExpectedEffect::RegionChanged {
                        region: Region::new(px.saturating_sub(20), py.saturating_sub(20), 40, 40),
                    }
                });
                (
                    ProposedKind::Click {
                        target,
                        button: MouseButton::Left,
                    },
                    expected,
                )
            }
            Step::Press { chord } => (
                ProposedKind::Key {
                    target: None,
                    chord,
                },
                None,
            ),
            Step::Type { text } => {
                let expected = Some(ExpectedEffect::TextPresent {
                    region: None,
                    text: text.clone(),
                });
                (
                    ProposedKind::Type {
                        text,
                        input_mode: TextInputMode::Keystroke,
                    },
                    expected,
                )
            }
            Step::Wait { duration_ms } => (ProposedKind::Wait { duration_ms }, None),
            Step::Done { summary } => (ProposedKind::Done { summary }, None),
        };
        let proposal = ProposedAction {
            proposal_id: format!("scripted-{}", self.proposals.fetch_add(1, Ordering::SeqCst)),
            planner_id: "scripted".to_owned(),
            kind,
            // the model names the frame it reasoned about
            basis: ProposalBasis::DeclaredFrame(frame.frame_id),
            rationale_summary: None,
            expected_effect: expected,
            proposed_expiry_ms: None,
            model_risk_hint: None,
        };
        let proposal_id = proposal.proposal_id.clone();
        let _ = self.spoken.send(ModelOutput::Proposal(proposal));
        progress.in_flight = Some(proposal_id);
    }
}

#[async_trait::async_trait]
impl ModelAdapter for ScriptedModel {
    fn describe(&self) -> (String, String) {
        ("scripted".to_owned(), "scripted-1".to_owned())
    }

    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            mode: ModelMode::StreamingTurn,
            adapter_name: String::new(),
            model_name: String::new(),
            streaming_audio_input: false,
            streaming_video_input: true,
            simultaneous_audio_video: false,
            full_duplex_output: false,
            incremental_action_output: true,
            barge_in: false,
            server_side_vad: false,
            supports_frame_reference: true,
            supports_tool_schema: true,
            supports_session_resume: false,
            max_video_fps: Some(10.0),
            accepted_video_codecs: vec!["rgba8".to_owned()],
        }
    }

    async fn task(&self, _task: &TaskView) -> Result<(), AdapterError> {
        let mut progress = self.progress.lock().expect("scripted model lock");
        progress.task_open = true;
        self.advance(&mut progress);
        Ok(())
    }

    async fn frame(&self, frame: &FrameView) -> Result<(), AdapterError> {
        let mut progress = self.progress.lock().expect("scripted model lock");
        progress.frame = Some(frame.meta.clone());
        self.advance(&mut progress);
        Ok(())
    }

    async fn feedback(&self, feedback: &Feedback) -> Result<(), AdapterError> {
        let mut progress = self.progress.lock().expect("scripted model lock");
        match feedback {
            Feedback::ProposalRejected { proposal_id, .. } => {
                if progress.in_flight.as_deref() == Some(proposal_id.as_str()) {
                    // refused: wait for the screen to move on before trying the next thing
                    progress.in_flight = None;
                    progress.frame = None;
                }
            }
            Feedback::ActionState { to, .. } if to.is_terminal() => {
                progress.in_flight = None;
            }
            Feedback::Stopped { .. } | Feedback::Takeover { .. } => {
                progress.in_flight = None;
                progress.frame = None;
            }
            Feedback::TaskState { state } if state.is_terminal() => {
                progress.task_open = false;
            }
            _ => {}
        }
        self.advance(&mut progress);
        Ok(())
    }

    async fn next_output(&self) -> Result<ModelOutput, AdapterError> {
        match self.heard.lock().await.recv().await {
            Some(output) => Ok(output),
            None => Err(AdapterError::Unreachable(
                "the scripted model was dropped".to_owned(),
            )),
        }
    }
}

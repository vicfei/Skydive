//! A model behind an OpenAI-compatible chat API (design §6, §12.8).
//!
//! The model only ever suggests. A suggestion costs one request: the task,
//! what became of the suggestions before it, and the newest frame as a JPEG.
//! The answer is read strictly. Anything that is not exactly one action in the
//! agreed shape is dropped, and the model is asked again on a later frame; a
//! model that keeps answering badly is called unreachable. What is well-formed
//! becomes a proposal on the frame the model was shown, and the core decides
//! everything else.
//!
//! Like the scripted model, this one says one thing at a time and waits for
//! the core's word before the next. It is never asked because a frame arrived:
//! only when it is its turn, and on a frame captured after the core was done
//! with what it said before. Its word that the task is done is put to the user
//! as a question; when the user does not agree, it is told so and asked again.

mod image;
mod transport;
mod wire;

use skydive_gateway::{AdapterError, Feedback, FrameView, ModelAdapter, ModelOutput, TaskView};
use skydive_protocol::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

pub use transport::{ChatTransport, HttpTransport, TransportError};
pub use wire::{ChatRequest, ContentPart, Image, Message};

/// The adapter's name, as the capability report gives it.
pub const ADAPTER_NAME: &str = "openai-compatible-http";

/// What can be tuned about how the model is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdapterConfig {
    /// No side of a frame is longer than this when it is sent. Zero sends frames as they are.
    pub max_side: u32,
    pub jpeg_quality: u8,
    /// The most the model may say in one answer.
    pub max_tokens: u32,
    /// After an answer that is not one action in the agreed shape, the model
    /// is not asked again until this much time has passed.
    pub retry_after_bad_answer: Duration,
    /// How many lines of what happened before go into each request.
    pub history_lines: usize,
    /// Bad answers in a row after which the model is called unreachable.
    pub patience: u32,
}

impl Default for AdapterConfig {
    fn default() -> Self {
        Self {
            // enough for a vision model to read a line of text on a 1080p screen
            max_side: 1280,
            jpeg_quality: 80,
            max_tokens: 600,
            retry_after_bad_answer: Duration::from_millis(1_500),
            history_lines: 8,
            patience: 3,
        }
    }
}

/// A frame as the gateway handed it over, kept unencoded: a frame that is
/// superseded before the model looks is never encoded at all.
#[derive(Clone)]
struct KeptFrame {
    meta: FrameMeta,
    pixels: Arc<[u8]>,
    age_ms: u64,
    delayed: bool,
}

/// A proposal that is with the core.
struct InFlight {
    proposal_id: String,
    action_id: Option<ActionId>,
    /// What was suggested, in a few words, for the history the model reads.
    what: String,
    /// The model said the task is done.
    done: bool,
    /// What the user answered when asked about it, once they have.
    decided: Option<bool>,
}

#[derive(Default)]
struct State {
    task: Option<TaskView>,
    frame: Option<KeptFrame>,
    /// A frame has arrived that the model has not been shown.
    unseen: bool,
    /// What became of the model's suggestions, oldest first.
    history: VecDeque<String>,
    in_flight: Option<InFlight>,
    /// The model is not asked before this, after a bad answer.
    not_before: Option<Instant>,
    bad_answers: u32,
}

/// What the adapter asks for once it has looked at what it has.
enum Turn {
    /// It is the model's turn, on this frame.
    Ask {
        task: TaskView,
        frame: KeptFrame,
        history: Vec<String>,
    },
    /// Nothing to ask yet. Wakes at the given instant, if at all.
    Wait(Option<Instant>),
    /// The model has answered badly too many times in a row.
    GiveUp(String),
}

/// A model behind an OpenAI-compatible chat API.
pub struct HttpModel {
    model: String,
    config: AdapterConfig,
    transport: Arc<dyn ChatTransport>,
    state: Mutex<State>,
    /// Bumped whenever the state changes, for the one who waits for a turn.
    changed: watch::Sender<u64>,
    proposals: AtomicU64,
}

impl HttpModel {
    pub fn new(
        model: impl Into<String>,
        transport: Arc<dyn ChatTransport>,
        config: AdapterConfig,
    ) -> Arc<Self> {
        let (changed, _) = watch::channel(0);
        Arc::new(Self {
            model: model.into(),
            config,
            transport,
            state: Mutex::new(State::default()),
            changed,
            proposals: AtomicU64::new(1),
        })
    }

    /// The model's name, as the capability report gives it.
    pub fn model(&self) -> &str {
        &self.model
    }

    fn changed(&self) {
        self.changed.send_modify(|changes| *changes += 1);
    }

    fn turn(&self) -> Turn {
        let mut state = self.state.lock().expect("model state lock");
        if state.bad_answers >= self.config.patience {
            return Turn::GiveUp(format!(
                "{} answers in a row were not one action in the agreed shape",
                state.bad_answers
            ));
        }
        let Some(task) = state.task.clone() else {
            return Turn::Wait(None);
        };
        if state.in_flight.is_some() || !state.unseen {
            return Turn::Wait(None);
        }
        if state
            .not_before
            .is_some_and(|not_before| not_before > Instant::now())
        {
            return Turn::Wait(state.not_before);
        }
        // the frame is taken: one look per frame, and a frame that cannot be sent is not sent twice
        let Some(frame) = state.frame.take() else {
            return Turn::Wait(None);
        };
        state.unseen = false;
        state.not_before = None;
        let history = state
            .history
            .iter()
            .rev()
            .take(self.config.history_lines)
            .rev()
            .cloned()
            .collect();
        Turn::Ask {
            task,
            frame,
            history,
        }
    }

    /// Notes how a request ended. Returns whether the answer is still worth
    /// saying: a task that ended while the model was thinking takes nothing with it.
    fn settled(
        &self,
        asked: &TaskView,
        outcome: Result<(ProposedAction, String), String>,
    ) -> Option<Result<ModelOutput, AdapterError>> {
        let mut state = self.state.lock().expect("model state lock");
        let task_gone = state
            .task
            .as_ref()
            .is_none_or(|task| task.task_id != asked.task_id);
        match outcome {
            Ok((proposal, what)) if !task_gone => {
                state.bad_answers = 0;
                let done = matches!(proposal.kind, ProposedKind::Done { .. });
                state.in_flight = Some(InFlight {
                    proposal_id: proposal.proposal_id.clone(),
                    action_id: None,
                    what,
                    done,
                    decided: None,
                });
                Some(Ok(ModelOutput::Proposal(proposal)))
            }
            Ok(_) => None,
            Err(reason) => {
                state.bad_answers += 1;
                state.not_before = Some(Instant::now() + self.config.retry_after_bad_answer);
                if state.bad_answers >= self.config.patience {
                    return Some(Err(AdapterError::Unreachable(format!(
                        "{} answers in a row were not one action in the agreed shape; the last one: {reason}",
                        state.bad_answers
                    ))));
                }
                tracing::warn!(reason, "the model's answer was dropped");
                None
            }
        }
    }
}

#[async_trait::async_trait]
impl ModelAdapter for HttpModel {
    fn describe(&self) -> (String, String) {
        (ADAPTER_NAME.to_owned(), self.model.clone())
    }

    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            mode: ModelMode::StreamingTurn,
            adapter_name: String::new(),
            model_name: String::new(),
            streaming_audio_input: false,
            // one screenshot per request, not a stream
            streaming_video_input: false,
            simultaneous_audio_video: false,
            full_duplex_output: false,
            // one action per answer
            incremental_action_output: true,
            barge_in: false,
            server_side_vad: false,
            // a chat model cannot echo a frame id: it is shown one, and says
            // what it would do. The gateway infers the basis, and the core
            // re-verifies the target before a permit (design 5.6, 6.2).
            supports_frame_reference: false,
            // the answer is asked for as JSON in the prompt, not through tool calls
            supports_tool_schema: false,
            supports_session_resume: false,
            // the model looks when it is its turn; polling faster shows it nothing new
            max_video_fps: Some(2.0),
            accepted_video_codecs: vec!["jpeg".to_owned()],
        }
    }

    async fn task(&self, task: &TaskView) -> Result<(), AdapterError> {
        let mut state = self.state.lock().expect("model state lock");
        // A task that continues after an interruption, or that supersedes the one
        // it was given before, keeps what happened before it. A new one starts clean.
        let continues = state.task.as_ref().is_some_and(|current| {
            current.task_id == task.task_id || task.supersedes_task_id == Some(current.task_id)
        });
        if !continues {
            state.history.clear();
        }
        state.task = Some(task.clone());
        // whatever was with the core is void, and the screen has to be looked at again
        state.in_flight = None;
        state.unseen = false;
        drop(state);
        self.changed();
        Ok(())
    }

    async fn frame(&self, frame: &FrameView) -> Result<(), AdapterError> {
        let mut state = self.state.lock().expect("model state lock");
        state.frame = Some(KeptFrame {
            meta: frame.meta.clone(),
            pixels: frame.pixels.clone(),
            age_ms: frame.age_ms,
            delayed: frame.delayed,
        });
        state.unseen = true;
        drop(state);
        self.changed();
        Ok(())
    }

    async fn feedback(&self, feedback: &Feedback) -> Result<(), AdapterError> {
        let mut state = self.state.lock().expect("model state lock");
        let mut note = None;
        match feedback {
            Feedback::ProposalAccepted {
                proposal_id,
                action_id,
            } => {
                if let Some(in_flight) = state
                    .in_flight
                    .as_mut()
                    .filter(|in_flight| in_flight.proposal_id == *proposal_id)
                {
                    in_flight.action_id = Some(*action_id);
                    note = Some(format!("You {}: accepted.", in_flight.what));
                }
            }
            Feedback::ProposalRejected {
                proposal_id,
                reason,
            } => {
                if let Some(in_flight) = state
                    .in_flight
                    .take_if(|in_flight| in_flight.proposal_id == *proposal_id)
                {
                    note = Some(format!("You {}: refused, {reason}.", in_flight.what));
                    look_again(&mut state);
                }
            }
            // the question about a suggestion was answered; what became of it follows
            Feedback::Decision { action_id, allow } => {
                if let Some(in_flight) = state
                    .in_flight
                    .as_mut()
                    .filter(|in_flight| in_flight.action_id == Some(*action_id))
                {
                    in_flight.decided = Some(*allow);
                }
            }
            Feedback::ActionState { action_id, to, .. } if to.is_terminal() => {
                if let Some(in_flight) = state
                    .in_flight
                    .take_if(|in_flight| in_flight.action_id == Some(*action_id))
                {
                    note = Some(match (in_flight.done, in_flight.decided) {
                        // the model said the task is done, and the user was asked
                        (true, Some(true)) => format!(
                            "You {}: the user agrees that the task is done.",
                            in_flight.what
                        ),
                        (true, Some(false)) => format!(
                            "You {}: the user does not agree that the task is done. Look at the screen again and keep going.",
                            in_flight.what
                        ),
                        (_, Some(false)) if *to == ActionState::Expired => format!(
                            "You {}: nobody answered in time, so it was not approved.",
                            in_flight.what
                        ),
                        (_, Some(false)) => format!("You {}: the user refused.", in_flight.what),
                        _ => format!("You {}: {to}.", in_flight.what),
                    });
                    look_again(&mut state);
                }
            }
            Feedback::TaskState { state: task_state } if task_state.is_terminal() => {
                note = Some(format!("The task ended: {task_state}."));
                state.task = None;
                state.in_flight = None;
            }
            Feedback::Stopped { reason } => {
                note = Some(format!("The user stopped you: {reason}."));
                state.in_flight = None;
                look_again(&mut state);
            }
            Feedback::Takeover { signal } => {
                note = Some(format!("The user took over: {signal}."));
                state.in_flight = None;
                look_again(&mut state);
            }
            // everything the model said before is void, and the core is not waiting for any of it
            Feedback::EpochAdvanced { .. } => {
                state.in_flight = None;
                look_again(&mut state);
            }
            _ => {}
        }
        if let Some(note) = note {
            state.history.push_back(note);
            while state.history.len() > self.config.history_lines {
                state.history.pop_front();
            }
        }
        drop(state);
        self.changed();
        Ok(())
    }

    async fn next_output(&self) -> Result<ModelOutput, AdapterError> {
        let mut changes = self.changed.subscribe();
        loop {
            let turn = loop {
                match self.turn() {
                    Turn::Wait(None) => {
                        let _ = changes.changed().await;
                    }
                    Turn::Wait(Some(until)) => {
                        tokio::select! {
                            _ = changes.changed() => {}
                            () = tokio::time::sleep_until(until) => {}
                        }
                    }
                    Turn::GiveUp(reason) => return Err(AdapterError::Unreachable(reason)),
                    turn => break turn,
                }
            };
            let Turn::Ask {
                task,
                frame,
                history,
            } = turn
            else {
                unreachable!("the other turns returned above")
            };

            let (width, height) = (frame.meta.pixel_width, frame.meta.pixel_height);
            let (max_side, quality) = (self.config.max_side, self.config.jpeg_quality);
            let pixels = frame.pixels.clone();
            // a frame is a few megabytes; encoding one is not the async thread's work
            let picture = tokio::task::spawn_blocking(move || {
                image::encode(&pixels, width, height, max_side, quality)
            })
            .await
            .unwrap_or_else(|joined| Err(format!("the frame could not be encoded: {joined}")));

            let outcome = match picture {
                // nothing can be shown on a frame that does not add up; the next one is all there is to wait for
                Err(reason) => Err(reason),
                Ok(picture) => {
                    let request = ChatRequest {
                        model: self.model.clone(),
                        max_tokens: self.config.max_tokens,
                        messages: vec![
                            Message::System {
                                content: wire::SYSTEM_PROMPT.to_owned(),
                            },
                            wire::user_message(&wire::Turn {
                                task: &task.user_intent,
                                history: &history,
                                frame: &frame.meta,
                                picture: &picture,
                                age_ms: frame.age_ms,
                                delayed: frame.delayed,
                            }),
                        ],
                    };
                    let number = self.proposals.fetch_add(1, Ordering::Relaxed);
                    match self.transport.complete(&request).await {
                        Ok(answer) => wire::read_answer(
                            &answer,
                            &frame.meta,
                            &self.model,
                            proposal_id(number),
                        ),
                        Err(error) => Err(error.to_string()),
                    }
                }
            };
            // None: the answer was dropped, or the task ended while the model thought about it
            if let Some(output) = self.settled(&task, outcome) {
                return output;
            }
        }
    }
}

/// Whatever frames came in while a suggestion was with the core show the
/// screen from before the core was done with it. The next look waits for a
/// frame captured after that.
fn look_again(state: &mut State) {
    state.unseen = false;
}

fn proposal_id(number: u64) -> String {
    format!("http-{number}")
}

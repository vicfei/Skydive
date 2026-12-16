//! What the tests share: a transport that says what it is told to, frames, and ways of asking.

// each test binary takes what it needs of this
#![allow(dead_code)]

use base64::Engine;
use skydive_gateway::{AdapterError, FrameView, ModelAdapter, ModelOutput, TaskView};
use skydive_model_http::{ChatRequest, ChatTransport, HttpModel, TransportError};
use skydive_protocol::*;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const CLICK: &str = r#"{"rationale":"The lamp is off.","action":{"kind":"click","x":250,"y":400},
    "expected_effect":{"region_changed":{"x":125,"y":300,"w":250,"h":200}}}"#;
pub const TYPE: &str = r#"{"rationale":"The Message entry has focus.","action":{"kind":"type","text":"hello"},
    "expected_effect":{"text_present":{"text":"hello"}}}"#;
pub const DONE: &str = r#"{"rationale":"The lamp is on and it says hello.","action":{"kind":"done","summary":"The lamp is on and it says hello."},"expected_effect":null}"#;

/// Says what it was told to say, and remembers what it was asked.
pub struct Scripted {
    pub answers: Mutex<VecDeque<Result<String, TransportError>>>,
    pub requests: Mutex<Vec<ChatRequest>>,
}

impl Scripted {
    pub fn new(answers: impl IntoIterator<Item = Result<String, TransportError>>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
        })
    }

    pub fn asked(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    pub fn request(&self, which: usize) -> ChatRequest {
        self.requests.lock().unwrap()[which].clone()
    }
}

#[async_trait::async_trait]
impl ChatTransport for Scripted {
    async fn complete(&self, request: &ChatRequest) -> Result<String, TransportError> {
        self.requests.lock().unwrap().push(request.clone());
        self.answers.lock().unwrap().pop_front().unwrap_or_else(|| {
            Err(TransportError::Malformed {
                detail: "nothing left to say".to_owned(),
            })
        })
    }
}

/// Says one thing, once it is released.
pub struct Released {
    pub release: Arc<tokio::sync::Notify>,
    pub answer: String,
}

#[async_trait::async_trait]
impl ChatTransport for Released {
    async fn complete(&self, _request: &ChatRequest) -> Result<String, TransportError> {
        self.release.notified().await;
        Ok(self.answer.clone())
    }
}

pub fn task() -> TaskView {
    TaskView {
        task_id: TaskId::new(),
        supersedes_task_id: None,
        generation: Generation(0),
        model_epoch: ModelEpoch(1),
        user_intent: "switch the lamp on".to_owned(),
    }
}

/// A 320x200 frame in one shade of grey.
pub fn frame(id: u64, shade: u8) -> FrameView {
    FrameView {
        meta: FrameMeta {
            session_id: SessionId::new(),
            frame_id: FrameId(id),
            captured_mono_ns: 0,
            display_id: 0,
            screen_config_id: String::new(),
            capture_rect: Region::new(0, 0, 320, 200),
            pixel_width: 320,
            pixel_height: 200,
            scale_factor_milli: 1000,
            cause: CaptureCause::Periodic,
            keyframe: id == 1,
            content_hash: None,
            window_snapshot: WindowSnapshot {
                app_class: None,
                window_title: None,
                window_id: None,
                focus_id: None,
                controlled_test_app: false,
            },
        },
        pixels: Arc::from(vec![shade; 320 * 200 * 4]),
        age_ms: 5,
        delayed: false,
    }
}

pub async fn says(model: &HttpModel) -> Result<ModelOutput, AdapterError> {
    tokio::time::timeout(Duration::from_secs(5), model.next_output())
        .await
        .expect("the model said something")
}

/// Waits a moment, and checks that the model was not asked anything: there
/// was nothing to ask.
pub async fn asks_nothing(model: &HttpModel) {
    let asked = tokio::time::timeout(Duration::from_millis(60), model.next_output()).await;
    assert!(asked.is_err(), "the model had nothing to say: {asked:?}");
}

/// The text and the image of a request's user message.
pub fn shown(request: &ChatRequest) -> (String, Vec<u8>) {
    let [_, skydive_model_http::Message::User { content }] = &request.messages[..] else {
        panic!("a request is a system message and a user message")
    };
    let [skydive_model_http::ContentPart::Text { text }, skydive_model_http::ContentPart::ImageUrl { image_url }] =
        &content[..]
    else {
        panic!("the user message shows text and a screenshot")
    };
    let url = image_url
        .url
        .strip_prefix("data:image/jpeg;base64,")
        .expect("a JPEG data URL");
    (
        text.clone(),
        base64::engine::general_purpose::STANDARD
            .decode(url)
            .unwrap(),
    )
}

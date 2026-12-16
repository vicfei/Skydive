//! One task on the virtual desktop, with a real model behind an
//! OpenAI-compatible chat API.
//!
//! ```sh
//! export SKYDIVE_MODEL_BASE_URL=https://your-endpoint/v1   # or OPENAI_BASE_URL
//! export SKYDIVE_MODEL_API_KEY=...                         # or OPENAI_API_KEY
//! export SKYDIVE_MODEL=your-vision-model                   # or OPENAI_MODEL
//! cargo run -p skydive-model-http --example virtual_task -- "…the task…"
//! ```
//!
//! Nothing here reaches a real desktop. The screen is the virtual one, 320x200
//! pixels, with two coloured blocks and nowhere that shows typed text. What is
//! real is the model, the HTTP, and the core: every suggestion goes through the
//! gates, and nothing reaches the "desktop" without a permit.
//!
//! The core asks the user two things here: may the model type, and, when the
//! model says the task is done, does the user agree (design §8.4). The example
//! answers yes to both, and says so.

use skydive_action::{ControlInfo, StaticProbe};
use skydive_core::Core;
use skydive_desktop::VirtualDesktop;
use skydive_gateway::{run_with, GatewayConfig, ModelAdapter};
use skydive_model_http::{
    AdapterConfig, ChatRequest, ChatTransport, ContentPart, HttpModel, HttpTransport, Message,
    TransportError,
};
use skydive_protocol::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEFAULT_TASK: &str = "The screenshot shows a test interface with two coloured blocks on a light background. \
    Click the left block once: it is the lamp, and it is on when it is green. \
    Then type the text hello. Typed text does not show on screen; the feedback says when it was typed. \
    When the lamp is green and hello has been typed, the task is done.";

/// How long the example waits for something to happen before it gives up.
const IDLE_LIMIT: Duration = Duration::from_secs(30);
/// How long the whole run may take. A request-response model answers in
/// seconds, and this run waits for several answers.
const TIME_LIMIT: Duration = Duration::from_secs(300);

fn setting(names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
}

/// The real endpoint, saying on the console what it is asked and what it answers.
struct Watched {
    inner: HttpTransport,
    requests: AtomicUsize,
}

#[async_trait::async_trait]
impl ChatTransport for Watched {
    async fn complete(&self, request: &ChatRequest) -> Result<String, TransportError> {
        let screenshot = match request.messages.last() {
            Some(Message::User { content }) => content
                .iter()
                .filter_map(|part| match part {
                    ContentPart::ImageUrl { image_url } => Some(image_url.url.len() * 3 / 4),
                    ContentPart::Text { .. } => None,
                })
                .sum::<usize>(),
            Some(Message::System { .. }) | None => 0,
        };
        let number = self.requests.fetch_add(1, Ordering::Relaxed) + 1;
        println!("→ request {number}: a {screenshot}-byte screenshot");
        let answer = self.inner.complete(request).await;
        match &answer {
            Ok(text) => println!("← answer {number}: {}", text.lines().next().unwrap_or("")),
            Err(error) => println!("← answer {number}: {error}"),
        }
        answer
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<String> = args
        .iter()
        .filter(|arg| !arg.starts_with("--"))
        .cloned()
        .collect();
    let task = if words.is_empty() {
        DEFAULT_TASK.to_owned()
    } else {
        words.join(" ")
    };
    let Some(base_url) = setting(&["SKYDIVE_MODEL_BASE_URL", "OPENAI_BASE_URL"]) else {
        eprintln!(
            "set SKYDIVE_MODEL_BASE_URL (or OPENAI_BASE_URL) to an OpenAI-compatible endpoint"
        );
        return std::process::ExitCode::from(2);
    };
    let Some(api_key) = setting(&["SKYDIVE_MODEL_API_KEY", "OPENAI_API_KEY"]) else {
        eprintln!("set SKYDIVE_MODEL_API_KEY (or OPENAI_API_KEY)");
        return std::process::ExitCode::from(2);
    };
    let Some(model) = setting(&["SKYDIVE_MODEL", "OPENAI_MODEL"]) else {
        eprintln!("set SKYDIVE_MODEL (or OPENAI_MODEL) to the name of a vision model");
        return std::process::ExitCode::from(2);
    };

    let clock: Arc<dyn Clock> = Arc::new(BoottimeClock::new());
    let desktop = Arc::new(VirtualDesktop::new(SessionId::new(), clock.clone()));
    // The default config serves this adapter as it serves any other: a chat
    // model cannot reference frames, so the gateway infers the basis and the
    // core re-verifies the target on a fresh keyframe before a permit (5.6,
    // 7.7). The model's seconds-long round trip changes nothing the core
    // trusts: the picture it acts on is taken after its word arrived.
    let core = Core::new(clock.clone())
        .desktop(desktop.clone())
        .probe(probe())
        .start()
        .expect("the core starts");
    let transport = Arc::new(Watched {
        inner: HttpTransport::new(&base_url, api_key, Duration::from_secs(60))
            .expect("an HTTP client"),
        requests: AtomicUsize::new(0),
    });
    let adapter: Arc<dyn ModelAdapter> =
        HttpModel::new(model, transport.clone(), AdapterConfig::default());
    tokio::spawn(run_with(
        GatewayConfig::default(),
        core.clone(),
        clock,
        adapter,
    ));

    // the user asks, watches, and answers the core's question with yes
    println!("task: {task}\n");
    let mut events = core.subscribe_events();
    core.start_task(task).await;
    let mut questions = 0;
    let mut idle = Instant::now();
    let deadline = Instant::now() + TIME_LIMIT;
    let (outcome, done) = loop {
        let next = tokio::time::timeout(Duration::from_millis(100), events.recv()).await;
        if let Ok(Ok(envelope)) = next {
            println!("  {}", envelope.describe());
            if let CoreEvent::ApprovalRequested { approval_id, .. } = &envelope.payload {
                questions += 1;
                // the core's own words for the question
                let asked = core
                    .snapshot()
                    .await
                    .approvals
                    .iter()
                    .find(|approval| approval.approval_id == *approval_id)
                    .map_or_else(String::new, |approval| approval.summary.clone());
                println!(
                    "  (asked: {}. The example answers: yes)",
                    asked.trim_end_matches('.')
                );
                core.decide(*approval_id, true).await;
            }
            idle = Instant::now();
        }
        let snapshot = core.snapshot().await;
        if snapshot
            .task
            .as_ref()
            .is_some_and(|task| task.completion.is_some())
        {
            break ("the task is done", true);
        }
        if !snapshot.model.connected {
            break (
                "the model could not be reached, and the core closed its connection",
                false,
            );
        }
        if idle.elapsed() > IDLE_LIMIT {
            break ("nothing happened for thirty seconds", false);
        }
        if Instant::now() > deadline {
            break ("three minutes are up", false);
        }
    };

    let snapshot = core.snapshot().await;
    core.shutdown().await;
    println!("\n{outcome}.");
    println!(
        "requests made: {}; questions answered: {questions}",
        transport.requests.load(Ordering::Relaxed)
    );
    for action in &snapshot.actions {
        println!(
            "  {:<6} {:<10}{}",
            action.kind.kind_name(),
            action.state,
            action
                .failure
                .as_ref()
                .map_or_else(String::new, |failure| format!(" ({})", failure.code))
        );
    }
    println!(
        "the lamp is {}; the desktop was given {} sub-operations",
        if desktop.widgets()[0].toggled {
            "on"
        } else {
            "off"
        },
        desktop.dispatches().len()
    );
    if done {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::from(1)
    }
}

/// The virtual desktop's two blocks and its focus, as a semantic probe knows them.
fn probe() -> Arc<StaticProbe> {
    let control = |role: &str, name: &str| ControlInfo {
        role: role.to_owned(),
        name: name.to_owned(),
        states: vec![],
        secure_input: false,
    };
    Arc::new(StaticProbe {
        provider: "virtual-accessibility",
        controls: vec![
            (
                Region::new(40, 60, 80, 40),
                control("push_button", "Toggle lamp"),
            ),
            (
                Region::new(200, 60, 80, 40),
                control("push_button", "Send report"),
            ),
        ],
        focus: vec![("test-app-main".to_owned(), control("entry", "Message"))],
    })
}

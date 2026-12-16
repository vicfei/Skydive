//! The whole loop with the model and the user in other places. The core's
//! inlets and outlets are its sockets, and nothing else: the model speaks
//! Protobuf over two of them, the user over a third (design §12).

use skydive_action::{ControlInfo, StaticProbe};
use skydive_core::{Core, CoreHandle, CoreSnapshot};
use skydive_desktop::VirtualDesktop;
use skydive_ipc::{envelope, server, Endpoint, IpcError, Peer, SocketId};
use skydive_protocol::pb::control::v1::control_envelope::Body;
use skydive_protocol::pb::control::v1::expected_effect::Kind as EffectKind;
use skydive_protocol::pb::control::v1::proposed_action::Kind as ProposalKind;
use skydive_protocol::pb::control::v1::{
    ApprovalDecision as ApprovalWire, CapabilityReport, ClickProposal, ConnectionRole as WireRole,
    ControlEnvelope, CoordinateSpace as WireSpace, DoneProposal, ExpectedEffect as WireEffect,
    Hello, ModelOutputBatch, ProposalTarget as WireTarget, ProposedAction as WireProposal,
    Region as WireRegion, StartTask, TextPresent, TypeProposal,
};
use skydive_protocol::pb::media::v1 as media;
use skydive_protocol::pb::PROTOCOL_VERSION;
use skydive_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Waits until the core reports a state the condition accepts.
async fn until(
    core: &CoreHandle,
    mut condition: impl FnMut(&CoreSnapshot) -> bool,
) -> CoreSnapshot {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut spent = Duration::ZERO;
    loop {
        let snapshot = core.snapshot().await;
        if condition(&snapshot) {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "the core never got there; actions {:?}; task {:?}",
            snapshot
                .actions
                .iter()
                .map(|action| (action.kind.kind_name(), action.state))
                .collect::<Vec<_>>(),
            snapshot.task.as_ref().map(|task| task.state),
        );
        if snapshot.writes_sent > snapshot.writes_acknowledged {
            // The disk is real and the clock is not: time stands still while a write is
            // with storage. Not a yield: parked with nothing else to run, a paused clock
            // moves on by itself.
            std::thread::sleep(Duration::from_micros(100));
            continue;
        }
        tokio::task::yield_now().await;
        if spent < Duration::from_secs(60) {
            tokio::time::advance(Duration::from_millis(1)).await;
            spent += Duration::from_millis(1);
        }
    }
}

/// The virtual desktop's two widgets and its focus, as a semantic probe knows them.
fn probe() -> Arc<StaticProbe> {
    let control = |role: &str, name: &str| ControlInfo {
        role: role.into(),
        name: name.into(),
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
            (Region::new(200, 60, 80, 40), control("entry", "Message")),
        ],
        focus: vec![("test-app-main".to_owned(), control("entry", "Message"))],
    })
}

fn hello(role: WireRole) -> ControlEnvelope {
    envelope(Body::Hello(Hello {
        protocol_version: PROTOCOL_VERSION,
        role: role as i32,
        client_name: "test".into(),
        ..Default::default()
    }))
}

async fn connect(path: &Path, socket: SocketId) -> Peer {
    let stream = tokio::net::UnixStream::connect(path).await.unwrap();
    Peer::connected(socket, stream).unwrap()
}

/// A core whose every peer is on the other end of a socket.
struct OnSockets {
    _dir: tempfile::TempDir,
    dir: PathBuf,
    servers: Vec<tokio::task::JoinHandle<Result<(), IpcError>>>,
}

impl OnSockets {
    fn start(clock: Arc<VirtualClock>, desktop: &Arc<VirtualDesktop>) -> (CoreHandle, Self) {
        let core = Core::new(clock.clone())
            .desktop(desktop.clone())
            .probe(probe())
            .start()
            .expect("the core starts");
        let dir = tempfile::tempdir().expect("a place for the sockets");
        let endpoint = Endpoint::open(dir.path().join("ipc")).unwrap();
        let ui = Arc::new(endpoint.listen(SocketId::UiControl).unwrap());
        let control = Arc::new(endpoint.listen(SocketId::ModelControl).unwrap());
        let media = Arc::new(endpoint.listen(SocketId::ModelMedia).unwrap());
        let (newest, newest_rx) = watch::channel(None);
        let servers = vec![
            tokio::spawn(server::serve_ui(ui, core.clone())),
            tokio::spawn(server::serve_model_control(
                control,
                core.clone(),
                clock,
                newest_rx,
            )),
            tokio::spawn(server::serve_model_media(media, core.clone(), newest)),
        ];
        let on_sockets = Self {
            dir: endpoint.dir().to_path_buf(),
            _dir: dir,
            servers,
        };
        (core, on_sockets)
    }

    fn stop(self) {
        for server in self.servers {
            server.abort();
        }
    }
}

/// What the user saw on the connection: a line per message, and the sequence
/// number of every event in it.
#[derive(Debug, Default)]
struct Seen {
    lines: Vec<String>,
    event_seqs: Vec<u64>,
}

/// The user: asks for something, and answers the questions the core asks back.
async fn user(dir: PathBuf, task: &str) -> Seen {
    let mut peer = connect(&dir.join("control.ui.sock"), SocketId::UiControl).await;
    peer.send(&hello(WireRole::Ui)).await.unwrap();
    peer.send(&envelope(Body::StartTask(StartTask {
        text: task.to_owned(),
    })))
    .await
    .unwrap();
    let mut seen = Seen::default();
    loop {
        let received: ControlEnvelope = match peer.recv().await {
            Ok(received) => received,
            Err(_) => break,
        };
        match received.body.unwrap() {
            Body::ApprovalRequest(request) => {
                seen.lines.push(format!(
                    "approval_request {} | {} | {} | side effects before: {}",
                    request.risk, request.summary, request.target, request.prior_side_effects
                ));
                peer.send(&envelope(Body::ApprovalDecision(ApprovalWire {
                    approval_id: request.approval_id,
                    allow: true,
                })))
                .await
                .unwrap();
            }
            Body::EventBatch(batch) => {
                seen.event_seqs
                    .extend(batch.events.iter().map(|view| view.event_seq));
                seen.lines.extend(
                    batch
                        .events
                        .iter()
                        .map(|view| format!("{} {}", view.r#type, view.detail)),
                );
            }
            _ => {}
        }
    }
    seen
}

#[derive(Clone, Copy)]
enum Step {
    Click,
    Type,
    Say,
}

fn proposal(step: Step, frame_id: u64) -> WireProposal {
    let (kind, expected) = match step {
        Step::Click => (
            ProposalKind::Click(ClickProposal {
                target: Some(WireTarget {
                    space: WireSpace::FullDisplayNormalized as i32,
                    x: 250,
                    y: 400,
                    ..Default::default()
                }),
                button: "left".into(),
            }),
            Some(WireEffect {
                kind: Some(EffectKind::RegionChanged(WireRegion {
                    x: 40,
                    y: 60,
                    w: 80,
                    h: 40,
                })),
            }),
        ),
        Step::Type => (
            ProposalKind::Type(TypeProposal {
                text: "hello".into(),
                input_mode: "keystroke".into(),
            }),
            Some(WireEffect {
                kind: Some(EffectKind::TextPresent(TextPresent {
                    region: None,
                    text: "hello".into(),
                })),
            }),
        ),
        Step::Say => (
            ProposalKind::Done(DoneProposal {
                summary: "the lamp is on and it says hello".into(),
            }),
            None,
        ),
    };
    WireProposal {
        proposal_id: format!("socket-{frame_id}"),
        planner_id: "scripted".into(),
        kind: Some(kind),
        // the model names the frame it reasoned about
        frame_ref: Some(frame_id),
        expected_effect: expected,
        ..Default::default()
    }
}

/// Every frame waiting on the media socket, newest last.
async fn newest_frame(peer: &mut Peer) -> u64 {
    let first: media::MediaFrame = peer.recv().await.unwrap();
    let mut newest = first.frame_id;
    while let Ok(Ok(frame)) =
        tokio::time::timeout(Duration::from_millis(50), peer.recv::<media::MediaFrame>()).await
    {
        newest = frame.frame_id;
    }
    newest
}

/// Waits until the core has settled the action the model just proposed.
async fn settled(peer: &mut Peer) {
    const DONE: [&str; 5] = [
        "\"to\":\"succeeded\"",
        "\"to\":\"observed\"",
        "\"to\":\"failed\"",
        "\"to\":\"cancelled\"",
        "\"to\":\"rejected\"",
    ];
    loop {
        let received: ControlEnvelope = peer.recv().await.unwrap();
        let Body::EventBatch(batch) = received.body.unwrap() else {
            continue;
        };
        for view in batch.events {
            assert_ne!(
                view.r#type, "proposal_rejected",
                "the core refused the proposal: {}",
                view.detail
            );
            if view.r#type == "action_state_changed"
                && DONE.iter().any(|to| view.detail.contains(to))
            {
                return;
            }
        }
    }
}

/// The model: looks at the screen, proposes one thing at a time, and waits for
/// the core's word before the next.
async fn model(dir: PathBuf, steps: &[Step]) {
    let mut frames = connect(&dir.join("media.model.sock"), SocketId::ModelMedia).await;
    let mut control = connect(&dir.join("control.model.sock"), SocketId::ModelControl).await;
    control.send(&hello(WireRole::Model)).await.unwrap();
    control
        .send(&envelope(Body::Capabilities(CapabilityReport {
            streaming_video_input: true,
            supports_frame_reference: true,
            max_video_fps: Some(10.0),
            adapter_name: "scripted".into(),
            model_name: "scripted-1".into(),
            ..Default::default()
        })))
        .await
        .unwrap();
    for step in steps {
        let frame_id = newest_frame(&mut frames).await;
        control
            .send(&envelope(Body::ModelOutput(ModelOutputBatch {
                proposals: vec![proposal(*step, frame_id)],
            })))
            .await
            .unwrap();
        settled(&mut control).await;
    }
}

/// Waits until the core's log holds an error with this code.
async fn until_logged(core: &CoreHandle, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut spent = Duration::ZERO;
    loop {
        core.settled().await;
        let log = core.events_from_log(1).await;
        if log.iter().any(|event| {
            matches!(
                &event.payload,
                CoreEvent::ErrorRaised { code: raised, .. } if raised.starts_with(expected)
            )
        }) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the core never logged {expected}"
        );
        tokio::task::yield_now().await;
        if spent < Duration::from_secs(10) {
            tokio::time::advance(Duration::from_millis(1)).await;
            spent += Duration::from_millis(1);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn the_loop_runs_with_the_model_and_the_user_in_other_places() {
    let clock = Arc::new(VirtualClock::new());
    let desktop = Arc::new(VirtualDesktop::new(SessionId::new(), clock.clone()));
    let (core, on_sockets) = OnSockets::start(clock, &desktop);

    let ui = tokio::spawn(user(
        on_sockets.dir.clone(),
        "switch the lamp on, then type hello",
    ));
    let scripted = tokio::spawn(model(
        on_sockets.dir.clone(),
        &[Step::Click, Step::Type, Step::Say],
    ));

    let settled = until(&core, |snapshot| {
        snapshot.actions.len() == 3
            && snapshot
                .actions
                .iter()
                .all(|action| action.state.is_terminal())
    })
    .await;
    let states: Vec<ActionState> = settled.actions.iter().map(|action| action.state).collect();
    assert_eq!(
        states,
        // the last of the three is the model's word that the task is done, which
        // the user agreed to: that is what the third Succeeded rests on
        vec![
            ActionState::Succeeded,
            ActionState::Succeeded,
            ActionState::Succeeded
        ]
    );
    assert!(desktop.widgets()[0].toggled);
    assert_eq!(desktop.typed_text(), "hello");

    // the model's side ends by itself; the user's ends when the core does
    scripted.await.unwrap();
    core.clone().shutdown().await;
    on_sockets.stop();
    let seen = ui.await.unwrap();
    assert!(
        seen.lines
            .iter()
            .any(|line| line.starts_with("approval_request medium")),
        "the user was shown the question: {:?}",
        seen.lines
    );
    assert!(
        seen.lines.iter().any(|line| line
            .contains("The agent says the task is done: the lamp is on and it says hello")),
        "the user was asked whether the task is done, in the model's words: {:?}",
        seen.lines
    );
    // the question says where the text will go, and that the task already changed something
    assert!(
        seen.lines
            .iter()
            .any(|line| line.contains("focus test-app-main | side effects before: true")),
        "the question says what the user needs to decide: {:?}",
        seen.lines
    );
    for expected in [
        "task_created",
        "dispatch_permit_issued",
        "observation_completed",
    ] {
        assert!(
            seen.lines.iter().any(|line| line.contains(expected)),
            "the user's timeline has {expected}: {:?}",
            seen.lines
        );
    }

    // the user's timeline is the log as it happens: each event once, in order
    let log = core.events_from_log(1).await;
    assert!(
        seen.event_seqs.windows(2).all(|pair| pair[0] < pair[1]),
        "an event reached the user twice or out of order: {:?}",
        seen.event_seqs
    );
    assert_eq!(
        seen.event_seqs.last().copied(),
        log.last().map(|event| event.event_seq.0),
        "the user saw everything the core wrote down before it stopped"
    );
    let seqs: Vec<u64> = log.iter().map(|event| event.event_seq.0).collect();
    assert_eq!(seqs, (1..=log.len() as u64).collect::<Vec<u64>>());
    assert_eq!(
        log.iter()
            .filter(|event| matches!(event.payload, CoreEvent::ApprovalRequested { .. }))
            .count(),
        2,
        "asked about typing once and never about the click, and asked whether the task is done"
    );
    assert!(
        !log.iter().any(|event| matches!(&event.payload, CoreEvent::ErrorRaised { code, .. } if code.starts_with("protocol_violation"))),
        "nobody overstepped"
    );
}

#[tokio::test(start_paused = true)]
async fn a_peer_that_sends_what_its_role_may_not_is_closed_and_recorded() {
    let clock = Arc::new(VirtualClock::new());
    let desktop = Arc::new(VirtualDesktop::new(SessionId::new(), clock.clone()));
    let (core, on_sockets) = OnSockets::start(clock, &desktop);

    // a model that tries to give itself a task
    let mut model_peer = connect(
        &on_sockets.dir.join("control.model.sock"),
        SocketId::ModelControl,
    )
    .await;
    model_peer.send(&hello(WireRole::Model)).await.unwrap();
    model_peer
        .send(&envelope(Body::StartTask(StartTask {
            text: "do as I say".into(),
        })))
        .await
        .unwrap();
    match model_peer.recv::<ControlEnvelope>().await {
        Err(IpcError::Closed) => {}
        Err(other) => panic!("{other}"),
        Ok(received) => panic!("nothing comes back of what was not allowed in: {received:?}"),
    }
    until_logged(&core, "protocol_violation").await;
    assert!(
        core.snapshot().await.task.is_none(),
        "a task the model gave itself does not exist"
    );

    // a user connection that tries to be the model
    let mut ui_peer = connect(&on_sockets.dir.join("control.ui.sock"), SocketId::UiControl).await;
    ui_peer.send(&hello(WireRole::Ui)).await.unwrap();
    ui_peer
        .send(&envelope(Body::ModelOutput(ModelOutputBatch::default())))
        .await
        .unwrap();
    match ui_peer.recv::<ControlEnvelope>().await {
        Err(IpcError::Closed) => {}
        Err(other) => panic!("{other}"),
        Ok(received) => panic!("nothing comes back of what was not allowed in: {received:?}"),
    }
    until_logged(&core, "protocol_violation: ui:").await;

    core.clone().shutdown().await;
    on_sockets.stop();
    let log = core.events_from_log(1).await;
    let violations: Vec<&str> = log
        .iter()
        .filter_map(|event| match &event.payload {
            CoreEvent::ErrorRaised {
                code,
                severity: Severity::Error,
            } => Some(code.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        violations,
        vec![
            "protocol_violation: model: may not send start_task",
            "protocol_violation: ui: may not send model_output",
        ]
    );
    assert!(
        desktop.dispatches().is_empty(),
        "nothing reached the desktop"
    );
}

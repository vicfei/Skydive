//! The core's side of its sockets (design §12.1, §12.3).
//!
//! What comes in is handed to the core through its inlets, exactly as an
//! in-process gateway or UI would hand it; what the core decides goes out to
//! the peers it is for. A peer that sends what its role may not send is
//! closed, and the violation goes on the core's record.
//!
//! The sockets belong to the core. When it stops, each connection says what
//! the core said last and closes, and the socket files go with it.

use crate::convert;
use crate::{IpcError, Peer, RoleListener};
use skydive_core::{CoreHandle, FrameOut, ModelEvent};
use skydive_protocol::pb::control::v1 as wire;
use skydive_protocol::pb::control::v1::control_envelope::Body;
use skydive_protocol::pb::media::v1 as media_wire;
use skydive_protocol::pb::PROTOCOL_VERSION;
use skydive_protocol::*;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;

/// How long connections still open when the core stops have to deliver what
/// it said last, before they are dropped.
const CLOSE_GRACE: Duration = Duration::from_secs(2);

/// Serves the UI's control socket until the core stops or the task is stopped.
/// The connections it accepted belong to it: when it ends, they end, and every
/// UI learns that the core is gone by its connection closing.
pub async fn serve_ui(listener: Arc<RoleListener>, core: CoreHandle) -> Result<(), IpcError> {
    accept_loop(&listener, &core, ui_connection).await
}

/// Serves the model's control socket until the core stops or the task is
/// stopped, as [`serve_ui`] does.
pub async fn serve_model_control(
    listener: Arc<RoleListener>,
    core: CoreHandle,
    clock: Arc<dyn Clock>,
    newest_sent: watch::Receiver<Option<FrameId>>,
) -> Result<(), IpcError> {
    accept_loop(&listener, &core, move |peer, core| {
        model_connection(peer, core, clock.clone(), newest_sent.clone())
    })
    .await
}

async fn accept_loop<F, Fut>(
    listener: &RoleListener,
    core: &CoreHandle,
    serve: F,
) -> Result<(), IpcError>
where
    F: Fn(Peer, CoreHandle) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let peer = accepted?;
                connections.spawn(serve(peer, core.clone()));
            }
            // a connection that ended is reaped here, so that none outlives the core's interest in it
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            // the core is gone: every connection finishes what it was saying, and the socket with them
            () = core.stopped() => {
                let _ = tokio::time::timeout(CLOSE_GRACE, connections.join_all()).await;
                return Ok(());
            }
        }
    }
}

/// Streams the core's frames to the model on the media socket, one connection
/// at a time: a model that reconnects takes the place of the one before it.
/// It ends when the core does, or when the task is stopped.
///
/// Media has its own socket so that video never blocks a Stop or a proposal
/// (design §12.1). The frame leaves the core as soon as the model can take it;
/// how old it is when it arrives is for the model to see and tell.
pub async fn serve_model_media(
    listener: Arc<RoleListener>,
    core: CoreHandle,
    newest_sent: watch::Sender<Option<FrameId>>,
) -> Result<(), IpcError> {
    let frames = core.take_frames().expect("the frame outlet is taken once");
    let session_id = core.session_id().to_string();
    loop {
        tokio::select! {
            () = core.stopped() => return Ok(()),
            accepted = listener.accept() => {
                let mut peer = accepted?;
                let mut media_seq = 0;
                loop {
                    tokio::select! {
                        () = core.stopped() => return Ok(()),
                        frame = frames.recv() => {
                            // no core, no frames
                            let Some(frame) = frame else {
                                return Ok(());
                            };
                            media_seq += 1;
                            let message = media_frame(&session_id, media_seq, &frame);
                            newest_sent.send_replace(Some(frame.meta.frame_id));
                            if peer.send(&message).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
}

fn media_frame(session_id: &str, media_seq: u64, frame: &FrameOut) -> media_wire::MediaFrame {
    let meta = &frame.meta;
    media_wire::MediaFrame {
        protocol_version: PROTOCOL_VERSION,
        media_type: media_wire::MediaType::VideoFrame as i32,
        session_id: session_id.to_owned(),
        model_epoch: frame.model_epoch.0,
        media_seq,
        frame_id: meta.frame_id.0,
        captured_mono_ns: meta.captured_mono_ns,
        codec: media_wire::MediaCodec::Rgba as i32,
        keyframe: meta.keyframe,
        width: meta.pixel_width,
        height: meta.pixel_height,
        capture_cause: meta.cause.as_str().to_owned(),
        content_hash: meta
            .content_hash
            .as_ref()
            .map_or_else(Vec::new, |hash| hash.0.to_vec()),
        payload: frame.pixels.to_vec(),
        ..Default::default()
    }
}

async fn ui_connection(mut peer: Peer, core: CoreHandle) {
    if let Err(error) = peer.handshake().await {
        report(&core, "ui", &error).await;
        return;
    }
    let session_id = core.session_id().to_string();
    let mut events = core.subscribe_events();
    let mut stopped = false;
    loop {
        tokio::select! {
            biased;
            () = core.stopped() => {
                stopped = true;
                break;
            }
            incoming = peer.recv() => {
                let envelope: wire::ControlEnvelope = match incoming {
                    Ok(envelope) => envelope,
                    Err(error) => {
                        report(&core, "ui", &error).await;
                        break;
                    }
                };
                if let Err(violation) = peer.authorize(&envelope) {
                    core.report_violation("ui", violation.detail).await;
                    break;
                }
                // `authorize` has seen a body
                match envelope.body.unwrap_or(Body::Heartbeat(wire::Heartbeat::default())) {
                    Body::StartTask(start) => core.start_task(start.text).await,
                    Body::CancelTask(cancel) => {
                        if cancel.reason == "takeover" {
                            core.takeover("the user took over".to_owned()).await;
                        } else {
                            core.stop(cancel.reason).await;
                        }
                    }
                    Body::ResumeTask(_) => core.resume().await,
                    Body::ApprovalDecision(decision) => {
                        if let Ok(uuid) = uuid::Uuid::parse_str(&decision.approval_id) {
                            core.decide(ApprovalId::from(uuid), decision.allow).await;
                        } else {
                            core.report_violation(
                                "ui",
                                format!("{:?} is not an approval id", decision.approval_id),
                            )
                            .await;
                            break;
                        }
                    }
                    // a heartbeat proves the connection is alive, and the core says so back
                    Body::Heartbeat(_) => {
                        let mut reply = crate::envelope(Body::Heartbeat(wire::Heartbeat::default()));
                        reply.session_id = session_id.clone();
                        if peer.send(&reply).await.is_err() {
                            break;
                        }
                    }
                    Body::Hello(_) | Body::Error(_) => {}
                    _ => unreachable!("authorize refused everything else"),
                }
            }
            event = events.recv() => {
                match event {
                    Ok(event) => {
                        if !forward_to_ui(&mut peer, &core, &session_id, &event).await {
                            break;
                        }
                    }
                    // slower than the core: what it missed is still in the log, which it can read
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => break,
                }
            }
        }
    }
    // the core's last words are still the user's to hear
    if stopped {
        while let Ok(event) = events.try_recv() {
            if !forward_to_ui(&mut peer, &core, &session_id, &event).await {
                break;
            }
        }
    }
}

/// Forwards one event, and the question it asks if it asks one. Returns
/// whether the user is still listening.
async fn forward_to_ui(
    peer: &mut Peer,
    core: &CoreHandle,
    session_id: &str,
    event: &EventEnvelope,
) -> bool {
    let approval = match &event.payload {
        CoreEvent::ApprovalRequested { approval_id, .. } => {
            approval_request(core, *approval_id).await
        }
        _ => None,
    };
    let mut batch = crate::envelope(Body::EventBatch(wire::EventBatch {
        events: vec![convert::event_view(event)],
    }));
    batch.session_id = session_id.to_owned();
    let mut listening = peer.send(&batch).await.is_ok();
    if let Some(request) = approval {
        let mut request = crate::envelope(Body::ApprovalRequest(request));
        request.session_id = session_id.to_owned();
        listening &= peer.send(&request).await.is_ok();
    }
    listening
}

/// The question the core is asking, in the words the UI shows it in.
async fn approval_request(
    core: &CoreHandle,
    approval_id: ApprovalId,
) -> Option<wire::ApprovalRequest> {
    let snapshot = core.snapshot().await;
    let approval = snapshot
        .approvals
        .iter()
        .find(|approval| approval.approval_id == approval_id)?;
    let action = snapshot
        .actions
        .iter()
        .find(|action| action.action_id == approval.action_id)?;
    // whether anything this task did before reached the OS: after that, there is no undoing the task
    let prior_side_effects = snapshot.actions.iter().any(|other| {
        other.action_id != action.action_id && other.dispatch_started_mono_ns.is_some()
    });
    Some(wire::ApprovalRequest {
        approval_id: approval.approval_id.to_string(),
        action_id: approval.action_id.to_string(),
        risk: action.risk.as_str().to_owned(),
        // what the core asked about, in its words: for a claim of being done, the claim
        summary: approval.summary.clone(),
        target: target_of(action),
        requested_mono_ns: approval.requested_mono_ns,
        expires_mono_ns: approval.expires_mono_ns,
        basis: action.context.basis_source.as_str().to_owned(),
        prior_side_effects,
    })
}

/// What the action is aimed at, as the core recorded it: a point or an
/// element, and the window and the control that had to be in front and in
/// focus for it to go there.
fn target_of(action: &Action) -> String {
    let mut parts: Vec<String> = Vec::new();
    match &action.kind {
        ActionKind::Click { target, .. }
        | ActionKind::Key {
            target: Some(target),
            ..
        }
        | ActionKind::Scroll {
            target: Some(target),
            ..
        }
        | ActionKind::Label {
            target: Some(target),
            ..
        } => parts.push(aim(target)),
        // text and keys without a point go where the focus is, and the core holds them to it (§7.4)
        _ => {}
    }
    if let Some(window) = action.preconditions.expected_window_id {
        parts.push(format!("window {window}"));
    }
    if let Some(focus) = &action.preconditions.expected_focus_id {
        parts.push(format!("focus {focus}"));
    }
    parts.join(", ")
}

/// A point on a display, or the accessibility element the point stood for.
fn aim(target: &Target) -> String {
    match &target.accessibility_ref {
        Some(reference) => format!("element {reference}"),
        None => format!(
            "({},{}) on display {}",
            target.x.value(),
            target.y.value(),
            target.display_id
        ),
    }
}

async fn model_connection(
    mut peer: Peer,
    core: CoreHandle,
    clock: Arc<dyn Clock>,
    newest_sent: watch::Receiver<Option<FrameId>>,
) {
    if let Err(error) = peer.handshake().await {
        report(&core, "model", &error).await;
        return;
    }
    let connection_id = ConnectionId::new();
    // the credentials are the kernel's; the epoch is the core's to assign, never the peer's to claim (I11)
    let identity = ConnectionIdentity {
        connection_id,
        role: ConnectionRole::Model,
        model_epoch: ModelEpoch(0),
        peer_pid: Some(peer.credentials.pid),
        peer_uid: Some(peer.credentials.uid),
    };
    let session_id = core.session_id().to_string();
    let mut events = core.subscribe_events();
    // set when the core has already been told this connection is gone
    let mut core_knows = false;
    // set when the core stopped while this connection was open
    let mut stopped = false;
    loop {
        tokio::select! {
            biased;
            () = core.stopped() => {
                stopped = true;
                break;
            }
            incoming = peer.recv() => {
                let envelope: wire::ControlEnvelope = match incoming {
                    Ok(envelope) => envelope,
                    Err(error) => {
                        report(&core, "model", &error).await;
                        break;
                    }
                };
                if let Err(violation) = peer.authorize(&envelope) {
                    // the core records it, and closes its side of a current connection itself
                    let _ = core.model().send(ModelEvent::ProtocolViolation {
                        connection_id,
                        detail: violation.detail,
                    }).await;
                    core_knows = true;
                    break;
                }
                let now = ConnectionIdentity {
                    model_epoch: core.gate().model_epoch(),
                    ..identity.clone()
                };
                match envelope.body.unwrap_or(Body::Heartbeat(wire::Heartbeat::default())) {
                    Body::Capabilities(report) => {
                        let capabilities = convert::capabilities_from_wire(&report);
                        let _ = core.model().send(ModelEvent::Capabilities { connection: now, capabilities }).await;
                    }
                    Body::ModelOutput(batch) => {
                        for proposal in batch.proposals {
                            let event = match convert::proposal_from_wire(&proposal) {
                                Ok(proposal) => ModelEvent::Proposal {
                                    proposal,
                                    connection: now.clone(),
                                    received_mono_ns: clock.now_mono_ns(),
                                    inferred_frame: *newest_sent.borrow(),
                                },
                                Err(reason) => ModelEvent::InvalidProposal {
                                    connection: now.clone(),
                                    proposal_id: proposal.proposal_id,
                                    reason,
                                },
                            };
                            if core.model().send(event).await.is_err() {
                                break;
                            }
                        }
                    }
                    // a heartbeat proves the connection is alive, not that its context is valid (design §12.3)
                    Body::Hello(_) | Body::Heartbeat(_) | Body::Error(_) => {}
                    _ => unreachable!("authorize refused everything else"),
                }
            }
            event = events.recv() => {
                match event {
                    // the model is told how its suggestions fared, never the rest of the log (design §6.1)
                    Ok(event) => {
                        if is_feedback(&event.payload) && !forward_to_model(&mut peer, &session_id, &event).await {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => break,
                }
            }
        }
    }
    if stopped {
        // how its last suggestions fared is still the model's to know
        while let Ok(event) = events.try_recv() {
            if is_feedback(&event.payload)
                && !forward_to_model(&mut peer, &session_id, &event).await
            {
                break;
            }
        }
    } else if !core_knows {
        let _ = core
            .model()
            .send(ModelEvent::Disconnected {
                connection_id,
                reason: "the model connection closed".to_owned(),
            })
            .await;
    }
}

/// Forwards one event to the model. Returns whether it is still listening.
async fn forward_to_model(peer: &mut Peer, session_id: &str, event: &EventEnvelope) -> bool {
    let mut batch = crate::envelope(Body::EventBatch(wire::EventBatch {
        events: vec![convert::event_view(event)],
    }));
    batch.session_id = session_id.to_owned();
    peer.send(&batch).await.is_ok()
}

/// What a model is told: the task it is given, and what became of its suggestions. Nothing more.
fn is_feedback(payload: &CoreEvent) -> bool {
    matches!(
        payload,
        CoreEvent::TaskCreated { .. }
            | CoreEvent::ProposalRejected { .. }
            | CoreEvent::ActionStateChanged { .. }
            | CoreEvent::TaskStateChanged { .. }
            | CoreEvent::StopRequested { .. }
            | CoreEvent::TakeoverDetected { .. }
            | CoreEvent::ModelEpochAdvanced { .. }
    )
}

/// Puts on the core's record what a peer did that the protocol does not
/// allow. A transport that merely failed is nobody's doing, and is not recorded.
async fn report(core: &CoreHandle, role: &str, error: &IpcError) {
    let detail = match error {
        IpcError::Violation(violation) => violation.detail.clone(),
        IpcError::Framing(error) => format!("a frame the protocol does not allow: {error}"),
        _ => return,
    };
    core.report_violation(role, detail).await;
}

//! The sockets themselves: private to their owner, bound to one role each,
//! with the kernel's word on who is on the other end (design §12.2, §12.3).

use skydive_ipc::{envelope, listen_all, Endpoint, IpcError, Peer, RoleListener, SocketId};
use skydive_protocol::pb::control::v1::control_envelope::Body;
use skydive_protocol::pb::control::v1::*;
use skydive_protocol::pb::framing;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;

fn hello(role: ConnectionRole) -> ControlEnvelope {
    envelope(Body::Hello(Hello {
        protocol_version: skydive_protocol::pb::PROTOCOL_VERSION,
        role: role as i32,
        client_name: "test".into(),
        ..Default::default()
    }))
}

async fn connect(path: &Path, socket: SocketId) -> Peer {
    let stream = UnixStream::connect(path).await.unwrap();
    Peer::connected(socket, stream).unwrap()
}

#[tokio::test]
async fn sockets_are_their_owner_s_private_business() {
    let dir = tempfile::tempdir().unwrap();
    let sockets = dir.path().join("ipc");
    let listeners = listen_all(&sockets).unwrap();
    assert_eq!(listeners.len(), 4);
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&sockets), 0o700, "nobody else may see the directory");
    for listener in &listeners {
        assert_eq!(
            mode(&listener.path),
            0o600,
            "{} is for its owner alone",
            listener.path.display()
        );
        assert_eq!(
            listener.path.file_name().unwrap(),
            listener.socket.file_name()
        );
    }
}

#[tokio::test]
async fn the_kernel_names_the_peer_and_the_socket_names_the_role() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::open(dir.path().join("ipc")).unwrap();
    let model = endpoint.listen(SocketId::ModelControl).unwrap();
    let ui = endpoint.listen(SocketId::UiControl).unwrap();

    let _model_client = connect(
        &endpoint.path(SocketId::ModelControl),
        SocketId::ModelControl,
    )
    .await;
    let _ui_client = connect(&endpoint.path(SocketId::UiControl), SocketId::UiControl).await;
    let model_peer = model.accept().await.unwrap();
    let ui_peer = ui.accept().await.unwrap();

    for peer in [&model_peer, &ui_peer] {
        assert_eq!(peer.credentials.pid, std::process::id());
        // the owner of the socket directory is the user the kernel says is on the other end
        let owner = std::fs::metadata(endpoint.dir()).unwrap().uid();
        assert_eq!(peer.credentials.uid, owner);
    }
    assert_eq!(model_peer.role(), ConnectionRole::Model);
    assert_eq!(ui_peer.role(), ConnectionRole::Ui);
}

#[tokio::test]
async fn a_connection_begins_with_a_hello_for_its_own_role() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::open(dir.path().join("ipc")).unwrap();
    let model = endpoint.listen(SocketId::ModelControl).unwrap();
    let ui = endpoint.listen(SocketId::UiControl).unwrap();

    // a client that claims to be the user on the model's socket
    let mut client = connect(
        &endpoint.path(SocketId::ModelControl),
        SocketId::ModelControl,
    )
    .await;
    client.send(&hello(ConnectionRole::Ui)).await.unwrap();
    let mut peer = model.accept().await.unwrap();
    let error = peer.handshake().await.unwrap_err();
    assert!(
        matches!(error, IpcError::Violation(ref violation) if violation.detail.contains("said hello as")),
        "{error}"
    );

    // a client that starts with a command
    let mut client = connect(&endpoint.path(SocketId::UiControl), SocketId::UiControl).await;
    client
        .send(&envelope(Body::StartTask(StartTask {
            text: "just go".into(),
        })))
        .await
        .unwrap();
    let mut peer = ui.accept().await.unwrap();
    let error = peer.handshake().await.unwrap_err();
    assert!(
        matches!(error, IpcError::Violation(ref violation) if violation.detail.contains("not a hello")),
        "{error}"
    );
}

#[tokio::test]
async fn a_role_may_send_only_what_its_role_may() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::open(dir.path().join("ipc")).unwrap();
    let listeners = [
        endpoint.listen(SocketId::UiControl).unwrap(),
        endpoint.listen(SocketId::ModelControl).unwrap(),
        endpoint.listen(SocketId::ExecutorControl).unwrap(),
    ];
    let mut peers = Vec::new();
    for listener in &listeners {
        // the client says hello and is accepted
        let mut client = connect(&listener.path, listener.socket).await;
        client.send(&hello(listener.socket.role())).await.unwrap();
        let mut peer = listener.accept().await.unwrap();
        peer.handshake().await.unwrap();
        peers.push(peer);
    }
    let [ui, model, executor] = peers.as_mut_slice() else {
        unreachable!("three peers were accepted")
    };

    let start = envelope(Body::StartTask(StartTask::default()));
    let output = envelope(Body::ModelOutput(ModelOutputBatch::default()));
    let decision = envelope(Body::ApprovalDecision(ApprovalDecision::default()));
    let snapshot = envelope(Body::StateSnapshot(StateSnapshot::default()));

    assert!(ui.authorize(&start).is_ok(), "the user gives tasks");
    assert!(
        ui.authorize(&decision).is_ok(),
        "the user answers questions"
    );
    assert!(ui.authorize(&output).is_err(), "the user is not the model");
    assert!(
        ui.authorize(&snapshot).is_err(),
        "the user does not publish the core's state"
    );

    assert!(model.authorize(&output).is_ok(), "the model proposes");
    assert!(
        model.authorize(&start).is_err(),
        "a model may not give itself a task"
    );
    assert!(
        model.authorize(&decision).is_err(),
        "a model may never approve"
    );

    assert!(executor.authorize(&snapshot).is_err());
    assert!(executor.authorize(&output).is_err());
    assert!(executor.authorize(&hello(ConnectionRole::Executor)).is_ok());

    for peer in [&ui, &model, &executor] {
        if peer.socket == SocketId::UiControl {
            let mut old = start.clone();
            old.protocol_version = 0;
            assert!(peer
                .authorize(&old)
                .unwrap_err()
                .detail
                .contains("protocol version"));
        } else {
            let error = peer.authorize(&start).unwrap_err();
            assert!(
                error.detail.contains("may not send start_task"),
                "{}",
                error.detail
            );
        }
    }
}

#[tokio::test]
async fn a_frame_over_the_limit_is_refused_before_it_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::open(dir.path().join("ipc")).unwrap();
    let ui = endpoint.listen(SocketId::UiControl).unwrap();
    let client = UnixStream::connect(endpoint.path(SocketId::UiControl))
        .await
        .unwrap();
    let mut peer = ui.accept().await.unwrap();
    let (_reader, mut writer) = client.into_split();

    // a control frame may hold a megabyte; this says it holds two
    writer.write_all(&2u32.to_be_bytes()).await.unwrap();
    writer.write_all(&[0u8; 16]).await.unwrap();
    let error = tokio::time::timeout(Duration::from_secs(5), peer.recv::<ControlEnvelope>())
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(error, IpcError::Framing(_)), "{error}");
}

#[tokio::test]
async fn a_live_socket_is_not_taken_from_its_owner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("control.model.sock");
    let first = RoleListener::bind(&path, SocketId::ModelControl).unwrap();
    assert!(matches!(
        RoleListener::bind(&path, SocketId::ModelControl),
        Err(IpcError::InUse { .. })
    ));
    drop(first);
    assert!(
        !path.exists(),
        "a listener that is gone leaves no socket behind"
    );
    let _again = RoleListener::bind(&path, SocketId::ModelControl).unwrap();
}

#[tokio::test]
async fn messages_arrive_whole_and_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::open(dir.path().join("ipc")).unwrap();
    let ui = endpoint.listen(SocketId::UiControl).unwrap();
    let mut client = connect(&endpoint.path(SocketId::UiControl), SocketId::UiControl).await;
    let mut peer = ui.accept().await.unwrap();

    // two frames in one write, and one split across three
    let first = envelope(Body::StartTask(StartTask {
        text: "switch the lamp on".into(),
    }));
    let second = envelope(Body::ResumeTask(ResumeTask::default()));
    let third = hello(ConnectionRole::Ui);
    let mut both = framing::encode(&first).to_vec();
    both.extend_from_slice(&framing::encode(&second));
    client.send_raw(&both).await.unwrap();
    let raw = framing::encode(&third);
    for part in raw.chunks(7) {
        client.send_raw(part).await.unwrap();
    }

    let got: ControlEnvelope = peer.recv().await.unwrap();
    assert!(matches!(got.body, Some(Body::StartTask(_))));
    let got: ControlEnvelope = peer.recv().await.unwrap();
    assert!(matches!(got.body, Some(Body::ResumeTask(_))));
    let got: ControlEnvelope = peer.recv().await.unwrap();
    assert_eq!(got, third);
}

//! The X11 backend, against a real X server: Xvfb, a real X server with a
//! virtual framebuffer. The protocol, the injection, the keymap and the
//! pixels are the real thing; only the hardware is not.

use skydive_desktop::{DesktopBackend, ExecutableCommand};
use skydive_desktop_x11::{TestWindow, X11Desktop};
use skydive_protocol::{
    ActionId, BoottimeClock, CaptureCause, InputStateEntry, InputStateKind, SessionId,
};
use std::sync::Arc;
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt;

/// A real X server on `:<n>`, 320x200, cleaned up when it goes out of scope.
struct XServer {
    display: String,
    child: std::process::Child,
}

impl XServer {
    fn start(number: u16) -> Self {
        let socket = std::path::PathBuf::from(format!("/tmp/.X11-unix/X{number}"));
        let _ = std::fs::remove_file(&socket);
        let child = std::process::Command::new("Xvfb")
            .arg(format!(":{number}"))
            .args(["-screen", "0", "320x200x24", "-nolisten", "tcp"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("Xvfb is installed");
        for _ in 0..500 {
            if socket.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(socket.exists(), "Xvfb never opened {}", socket.display());
        Self {
            display: format!(":{number}"),
            child,
        }
    }
}

impl Drop for XServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let number = self.display.trim_start_matches(':');
        let _ = std::fs::remove_file(format!("/tmp/.X11-unix/X{number}"));
    }
}

fn backend(display: &str) -> X11Desktop {
    X11Desktop::new(
        SessionId::new(),
        Arc::new(BoottimeClock::new()),
        Some(display),
    )
    .expect("the X server is there")
}

fn entry(kind: InputStateKind) -> InputStateEntry {
    InputStateEntry {
        session_id: SessionId::new(),
        entry_seq: 1,
        action_id: ActionId::new(),
        kind,
        previous: None,
        written_mono_ns: 0,
        restored_mono_ns: None,
    }
}

/// The frame a capture returns is what the screen shows: a window that was
/// mapped is in the pixels, at its coordinates, in its colour.
#[tokio::test]
async fn a_capture_shows_the_screen_as_it_is() {
    let server = XServer::start(77);
    let _red =
        TestWindow::colour(Some(&server.display), 20, 10, 255, 0, 0).expect("the test window maps");

    let desktop = backend(&server.display);
    let mut saw_red = false;
    for _ in 0..100 {
        let frame = desktop
            .capture(CaptureCause::ContentChanged)
            .await
            .expect("the screen is captured");
        assert_eq!(frame.meta.pixel_width, 320);
        assert_eq!(frame.meta.pixel_height, 200);
        assert!(!frame.meta.keyframe, "an ordinary frame is not a keyframe");
        assert!(frame.meta.content_hash.is_some());
        let centre = 4 * (35 * 320 + 60);
        let (r, g, b) = (
            frame.pixels[centre],
            frame.pixels[centre + 1],
            frame.pixels[centre + 2],
        );
        if r > 200 && g < 60 && b < 60 {
            saw_red = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(saw_red, "the window never appeared in a capture");

    let keyframe = desktop
        .capture(CaptureCause::TaskStarted)
        .await
        .expect("captured");
    assert!(keyframe.meta.keyframe, "a task starts on a keyframe");
    assert_eq!(keyframe.meta.cause, CaptureCause::TaskStarted);
}

/// Injected input is real input: a window that asked for button and key
/// events receives what XTEST sent, where it was told to send it.
#[tokio::test]
async fn injected_input_lands_where_it_was_sent() {
    let server = XServer::start(78);
    let window = TestWindow::colour(Some(&server.display), 20, 10, 10, 200, 120)
        .expect("the test window maps");
    let desktop = backend(&server.display);

    desktop
        .dispatch(&permit(), &ExecutableCommand::MovePointer { x: 60, y: 35 })
        .await
        .expect("the pointer moves");
    desktop
        .dispatch(
            &permit(),
            &ExecutableCommand::Button {
                button: 1,
                pressed: true,
            },
        )
        .await
        .expect("the button goes down");
    desktop
        .dispatch(
            &permit(),
            &ExecutableCommand::Button {
                button: 1,
                pressed: false,
            },
        )
        .await
        .expect("the button comes up");

    // a keymap read from another connection broadcasts MappingNotify first
    let press = loop {
        match window.wait_for_event().expect("the window saw something") {
            x11rb::protocol::Event::ButtonPress(press) => break press,
            x11rb::protocol::Event::MappingNotify(_) => {}
            other => panic!("a button press, not {other:?}"),
        }
    };
    assert_eq!(
        (press.event_x, press.event_y),
        (40, 25),
        "window coordinates"
    );
    assert_eq!((press.root_x, press.root_y), (60, 35), "root coordinates");
    assert_eq!(press.detail, 1);

    // typing is key presses, one per character
    desktop
        .dispatch(
            &permit(),
            &ExecutableCommand::TypeChunk {
                text: "hi".to_owned(),
            },
        )
        .await
        .expect("typed");
    for expected in ["h", "i"] {
        let key = loop {
            match window.wait_for_event().expect("the window saw something") {
                x11rb::protocol::Event::KeyPress(key) => break key,
                x11rb::protocol::Event::MappingNotify(_) => {}
                other => panic!("a key press, not {other:?}"),
            }
        };
        assert_eq!(
            desktop.key_of(key.detail),
            Some(expected.to_owned()),
            "keycode {} is {expected}",
            key.detail
        );
    }
}

/// What an action holds is put back: a button the ledger says is down comes
/// up, and the pointer goes home.
#[tokio::test]
async fn what_an_action_holds_is_put_back() {
    let server = XServer::start(79);
    let _window = TestWindow::colour(Some(&server.display), 20, 10, 10, 200, 120)
        .expect("the test window maps");
    let desktop = backend(&server.display);
    let (check, screen) = x11rb::connect(Some(&server.display)).expect("a second connection");
    let root = check.setup().roots[screen].root;

    let before = check.query_pointer(root).unwrap().reply().unwrap();
    let before = (before.root_x, before.root_y);
    desktop
        .dispatch(
            &permit(),
            &ExecutableCommand::MovePointer { x: 150, y: 100 },
        )
        .await
        .expect("the pointer moves");
    desktop
        .dispatch(
            &permit(),
            &ExecutableCommand::Button {
                button: 1,
                pressed: true,
            },
        )
        .await
        .expect("the button goes down, and stays down");
    let held = check.query_pointer(root).unwrap().reply().unwrap();
    assert!(
        held.mask
            .contains(x11rb::protocol::xproto::KeyButMask::BUTTON1),
        "button 1 is down on the server"
    );

    let receipt = desktop
        .restore_input_state(&[
            entry(InputStateKind::PointerButton { button: 1 }),
            entry(InputStateKind::PointerPosition),
        ])
        .await
        .expect("the ledger is put back");
    assert_eq!(receipt.restored.len(), 2);
    let back = check.query_pointer(root).unwrap().reply().unwrap();
    assert!(
        !back
            .mask
            .contains(x11rb::protocol::xproto::KeyButMask::BUTTON1),
        "button 1 is up again"
    );
    assert_eq!((back.root_x, back.root_y), before, "the pointer went home");

    // a key no layout knows has nowhere to go: refused, not guessed
    let refused = desktop
        .dispatch(
            &permit(),
            &ExecutableCommand::Key {
                code: "NotAKey".to_owned(),
                pressed: true,
            },
        )
        .await
        .expect_err("refused");
    assert!(matches!(refused, skydive_desktop::DesktopError::Refused(_)));
}

fn permit() -> skydive_protocol::DispatchPermit {
    use skydive_protocol::*;
    DispatchPermit {
        permit_id: PermitId::new(),
        action_id: ActionId::new(),
        session_id: SessionId::new(),
        task_id: TaskId::new(),
        generation: Generation(0),
        model_epoch: ModelEpoch(1),
        action_hash: ActionHash::from_u64(0),
        issued_mono_ns: 0,
        expires_mono_ns: u64::MAX,
    }
}

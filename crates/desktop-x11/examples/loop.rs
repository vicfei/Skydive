//! The whole loop on a real desktop: the core, the gateway and the scripted
//! model, driving a real xterm through XTEST on a real X session.
//!
//! ```sh
//! cargo run -p skydive-desktop-x11 --example loop -- [:1]
//! ```
//!
//! What it proves, in one run: a click the screen confirms (`MachineChecked`),
//! typing that is seen but not read (`Observed`), an end the user agrees to
//! (`UserConfirmed`), and an event log that replays in order. The terminal
//! runs `tee`, so what was typed is also in a file: proof the keystrokes
//! reached a real application, not just the framebuffer.

use skydive_action::{ControlInfo, StaticProbe};
use skydive_core::{Core, CoreConfig, CoreHandle, CoreSnapshot, StorageChoice};
use skydive_desktop_x11::X11Desktop;
use skydive_gateway::scripted::{ScriptedModel, Step};
use skydive_gateway::{run_with, GatewayConfig, ModelAdapter};
use skydive_model_http::{AdapterConfig, HttpModel, HttpTransport};
use skydive_protocol::{
    ActionKind, ActionState, BoottimeClock, CoreEvent, KeyChord, Region, SessionId, SuccessEvidence,
};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{self, ClientMessageEvent, ConnectionExt, EventMask};
use x11rb::rust_connection::RustConnection;

/// Where `tee` inside the target terminal writes what it was typed.
const RECEIPT: &str = "/tmp/skydive-m1-receipt.log";

fn main() -> std::process::ExitCode {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(run())
}

async fn run() -> std::process::ExitCode {
    let display = std::env::args().nth(1).unwrap_or_else(|| ":1".to_owned());
    let clock = Arc::new(BoottimeClock::new());

    // A second connection to the same server: to find the target window, to
    // move focus away from it first, and to check on what has focus afterwards.
    let (probe_conn, screen) = x11rb::connect(Some(&display)).expect("a probe connection");
    let root = probe_conn.setup().roots[screen].root;
    let width = u32::from(probe_conn.setup().roots[screen].width_in_pixels);
    let height = u32::from(probe_conn.setup().roots[screen].height_in_pixels);

    let mut terminal = Terminal::spawn(&display);
    let target = Terminal::window(&probe_conn, root).expect("the terminal maps");

    // The click lands where a real user would put it: on the block cursor at
    // the start of the first line. Focus moves somewhere else first, so the
    // click has something real to do: bring the window back. The manager takes
    // its time to agree, so this waits until it really has. A real model is
    // left alone instead: it may well type straight into the focused terminal,
    // and moving focus away first would only send its keystrokes elsewhere.
    let real_model = std::env::var("SKYDIVE_MODEL_URL").is_ok();
    if !real_model {
        match other_xterm(&probe_conn, root, target.id) {
            Some(other) => {
                focus(&probe_conn, root, other);
                let deadline = Instant::now() + Duration::from_secs(2);
                while active_window(&probe_conn, root) == Some(target.id) {
                    assert!(
                        Instant::now() < deadline,
                        "the window manager would not move focus away from the terminal"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            None => {
                panic!("no other window to hand focus to; the click would have nothing to change")
            }
        }
    }

    let px = |value: i16| u32::try_from(value).unwrap_or(0);
    let control = ControlInfo {
        role: "terminal".to_owned(),
        name: "skydive-m1 shell".to_owned(),
        states: vec![],
        secure_input: false,
    };
    let probe = Arc::new(StaticProbe {
        provider: "x11-window-region",
        controls: vec![(
            Region::new(px(target.x), px(target.y), target.width, target.height),
            control.clone(),
        )],
        focus: vec![(format!("{:#x}", target.id), control)],
    });

    let click_x = px(target.x) + 8;
    let click_y = px(target.y) + 10;
    let to_norm = |pixel: u32, size: u32| u16::try_from((pixel * 1000 + size / 2) / size).unwrap();
    // After an action with a visible effect the script waits and looks again
    // (design §4.3): a real model asks with the newest screenshot, and the
    // wait's observation frame is what the next proposal stands on.
    //
    // With SKYDIVE_MODEL_URL and SKYDIVE_MODEL_KEY set, a real chat model is
    // talked to instead of the script; SKYDIVE_MODEL_NAME picks which one.
    let model: Arc<dyn ModelAdapter> = match (
        std::env::var("SKYDIVE_MODEL_URL"),
        std::env::var("SKYDIVE_MODEL_KEY"),
    ) {
        (Ok(url), Ok(key)) => {
            let name =
                std::env::var("SKYDIVE_MODEL_NAME").unwrap_or_else(|_| "qwen3-vl-plus".to_owned());
            let transport = HttpTransport::new(&url, key, Duration::from_secs(60))
                .expect("the model transport builds");
            // A shallow run: a smaller picture and a shorter mouth, on purpose.
            HttpModel::new(
                name,
                Arc::new(transport),
                AdapterConfig {
                    max_side: 896,
                    jpeg_quality: 70,
                    max_tokens: 300,
                    ..AdapterConfig::default()
                },
            )
        }
        _ => ScriptedModel::new([
            Step::Click {
                x: to_norm(click_x, width),
                y: to_norm(click_y, height),
                expect_change: true,
            },
            Step::Wait { duration_ms: 400 },
            Step::Type {
                text: "echo skydive-m1".to_owned(),
            },
            Step::Press {
                chord: KeyChord::plain("Enter"),
            },
            Step::Wait { duration_ms: 800 },
            Step::Done {
                summary: "The command was typed and run in the terminal.".to_owned(),
            },
        ]),
    };

    let desktop = Arc::new(
        X11Desktop::new(SessionId::new(), clock.clone(), Some(&display))
            .expect("the desktop opens"),
    );
    let storage = tempfile::NamedTempFile::new().expect("a place for the log");
    let core = Core::new(clock.clone())
        .desktop(desktop.clone())
        .probe(probe)
        .config(CoreConfig::default())
        .storage(StorageChoice::File(storage.path().to_owned()))
        .start()
        .expect("the core starts");
    tokio::spawn(run_with(
        GatewayConfig::default(),
        core.clone(),
        clock,
        model,
    ));

    // The operator seat for this drill: typing is allowed; being done is
    // agreed to only once the receipt shows the terminal really got the text.
    let mut events = core.subscribe_events();
    let _watcher = {
        let mut watched = core.subscribe_events();
        tokio::spawn(async move {
            while let Ok(envelope) = watched.recv().await {
                println!("event: {}", envelope.describe());
            }
        })
    };
    let answering = core.clone();
    let approver = tokio::spawn(async move {
        while let Ok(envelope) = events.recv().await {
            if let CoreEvent::ApprovalRequested {
                approval_id,
                action_id,
                ..
            } = envelope.payload
            {
                let actions = answering.snapshot().await.actions;
                let typing = actions.iter().any(|action| {
                    action.action_id == action_id && matches!(action.kind, ActionKind::Type { .. })
                });
                let done = actions.iter().any(|action| {
                    action.action_id == action_id && matches!(action.kind, ActionKind::Done { .. })
                });
                if typing {
                    println!("approval: typing — allowed");
                    answering.decide(approval_id, true).await;
                } else if done {
                    let receipt = wait_for_receipt();
                    println!(
                        "approval: done — the receipt {} it, so {}",
                        if receipt.is_some() {
                            "confirms"
                        } else {
                            "does not confirm"
                        },
                        if receipt.is_some() {
                            "agreed"
                        } else {
                            "not agreed"
                        }
                    );
                    answering.decide(approval_id, receipt.is_some()).await;
                }
            }
        }
    });

    core.start_task("type the command echo skydive-m1 into the terminal and press Enter to run it")
        .await;
    let settled = until(&core, |snapshot| {
        snapshot
            .task
            .as_ref()
            .is_some_and(|task| task.completion.is_some())
            && snapshot
                .actions
                .iter()
                .all(|action| action.state.is_terminal())
    })
    .await;
    approver.abort();

    // What the run proves.
    let mut failed = false;
    {
        let mut check = |name: &str, holds: bool| {
            println!("{}: {}", name, if holds { "PASS" } else { "FAIL" });
            failed |= !holds;
        };
        let by_kind = |kind: &str| {
            settled
                .actions
                .iter()
                .find(|action| action.kind.kind_name() == kind)
        };
        // A real model chooses its own way through; the script's click is the
        // only one that must come back machine-checked. What a real run must
        // show either way: the keystrokes reached the application, and the end
        // was the user's agreement.
        if real_model {
            check(
                "no click the model made failed",
                settled.actions.iter().all(|action| {
                    action.kind.kind_name() != "click" || action.state != ActionState::Failed
                }),
            );
        } else {
            check(
                "the click was checked against the screen",
                matches!(
                    by_kind("click").and_then(|action| action.success_evidence.as_ref()),
                    Some(SuccessEvidence::MachineChecked { .. })
                ),
            );
        }
        check(
            "the typing was seen, not read",
            matches!(
                by_kind("type").map(|action| action.state),
                Some(ActionState::Observed)
            ),
        );
        check(
            "the end was the user's agreement",
            matches!(
                by_kind("done").and_then(|action| action.success_evidence.as_ref()),
                Some(SuccessEvidence::UserConfirmed { .. })
            ),
        );
        check(
            "the keystrokes reached the application",
            std::fs::read_to_string(RECEIPT).is_ok_and(|text| text.contains("echo skydive-m1")),
        );
        check(
            "the click focused the terminal",
            active_window(&probe_conn, root) == Some(target.id),
        );
        if !real_model {
            check(
                "nothing was rejected",
                settled.counters.proposals_rejected == 0,
            );
        }
        check(
            "no ledger entry stayed open",
            settled.open_ledger_entries == 0,
        );
        core.settled().await;
        let log = core.events_from_log(1).await;
        let seqs: Vec<u64> = log.iter().map(|event| event.event_seq.0).collect();
        check(
            "the log replays in order",
            seqs == (1..=log.len() as u64).collect::<Vec<_>>(),
        );
    }

    for action in &settled.actions {
        println!(
            "  {:<6} {:<10} {:?}",
            action.kind.kind_name(),
            format!("{:?}", action.state).to_lowercase(),
            action.success_evidence
        );
    }
    core.shutdown().await;
    terminal.kill();
    std::process::ExitCode::from(u8::from(failed))
}

/// Waits until the core reports a state the condition accepts. Real time: the
/// desktop, the server and the disk all take the time they take.
async fn until(
    core: &CoreHandle,
    mut condition: impl FnMut(&CoreSnapshot) -> bool,
) -> CoreSnapshot {
    // A real model takes its time per answer; the script does not.
    let deadline = Instant::now()
        + if std::env::var("SKYDIVE_MODEL_URL").is_ok() {
            Duration::from_secs(240)
        } else {
            Duration::from_secs(90)
        };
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
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

/// The receipt appears once the typed line has been through the pipe.
fn wait_for_receipt() -> Option<String> {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(RECEIPT) {
            if text.contains("echo skydive-m1") {
                return Some(text);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// The target: a real xterm running a real program.
struct Terminal {
    child: Child,
}

impl Terminal {
    fn spawn(display: &str) -> Self {
        let _ = std::fs::remove_file(RECEIPT);
        // The title carries this process's id: windows left over from an
        // earlier failed run can never be mistaken for this one.
        let title = format!("skydive-m1-{}", std::process::id());
        let child = Command::new("xterm")
            .env("DISPLAY", display)
            .args(["-title", &title])
            .args(["-geometry", "60x16+820+560"])
            .args(["-e", "/bin/sh", "-c", &format!("exec tee {RECEIPT}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("xterm is installed");
        Self { child }
    }

    /// The mapped window with our title, with its place on the root. A window
    /// manager puts clients inside frame windows, so the whole tree is walked.
    fn window(conn: &RustConnection, root: xproto::Window) -> Option<Place> {
        let title = format!("skydive-m1-{}", std::process::id());
        let net_name = conn
            .intern_atom(false, b"_NET_WM_NAME")
            .ok()?
            .reply()
            .ok()?
            .atom;
        let utf8_string = conn
            .intern_atom(false, b"UTF8_STRING")
            .ok()?
            .reply()
            .ok()?
            .atom;
        let wm_name = u32::from(xproto::AtomEnum::WM_NAME);
        let string = u32::from(xproto::AtomEnum::STRING);
        let titled = |id: xproto::Window| {
            text(conn, id, net_name, utf8_string).or_else(|| text(conn, id, wm_name, string))
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            for id in tree(conn, root) {
                if titled(id).as_deref() == Some(title.as_str()) {
                    if let Some(place) = place(conn, id, root) {
                        return Some(place);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        None
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A window on the root, by id and absolute place.
#[derive(Clone)]
struct Place {
    id: u64,
    x: i16,
    y: i16,
    width: u32,
    height: u32,
}

fn tree(conn: &RustConnection, root: xproto::Window) -> Vec<xproto::Window> {
    let mut all = Vec::new();
    let mut queue = vec![root];
    while let Some(window) = queue.pop() {
        let Ok(cookie) = conn.query_tree(window) else {
            continue;
        };
        let Ok(reply) = cookie.reply() else {
            continue;
        };
        for child in reply.children {
            queue.push(child);
            all.push(child);
        }
    }
    all
}

fn text(conn: &RustConnection, window: xproto::Window, property: u32, kind: u32) -> Option<String> {
    let reply = conn
        .get_property(false, window, property, kind, 0, 64)
        .ok()?
        .reply()
        .ok()?;
    if reply.value.is_empty() {
        // an absent property answers empty, which is no title at all
        return None;
    }
    std::str::from_utf8(&reply.value).ok().map(str::to_owned)
}

fn place(conn: &RustConnection, window: xproto::Window, root: xproto::Window) -> Option<Place> {
    let geometry = conn.get_geometry(window).ok()?.reply().ok()?;
    let translated = conn
        .translate_coordinates(window, root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    Some(Place {
        id: u64::from(window),
        x: translated.dst_x,
        y: translated.dst_y,
        width: u32::from(geometry.width),
        height: u32::from(geometry.height),
    })
}

/// Another xterm that is not the target and not a leftover with the target's
/// title, for giving focus somewhere else first. The dev shell the desktop
/// session opens is the natural one.
fn other_xterm(conn: &RustConnection, root: xproto::Window, target: u64) -> Option<xproto::Window> {
    let wm_class = u32::from(xproto::AtomEnum::WM_CLASS);
    let string = u32::from(xproto::AtomEnum::STRING);
    let wm_name = u32::from(xproto::AtomEnum::WM_NAME);
    tree(conn, root).into_iter().find(|id| {
        u64::from(*id) != target
            && !text(conn, *id, wm_name, string).is_some_and(|name| name.starts_with("skydive-m1"))
            && text(conn, *id, wm_class, string)
                .is_some_and(|class| class.to_lowercase().contains("xterm"))
    })
}

/// Asks the window manager (EWMH) to make a window active.
fn focus(conn: &RustConnection, root: xproto::Window, window: xproto::Window) {
    let Ok(active) = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW") else {
        return;
    };
    let active = match active.reply() {
        Ok(reply) => reply.atom,
        Err(_) => return,
    };
    let event = ClientMessageEvent::new(
        32,
        window,
        active,
        [2, 0, 0, 0, 0], // a pager asks; the manager decides
    );
    let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
    let _ = conn.send_event(false, root, mask, event);
    let _ = conn.flush();
}

/// Reads the active window, as EWMH says.
fn active_window(conn: &RustConnection, root: xproto::Window) -> Option<u64> {
    let active = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let reply = conn
        .get_property(
            false,
            root,
            active,
            u32::from(xproto::AtomEnum::WINDOW),
            0,
            1,
        )
        .ok()?
        .reply()
        .ok()?;
    reply
        .value32()
        .and_then(|mut values| values.next())
        .map(u64::from)
}

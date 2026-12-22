//! A crash between press and release, on a real X server: the button the dead
//! process left down is put back by the next process, from the ledger.
//!
//! ```sh
//! cargo run -p skydive-desktop-x11 --example crash -- [:1]
//! ```
//!
//! The executor is told to end after the press of a click (design §11.6): the
//! button is really down on the server, and two ledger entries — the button,
//! and the pointer position — are open in the log. The core is then killed the
//! way a power failure kills, and a new core on the same log puts both back.

use skydive_action::{ControlInfo, StaticProbe};
use skydive_core::{Core, CoreConfig, CrashPoint, ExecutorConfig, StorageChoice};
use skydive_desktop_x11::X11Desktop;
use skydive_gateway::scripted::{ScriptedModel, Step};
use skydive_gateway::{run_with, GatewayConfig};
use skydive_protocol::{BoottimeClock, DegradedMode, Region, SessionId};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{self, ConnectionExt};
use x11rb::rust_connection::RustConnection;

fn main() -> std::process::ExitCode {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(run())
}

async fn run() -> std::process::ExitCode {
    let display = std::env::args().nth(1).unwrap_or_else(|| ":1".to_owned());

    let (probe_conn, screen) = x11rb::connect(Some(&display)).expect("a probe connection");
    let root = probe_conn.setup().roots[screen].root;
    let width = u32::from(probe_conn.setup().roots[screen].width_in_pixels);
    let height = u32::from(probe_conn.setup().roots[screen].height_in_pixels);

    let mut terminal = Terminal::spawn(&display);
    let target = Terminal::window(&probe_conn, root).expect("the terminal maps");
    let home = probe_conn.query_pointer(root).unwrap().reply().unwrap();
    let home = (home.root_x, home.root_y);
    println!("pointer home before the task: {home:?}");

    let control = ControlInfo {
        role: "terminal".to_owned(),
        name: "skydive-crash shell".to_owned(),
        states: vec![],
        secure_input: false,
    };
    let px = |value: i16| u32::try_from(value).unwrap_or(0);
    let probe = Arc::new(StaticProbe {
        provider: "x11-window-region",
        controls: vec![(
            Region::new(px(target.x), px(target.y), target.width, target.height),
            control.clone(),
        )],
        focus: vec![(format!("{:#x}", target.id), control)],
    });
    let to_norm = |pixel: u32, size: u32| u16::try_from((pixel * 1000 + size / 2) / size).unwrap();
    let model = ScriptedModel::new([Step::Click {
        x: to_norm(px(target.x) + 8, width),
        y: to_norm(px(target.y) + 10, height),
        expect_change: false,
    }]);

    // The dying process: the executor ends once the pointer has moved and the
    // button is down, before the release.
    let dying = ExecutorConfig {
        crash: Some(CrashPoint {
            action: None,
            after_sub_ops: 2,
        }),
    };
    let clock = Arc::new(BoottimeClock::new());
    let desktop = Arc::new(
        X11Desktop::new(SessionId::new(), clock.clone(), Some(&display))
            .expect("the desktop opens"),
    );
    let storage = tempfile::NamedTempFile::new().expect("a place for the log");
    let core = Core::new(clock.clone())
        .desktop(desktop)
        .probe(probe.clone())
        .config(CoreConfig::default())
        .storage(StorageChoice::File(storage.path().to_owned()))
        .executor_config(dying)
        .start()
        .expect("the core starts");
    tokio::spawn(run_with(
        GatewayConfig::default(),
        core.clone(),
        clock,
        model,
    ));
    core.start_task("click in the terminal").await;
    let died = until(&core, |snapshot| {
        snapshot.session.degraded_mode == DegradedMode::SafeStopped
            && snapshot
                .actions
                .first()
                .is_some_and(|action| action.state == skydive_protocol::ActionState::Dispatching)
    })
    .await;
    println!(
        "the process died mid-action; {} ledger entries open",
        died.open_ledger_entries
    );

    // Killed the way a power failure kills: no one puts anything back.
    core.crash().await;

    let held = probe_conn.query_pointer(root).unwrap().reply().unwrap();
    let button_down = held
        .mask
        .contains(x11rb::protocol::xproto::KeyButMask::BUTTON1);
    println!("the button is really down on the server: {button_down}");

    // The next process, on the same log.
    let clock = Arc::new(BoottimeClock::new());
    let desktop = Arc::new(
        X11Desktop::new(SessionId::new(), clock.clone(), Some(&display))
            .expect("the desktop opens"),
    );
    let core = Core::new(clock.clone())
        .desktop(desktop)
        .probe(probe)
        .storage(StorageChoice::File(storage.path().to_owned()))
        .start()
        .expect("the next core starts");
    let report = core.recovery().clone();
    let open: Vec<String> = report
        .open_ledger
        .iter()
        .map(|entry| format!("{:?}", entry.kind))
        .collect();
    println!("recovery sees the open ledger as: {open:?}");
    until(&core, |snapshot| snapshot.open_ledger_entries == 0).await;

    let back = probe_conn.query_pointer(root).unwrap().reply().unwrap();
    let button_up = !back
        .mask
        .contains(x11rb::protocol::xproto::KeyButMask::BUTTON1);
    let pointer_home = (back.root_x, back.root_y) == home;
    let mut failed = false;
    let mut check = |name: &str, holds: bool| {
        println!("{}: {}", name, if holds { "PASS" } else { "FAIL" });
        failed |= !holds;
    };
    check(
        "two entries were open when the process died",
        died.open_ledger_entries == 2,
    );
    check("the button was really down", button_down);
    check("recovery saw the button and the position", open.len() == 2);
    check("the next core put the button back", button_up);
    check("the next core put the pointer home", pointer_home);
    core.shutdown().await;
    terminal.kill();
    std::process::ExitCode::from(u8::from(failed))
}

/// Waits until the core reports a state the condition accepts.
async fn until(
    core: &skydive_core::CoreHandle,
    mut condition: impl FnMut(&skydive_core::CoreSnapshot) -> bool,
) -> skydive_core::CoreSnapshot {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let snapshot = core.snapshot().await;
        if condition(&snapshot) {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "the core never got there; actions {:?}",
            snapshot
                .actions
                .iter()
                .map(|action| (action.kind.kind_name(), action.state))
                .collect::<Vec<_>>(),
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

/// The target: a real xterm.
struct Terminal {
    child: Child,
}

impl Terminal {
    fn spawn(display: &str) -> Self {
        let title = format!("skydive-crash-{}", std::process::id());
        let child = Command::new("xterm")
            .env("DISPLAY", display)
            .args(["-title", &title])
            .args(["-geometry", "60x16+820+560"])
            .args(["-e", "/bin/sh", "-c", "exec sleep 120"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("xterm is installed");
        Self { child }
    }

    /// The mapped window with our title, with its place on the root.
    fn window(conn: &RustConnection, root: xproto::Window) -> Option<Place> {
        let title = format!("skydive-crash-{}", std::process::id());
        let wm_name = u32::from(xproto::AtomEnum::WM_NAME);
        let string = u32::from(xproto::AtomEnum::STRING);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            for id in tree(conn, root) {
                if text(conn, id, wm_name, string).as_deref() == Some(title.as_str()) {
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

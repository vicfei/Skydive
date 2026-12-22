//! The real desktop backend: Linux X11 (design 12.6).
//!
//! One `RustConnection` to the display named at construction; the core's
//! executor and capture driver are the only callers, through the same
//! `DesktopBackend` trait the virtual desktop implements. Nothing here is
//! trusted: the core has already decided, permitted and ledgered before a
//! sub-operation arrives (design 7.8), and what arrives here is only input
//! injection (XTEST) and pixel reading (GETIMAGE).
//!
//! The first slice: whole-screen capture, pointer and key injection, text as
//! keystrokes, and restoring what an action held. What is deliberately not
//! here yet: SHM capture, per-window capture and the overlay, the semantic
//! probe (X11 half), clipboard paste, key remapping and XI2 raw-event
//! identity — the X11 Desktop Probe (design 21.2) decides those.

use async_trait::async_trait;
use bytes::Bytes;
use skydive_desktop::{
    is_keyframe, region_digest, CapturedFrame, DesktopBackend, DesktopError, DispatchReceipt,
    ExecutableCommand, RestoreReceipt,
};
use skydive_protocol::{
    ActionHash, CaptureCause, Clock, DispatchPermit, FrameId, FrameMeta, InputStateEntry,
    InputStateKind, Region, SessionId, WindowSnapshot,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use x11rb::connection::Connection;
use x11rb::errors::ConnectError;
use x11rb::protocol::xproto::{
    self, ConnectionExt, EventMask, ImageFormat, ImageOrder, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

// X11 event types for XTEST injection (X11 protocol, 12: Event Definitions).
const KEY_PRESS: u8 = 2;
const KEY_RELEASE: u8 = 3;
const BUTTON_PRESS: u8 = 4;
const BUTTON_RELEASE: u8 = 5;

/// Standard keysyms (X11 keysym.h). Only what the key policy names; anything
/// else fails closed.
const XK_BACKSPACE: u32 = 0xFF08;
const XK_TAB: u32 = 0xFF09;
const XK_RETURN: u32 = 0xFF0D;
const XK_HOME: u32 = 0xFF50;
const XK_LEFT: u32 = 0xFF51;
const XK_UP: u32 = 0xFF52;
const XK_RIGHT: u32 = 0xFF53;
const XK_DOWN: u32 = 0xFF54;
const XK_PAGE_UP: u32 = 0xFF55;
const XK_PAGE_DOWN: u32 = 0xFF56;
const XK_END: u32 = 0xFF57;
const XK_INSERT: u32 = 0xFF63;
const XK_DELETE: u32 = 0xFFFF;
const XK_META_L: u32 = 0xFFE7;
const XK_META_R: u32 = 0xFFE8;
const XK_SHIFT_L: u32 = 0xFFE1;
const XK_SHIFT_R: u32 = 0xFFE2;
const XK_CONTROL_L: u32 = 0xFFE3;
const XK_CONTROL_R: u32 = 0xFFE4;
const XK_ALT_L: u32 = 0xFFE9;
const XK_ALT_R: u32 = 0xFFEA;
const XK_SUPER_L: u32 = 0xFFEB;
const XK_SUPER_R: u32 = 0xFFEC;

/// What the backend holds down, so a crash or a Stop can put it back.
#[derive(Default)]
struct Held {
    buttons: BTreeSet<u8>,
    keys: BTreeSet<String>,
    /// Where the pointer was when the first sub-operation of a run found it.
    home: Option<(i16, i16)>,
}

/// The X11 desktop: one display, one screen, seen through the trait.
pub struct X11Desktop {
    session_id: SessionId,
    clock: std::sync::Arc<dyn Clock>,
    display: Option<String>,
    inner: Mutex<Inner>,
    frames: std::sync::atomic::AtomicU64,
    held: Mutex<Held>,
}

struct Inner {
    conn: RustConnection,
    screen: usize,
    root: Window,
    /// keysym to keycode, and the column it sits in. Column 0 is unshifted.
    keymap: BTreeMap<u32, (u8, u8)>,
    screen_config_id: String,
}

impl X11Desktop {
    /// Connects to `display`, or to `DISPLAY` when `None`. The connection is
    /// made here, not lazily: a backend that cannot see the desktop is not a
    /// backend.
    pub fn new(
        session_id: SessionId,
        clock: std::sync::Arc<dyn Clock>,
        display: Option<&str>,
    ) -> Result<Self, ConnectError> {
        let (conn, screen) = x11rb::connect(display)?;
        let root = conn.setup().roots[screen].root;
        let keymap = keymap_of(&conn);
        let (width, height) = screen_size(&conn, screen);
        let config_id = format!("x11-{width}x{height}-root-{root:x}");
        Ok(Self {
            session_id,
            clock,
            display: display.map(str::to_owned),
            inner: Mutex::new(Inner {
                conn,
                screen,
                root,
                keymap,
                screen_config_id: config_id,
            }),
            frames: std::sync::atomic::AtomicU64::new(0),
            held: Mutex::new(Held::default()),
        })
    }

    /// The display this backend was built for, as it was named.
    pub fn display(&self) -> Option<&str> {
        self.display.as_deref()
    }

    /// The unshifted character a keycode types, for tests and diagnostics.
    /// The keymap is the server's, so this says what the layout really does.
    pub fn key_of(&self, keycode: u8) -> Option<String> {
        let inner = self.inner.lock().expect("x11 connection lock");
        inner
            .keymap
            .iter()
            .find(|(_, &(code, column))| code == keycode && column == 0)
            .and_then(|(&keysym, _)| {
                let byte = u8::try_from(keysym).ok()?;
                (byte.is_ascii_graphic() || byte == b' ').then(|| (byte as char).to_string())
            })
    }
}

fn screen_size(conn: &RustConnection, screen: usize) -> (u32, u32) {
    let screen = &conn.setup().roots[screen];
    (
        u32::from(screen.width_in_pixels),
        u32::from(screen.height_in_pixels),
    )
}

/// Reads the server's keyboard mapping: keysym to (keycode, column).
fn keymap_of(conn: &RustConnection) -> BTreeMap<u32, (u8, u8)> {
    let mut map = BTreeMap::new();
    let Ok(reply) = conn.get_keyboard_mapping(8, 248) else {
        return map;
    };
    let Ok(reply) = reply.reply() else {
        return map;
    };
    let per = usize::from(reply.keysyms_per_keycode.max(1));
    for (index, chunk) in reply.keysyms.chunks(per).enumerate() {
        let keycode = u8::try_from(8 + index).unwrap_or(u8::MAX);
        for (column, &keysym) in chunk.iter().enumerate() {
            if keysym == 0 || keycode == u8::MAX {
                continue;
            }
            // the first (lowest) column a keysym sits in wins
            map.entry(keysym)
                .or_insert((keycode, u8::try_from(column).unwrap_or(u8::MAX)));
        }
    }
    map
}

/// The keysym a command's code names, or none and the reason.
fn keysym_of(code: &str) -> Option<u32> {
    // printable ASCII names its keysym directly
    if code.len() == 1 {
        let character = code.chars().next()?;
        if !character.is_ascii() {
            return None;
        }
        return Some(u32::from(character as u8));
    }
    Some(match code {
        "space" => 0x0020,
        "Return" | "Enter" => XK_RETURN,
        "Tab" => XK_TAB,
        "BackSpace" => XK_BACKSPACE,
        "Escape" | "Esc" => 0xFF1B,
        "Delete" | "Del" => XK_DELETE,
        "Insert" => XK_INSERT,
        "Home" => XK_HOME,
        "End" => XK_END,
        "PageUp" => XK_PAGE_UP,
        "PageDown" | "PgDn" => XK_PAGE_DOWN,
        "Left" => XK_LEFT,
        "Right" => XK_RIGHT,
        "Up" => XK_UP,
        "Down" => XK_DOWN,
        "Shift" | "Shift_L" => XK_SHIFT_L,
        "Shift_R" => XK_SHIFT_R,
        "Ctrl" | "Control" | "Control_L" => XK_CONTROL_L,
        "Control_R" => XK_CONTROL_R,
        "Alt" | "Alt_L" => XK_ALT_L,
        "Alt_R" => XK_ALT_R,
        "Super" | "Super_L" => XK_SUPER_L,
        "Super_R" => XK_SUPER_R,
        "Meta" | "Meta_L" => XK_META_L,
        "Meta_R" => XK_META_R,
        _ if code.starts_with('F') && code.len() <= 3 => {
            let which: u32 = code[1..].parse().ok()?;
            if (1..=12).contains(&which) {
                0xFFBE + which - 1
            } else {
                return None;
            }
        }
        _ => return None,
    })
}

fn check_display<C: std::fmt::Display>(what: C) -> DesktopError {
    DesktopError::Unavailable(format!("the X server said no: {what}"))
}

impl Inner {
    /// Injects one XTEST event, and waits until the server has handled it. A
    /// void request is fire-and-forget at the protocol level; the answer to
    /// the round-trip that follows says the server is done with everything
    /// this connection sent before it. Without that, dispatch completing (L3)
    /// would not mean the input happened.
    fn fake(&self, event: u8, detail: u8) -> Result<(), DesktopError> {
        x11rb::protocol::xtest::fake_input(&self.conn, event, detail, 0, 0, 0, 0, 0)
            .map_err(check_display)?;
        self.roundtrip()
    }

    /// Flushes, and waits for the answer to a request of this connection, so
    /// that everything sent before it has been handled.
    fn roundtrip(&self) -> Result<(), DesktopError> {
        self.conn.flush().map_err(check_display)?;
        self.conn
            .get_input_focus()
            .map_err(check_display)?
            .reply()
            .map_err(check_display)?;
        Ok(())
    }

    /// Presses or releases a key by its code name.
    fn key(&self, code: &str, pressed: bool) -> Result<(), DesktopError> {
        let keysym =
            keysym_of(code).ok_or_else(|| DesktopError::Refused(format!("unknown key: {code}")))?;
        let (keycode, column) = self.keymap.get(&keysym).copied().ok_or_else(|| {
            DesktopError::Refused(format!("the keyboard layout has no key for {code}"))
        })?;
        if column != 0 {
            return Err(DesktopError::Refused(format!(
                "{code} needs Shift in this layout; the plan must press the modifier itself"
            )));
        }
        self.fake(if pressed { KEY_PRESS } else { KEY_RELEASE }, keycode)
    }

    /// Types one character as a key press and release, pressing Shift around
    /// it when the layout asks for it. The wrap lives inside one sub-operation:
    /// the desktop is as it was found once the chunk is done.
    fn type_one(&self, character: char) -> Result<(), DesktopError> {
        if !character.is_ascii() {
            return Err(DesktopError::Refused(format!(
                "no keystroke for {character:?}: characters outside the keyboard layout need paste or a remap (design 7.9)"
            )));
        }
        let keysym = u32::from(character as u8);
        let Some(&(keycode, column)) = self.keymap.get(&keysym) else {
            return Err(DesktopError::Refused(format!(
                "the keyboard layout cannot type {character:?}"
            )));
        };
        let shift = column % 2 == 1;
        if shift {
            self.key("Shift", true)?;
        }
        let result = (|| {
            self.fake(KEY_PRESS, keycode)?;
            self.fake(KEY_RELEASE, keycode)
        })();
        if shift {
            self.key("Shift", false)?;
        }
        result
    }

    /// Moves the pointer to an absolute position on the root window.
    fn warp(&self, x: u32, y: u32) -> Result<(), DesktopError> {
        let (x, y) = (
            i16::try_from(x).map_err(|_| DesktopError::Refused("pointer x out of range".into()))?,
            i16::try_from(y).map_err(|_| DesktopError::Refused("pointer y out of range".into()))?,
        );
        self.conn
            .warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, x, y)
            .map_err(check_display)?;
        self.roundtrip()
    }

    /// Where the pointer is, in root coordinates.
    fn pointer(&self) -> Result<(i16, i16), DesktopError> {
        let reply = self
            .conn
            .query_pointer(self.root)
            .map_err(check_display)?
            .reply()
            .map_err(check_display)?;
        Ok((reply.root_x, reply.root_y))
    }

    /// Captures the whole screen as RGBA8.
    fn capture_pixels(&self) -> Result<(Vec<u8>, u32, u32), DesktopError> {
        let (width, height) = screen_size(&self.conn, self.screen);
        let reply = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                self.root,
                0,
                0,
                u16::try_from(width)
                    .map_err(|_| DesktopError::Unavailable("screen too wide".into()))?,
                u16::try_from(height)
                    .map_err(|_| DesktopError::Unavailable("screen too tall".into()))?,
                u32::MAX,
            )
            .map_err(check_display)?
            .reply()
            .map_err(check_display)?;
        if reply.depth != 24 && reply.depth != 32 {
            return Err(DesktopError::Unavailable(format!(
                "a {}-bit root window is not captured yet",
                reply.depth
            )));
        }
        let lsb = self.conn.setup().image_byte_order == ImageOrder::LSB_FIRST;
        let mut rgba = Vec::with_capacity(reply.data.len());
        for quad in reply.data.chunks(4) {
            let (r, g, b) = if lsb {
                (quad[2], quad[1], quad[0])
            } else {
                (quad[1], quad[2], quad[3])
            };
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
        Ok((rgba, width, height))
    }

    /// The active window, as EWMH says, with what could be read of it.
    fn window_snapshot(&self) -> WindowSnapshot {
        let snapshot = WindowSnapshot {
            app_class: None,
            window_title: None,
            window_id: None,
            focus_id: None,
            controlled_test_app: false,
        };
        let Ok(active) = self.atom("_NET_ACTIVE_WINDOW") else {
            return snapshot;
        };
        let Ok(net_name) = self.atom("_NET_WM_NAME") else {
            return snapshot;
        };
        let utf8_string = self.atom("UTF8_STRING").unwrap_or(1);
        let reply = self
            .conn
            .get_property(
                false,
                self.root,
                active,
                u32::from(xproto::AtomEnum::WINDOW),
                0,
                1,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| reply.value32().and_then(|mut values| values.next()));
        let Some(window) = reply else {
            return snapshot;
        };
        let mut snapshot = snapshot;
        snapshot.window_id = Some(u64::from(window));
        // The X identity of what has focus: the active window's resource id. A
        // semantic probe keys on this string, and a `FocusChanged` expectation
        // names the window the same way.
        snapshot.focus_id = Some(format!("{window:#x}"));
        if let Some(text) = self.property_text(
            window,
            u32::from(xproto::AtomEnum::WM_CLASS),
            u32::from(xproto::AtomEnum::STRING),
            64,
        ) {
            snapshot.app_class = Some(text);
        }
        if let Some(text) = self.property_text(window, net_name, utf8_string, 128) {
            snapshot.window_title = Some(text);
        } else if let Some(text) = self.property_text(
            window,
            u32::from(xproto::AtomEnum::WM_NAME),
            u32::from(xproto::AtomEnum::STRING),
            128,
        ) {
            snapshot.window_title = Some(text);
        }
        snapshot
    }

    /// One window property as text, up to `limit` bytes, if it is text.
    fn property_text(
        &self,
        window: Window,
        property: xproto::Atom,
        kind: xproto::Atom,
        limit: u32,
    ) -> Option<String> {
        let reply = self
            .conn
            .get_property(false, window, property, kind, 0, limit)
            .ok()?
            .reply()
            .ok()?;
        let text = reply
            .value
            .split(|&byte| byte == 0)
            .find(|part| !part.is_empty())?;
        std::str::from_utf8(text).ok().map(str::to_owned)
    }

    fn atom(&self, name: &str) -> Result<xproto::Atom, Box<dyn std::error::Error>> {
        let reply = self
            .conn
            .intern_atom(false, name.as_bytes())
            .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)?
            .reply()
            .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)?;
        Ok(reply.atom)
    }
}

#[async_trait]
impl DesktopBackend for X11Desktop {
    fn name(&self) -> &'static str {
        "x11"
    }

    async fn capture(&self, cause: CaptureCause) -> Result<CapturedFrame, DesktopError> {
        let (pixels, width, height) = {
            let inner = self.inner.lock().expect("x11 connection lock");
            inner.capture_pixels()?
        };
        let frame_id = self
            .frames
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let digest = region_digest(&pixels, width, &Region::new(0, 0, width, height));
        let (screen, snapshot) = {
            let inner = self.inner.lock().expect("x11 connection lock");
            (inner.screen, inner.window_snapshot())
        };
        let meta = FrameMeta {
            session_id: self.session_id,
            frame_id: FrameId(frame_id),
            captured_mono_ns: self.clock.now_mono_ns(),
            display_id: u32::try_from(screen).unwrap_or(u32::MAX),
            screen_config_id: {
                let inner = self.inner.lock().expect("x11 connection lock");
                inner.screen_config_id.clone()
            },
            capture_rect: Region::new(0, 0, width, height),
            pixel_width: width,
            pixel_height: height,
            scale_factor_milli: 1000,
            cause,
            keyframe: is_keyframe(cause),
            content_hash: Some(ActionHash::from_u64(digest)),
            window_snapshot: snapshot,
        };
        Ok(CapturedFrame {
            meta,
            pixels: Bytes::from(pixels),
            text_hint: None,
        })
    }

    async fn dispatch(
        &self,
        _permit: &DispatchPermit,
        op: &ExecutableCommand,
    ) -> Result<DispatchReceipt, DesktopError> {
        let started = self.clock.now_mono_ns();
        let inner = self.inner.lock().expect("x11 connection lock");
        let mut held = self.held.lock().expect("held input state lock");
        if held.home.is_none() {
            held.home = inner.pointer().ok();
        }
        match op {
            ExecutableCommand::MovePointer { x, y } => inner.warp(*x, *y)?,
            ExecutableCommand::Button { button, pressed } => {
                inner.fake(
                    if *pressed {
                        BUTTON_PRESS
                    } else {
                        BUTTON_RELEASE
                    },
                    *button,
                )?;
                if *pressed {
                    held.buttons.insert(*button);
                } else {
                    held.buttons.remove(button);
                }
            }
            ExecutableCommand::Key { code, pressed } => {
                inner.key(code, *pressed)?;
                if *pressed {
                    held.keys.insert(code.clone());
                } else {
                    held.keys.remove(code);
                }
            }
            ExecutableCommand::TypeChunk { text } => {
                for character in text.chars() {
                    inner.type_one(character)?;
                }
            }
            ExecutableCommand::Paste { text } => {
                return Err(DesktopError::Refused(format!(
                    "paste is not implemented yet; {len} characters had nowhere to go",
                    len = text.chars().count()
                )));
            }
            ExecutableCommand::Scroll { delta_x, delta_y } => {
                // one notch is one button press; 4 and 5 are up and down, 6 and 7
                // left and right (X11 buttons, design 7.2)
                for (delta, up, down) in [(*delta_y, 4u8, 5u8), (*delta_x, 7u8, 6u8)] {
                    let button = if delta > 0 { up } else { down };
                    for _ in 0..delta.unsigned_abs() {
                        inner.fake(BUTTON_PRESS, button)?;
                        inner.fake(BUTTON_RELEASE, button)?;
                    }
                }
            }
            ExecutableCommand::Sleep { duration_ms } => {
                std::thread::sleep(std::time::Duration::from_millis(*duration_ms));
            }
        }
        Ok(DispatchReceipt {
            started_mono_ns: started,
            completed_mono_ns: self.clock.now_mono_ns(),
        })
    }

    async fn restore_input_state(
        &self,
        entries: &[InputStateEntry],
    ) -> Result<RestoreReceipt, DesktopError> {
        let inner = self.inner.lock().expect("x11 connection lock");
        let mut held = self.held.lock().expect("held input state lock");
        let mut restored = Vec::new();
        for entry in entries {
            match &entry.kind {
                InputStateKind::PointerButton { button } => {
                    inner.fake(BUTTON_RELEASE, *button)?;
                    held.buttons.remove(button);
                }
                InputStateKind::Key { code } => {
                    inner.key(code, false)?;
                    held.keys.remove(code);
                }
                InputStateKind::Modifiers { .. } => {
                    for modifier in ["Shift", "Ctrl", "Alt", "Super", "Meta"] {
                        let _ = inner.key(modifier, false);
                    }
                }
                InputStateKind::PointerPosition => {
                    if let Some((x, y)) = held.home {
                        inner.warp(
                            u32::try_from(x).unwrap_or_default(),
                            u32::try_from(y).unwrap_or_default(),
                        )?;
                    }
                }
                // this backend does not change these, so it cannot restore them
                InputStateKind::KeyboardMapping { .. } | InputStateKind::Clipboard => continue,
            }
            restored.push(entry.kind.clone());
        }
        inner.conn.flush().map_err(check_display)?;
        Ok(RestoreReceipt {
            restored,
            completed_mono_ns: self.clock.now_mono_ns(),
        })
    }
}

/// A window the tests can draw, map and watch, on any X display.
pub struct TestWindow {
    pub id: Window,
    conn: RustConnection,
}

impl TestWindow {
    /// A solid-colour window at (x, y), 80x50, on the root of `screen`.
    pub fn colour(
        display: Option<&str>,
        x: i16,
        y: i16,
        red: u8,
        green: u8,
        blue: u8,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let (conn, screen) = x11rb::connect(display)?;
        let root = conn.setup().roots[screen].root;
        let id = conn.generate_id()?;
        let depth = conn.setup().roots[screen].root_depth;
        let visual = conn.setup().roots[screen].root_visual;
        let pixel = pixel_of(depth, red, green, blue);
        conn.create_window(
            depth,
            id,
            root,
            x,
            y,
            80,
            50,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &xproto::CreateWindowAux::new().background_pixel(pixel),
        )?;
        conn.change_window_attributes(
            id,
            &xproto::ChangeWindowAttributesAux::new()
                .event_mask(EventMask::BUTTON_PRESS | EventMask::KEY_PRESS),
        )?;
        conn.map_window(id)?;
        conn.flush()?;
        Ok(Self { id, conn })
    }

    /// Waits until the next event of a kind arrives, and gives it.
    pub fn wait_for_event(&self) -> Result<x11rb::protocol::Event, Box<dyn std::error::Error>> {
        self.conn.wait_for_event().map_err(|e| Box::new(e) as _)
    }

    /// Flushes the test connection.
    pub fn flush(&self) -> Result<(), Box<dyn std::error::Error>> {
        self.conn.flush().map_err(|e| Box::new(e) as _)
    }
}

/// The pixel a depth-24 root window shows for this colour: red in bits 16 to
/// 23, green in 8 to 15, blue in 0 to 7, on every true-colour layout.
fn pixel_of(depth: u8, red: u8, green: u8, blue: u8) -> u32 {
    if depth == 24 || depth == 32 {
        (u32::from(red) << 16) | (u32::from(green) << 8) | u32::from(blue)
    } else {
        0
    }
}

//! The desktop backend trait, executable commands and the virtual desktop.
//!
//! The executor never sends "an action" to the OS. It sends sub-operations,
//! one at a time, each declaring what shared input state it touches. That is
//! what makes the input-state ledger possible (design §7.8, §9.12).

use async_trait::async_trait;
use bytes::Bytes;
use skydive_protocol::{
    ActionId, ActionKind, CaptureCause, Clock, DispatchPermit, ExpectedEffect, FrameId, FrameMeta,
    InputStateEntry, InputStateKind, PermitId, Region, SessionId,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// One operation against the operating system. No natural language, no extension fields.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ExecutableCommand {
    MovePointer { x: u32, y: u32 },
    Button { button: u8, pressed: bool },
    Key { code: String, pressed: bool },
    TypeChunk { text: String },
    Paste { text: String },
    Scroll { delta_x: i32, delta_y: i32 },
    Sleep { duration_ms: u64 },
}

/// A sub-operation together with the shared input state it may change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubOperation {
    pub command: ExecutableCommand,
    pub touches: BTreeSet<InputStateKind>,
}

/// Derives the ordered sub-operations of an action kind.
///
/// A click is press then release. A chord is press-modifiers, press-key,
/// release-key, release-modifiers. Once the first sub-operation that changes
/// shared state has run, the executor runs the rest through.
pub fn plan(kind: &ActionKind) -> Vec<SubOperation> {
    let one = |command: ExecutableCommand, touch: InputStateKind| SubOperation {
        command,
        touches: BTreeSet::from([touch]),
    };
    match kind {
        ActionKind::Label { .. } | ActionKind::Done { .. } => Vec::new(),
        ActionKind::Wait { duration_ms } => {
            vec![SubOperation {
                command: ExecutableCommand::Sleep {
                    duration_ms: *duration_ms,
                },
                touches: BTreeSet::new(),
            }]
        }
        ActionKind::Click { target, button } => {
            let (x, y) = centre(target.target_region);
            let button = skydive_protocol::button_code(*button);
            vec![
                one(
                    ExecutableCommand::MovePointer { x, y },
                    InputStateKind::PointerPosition,
                ),
                one(
                    ExecutableCommand::Button {
                        button,
                        pressed: true,
                    },
                    InputStateKind::PointerButton { button },
                ),
                one(
                    ExecutableCommand::Button {
                        button,
                        pressed: false,
                    },
                    InputStateKind::PointerButton { button },
                ),
            ]
        }
        ActionKind::Key { chord, .. } => {
            let mut ops = Vec::new();
            for modifier in chord.modifiers.names() {
                ops.push(one(
                    ExecutableCommand::Key {
                        code: modifier.to_owned(),
                        pressed: true,
                    },
                    InputStateKind::Modifiers {
                        set: chord.modifiers,
                    },
                ));
            }
            ops.push(one(
                ExecutableCommand::Key {
                    code: chord.key.clone(),
                    pressed: true,
                },
                InputStateKind::Key {
                    code: chord.key.clone(),
                },
            ));
            ops.push(one(
                ExecutableCommand::Key {
                    code: chord.key.clone(),
                    pressed: false,
                },
                InputStateKind::Key {
                    code: chord.key.clone(),
                },
            ));
            for modifier in chord
                .modifiers
                .names()
                .into_iter()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                ops.push(one(
                    ExecutableCommand::Key {
                        code: modifier.to_owned(),
                        pressed: false,
                    },
                    InputStateKind::Modifiers {
                        set: chord.modifiers,
                    },
                ));
            }
            ops
        }
        ActionKind::Type { text, input_mode } => match input_mode {
            skydive_protocol::TextInputMode::Keystroke => vec![SubOperation {
                command: ExecutableCommand::TypeChunk { text: text.clone() },
                touches: BTreeSet::from([
                    InputStateKind::Modifiers {
                        set: skydive_protocol::ModifierSet::NONE,
                    },
                    InputStateKind::Key {
                        code: "text-chunk".to_owned(),
                    },
                ]),
            }],
            skydive_protocol::TextInputMode::Paste => vec![one(
                ExecutableCommand::Paste { text: text.clone() },
                InputStateKind::Clipboard,
            )],
        },
        ActionKind::Scroll {
            target,
            delta_x,
            delta_y,
        } => {
            let (x, y) = target
                .as_ref()
                .and_then(|t| t.target_region)
                .map_or((0, 0), |r| centre(Some(r)));
            vec![
                one(
                    ExecutableCommand::MovePointer { x, y },
                    InputStateKind::PointerPosition,
                ),
                one(
                    ExecutableCommand::Scroll {
                        delta_x: *delta_x,
                        delta_y: *delta_y,
                    },
                    InputStateKind::PointerButton { button: 4 },
                ),
            ]
        }
    }
}

fn centre(region: Option<Region>) -> (u32, u32) {
    region.map_or((0, 0), |r| (r.x + r.w / 2, r.y + r.h / 2))
}

/// What the backend reports after one sub-operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchReceipt {
    pub started_mono_ns: u64,
    pub completed_mono_ns: u64,
}

/// What the backend reports after restoring ledgered input state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReceipt {
    pub restored: Vec<InputStateKind>,
    pub completed_mono_ns: u64,
}

/// A captured frame: metadata plus pixels in RGBA8, row-major, `meta.pixel_width * 4` bytes per row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedFrame {
    pub meta: FrameMeta,
    pub pixels: Bytes,
    /// Text the backend can read back, when it can. Used for `TextPresent`.
    pub text_hint: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum DesktopError {
    #[error("desktop backend unavailable: {0}")]
    Unavailable(String),
    #[error("the backend refused the operation: {0}")]
    Refused(String),
    #[error("the executor died after {after} sub-operation(s)")]
    Crashed { after: usize },
}

/// The only interface through which anything reaches the desktop.
#[async_trait]
pub trait DesktopBackend: Send + Sync {
    fn name(&self) -> &'static str;

    async fn capture(&self, cause: CaptureCause) -> Result<CapturedFrame, DesktopError>;

    /// Performs one sub-operation. The permit is passed for the record; the
    /// executor has already done the gate check (L2).
    async fn dispatch(
        &self,
        permit: &DispatchPermit,
        op: &ExecutableCommand,
    ) -> Result<DispatchReceipt, DesktopError>;

    async fn restore_input_state(
        &self,
        entries: &[InputStateEntry],
    ) -> Result<RestoreReceipt, DesktopError>;
}

/// The outcome of checking an expected effect against the frames around an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectCheck {
    Holds,
    DoesNotHold,
    /// The backend cannot tell. That is `Observed` or `EffectUnknown`, never `Succeeded`.
    Undecidable,
}

/// A cheap, stable digest of a region of an RGBA8 frame.
pub fn region_digest(pixels: &[u8], width: u32, region: &Region) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let row_bytes = width as usize * 4;
    let mut mix = |byte: u8| {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    };
    let clamp_w = region.w.min(width.saturating_sub(region.x));
    for y in region.y..region.y.saturating_add(region.h) {
        let row_start = y as usize * row_bytes + region.x as usize * 4;
        let Some(row) = pixels.get(row_start..row_start + clamp_w as usize * 4) else {
            break;
        };
        for pixel in row.as_chunks::<16>().0 {
            for byte in pixel {
                mix(*byte);
            }
        }
        mix(0xA5);
    }
    hash
}

/// Checks an expected effect against the pre- and post-action frames (design §5.7).
pub fn check_effect(
    expected: &ExpectedEffect,
    pre: &CapturedFrame,
    post: &CapturedFrame,
) -> EffectCheck {
    let digest = |frame: &CapturedFrame, region: &Region| {
        region_digest(&frame.pixels, frame.meta.pixel_width, region)
    };
    match expected {
        ExpectedEffect::RegionChanged { region } => {
            if digest(pre, region) == digest(post, region) {
                EffectCheck::DoesNotHold
            } else {
                EffectCheck::Holds
            }
        }
        ExpectedEffect::WindowChanged => {
            if pre.meta.window_snapshot == post.meta.window_snapshot {
                EffectCheck::DoesNotHold
            } else {
                EffectCheck::Holds
            }
        }
        ExpectedEffect::FocusChanged { expected_focus } => {
            match &post.meta.window_snapshot.focus_id {
                Some(focus) if focus == expected_focus => EffectCheck::Holds,
                Some(_) => EffectCheck::DoesNotHold,
                None => EffectCheck::Undecidable,
            }
        }
        ExpectedEffect::TextPresent { text, .. } => match &post.text_hint {
            Some(visible) if visible.contains(text.as_str()) => EffectCheck::Holds,
            Some(_) => EffectCheck::DoesNotHold,
            None => EffectCheck::Undecidable,
        },
        ExpectedEffect::NoUnexpectedChange => {
            if pre.meta.content_hash == post.meta.content_hash {
                EffectCheck::Holds
            } else {
                EffectCheck::DoesNotHold
            }
        }
        ExpectedEffect::ModelValidationRequired => EffectCheck::Undecidable,
    }
}

/// One sub-operation the virtual desktop received, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchRecord {
    pub action_id: ActionId,
    pub permit_id: PermitId,
    pub command: ExecutableCommand,
    pub at_mono_ns: u64,
}

/// A rectangle in the virtual scene that a click toggles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Widget {
    pub id: u32,
    pub region: Region,
    pub toggled: bool,
}

#[derive(Default)]
struct VirtualState {
    pointer: (u32, u32),
    buttons_down: BTreeSet<u8>,
    keys_down: BTreeSet<String>,
    typed: String,
    dispatches: Vec<DispatchRecord>,
    restores: Vec<RestoreReceipt>,
    widgets: BTreeMap<u32, Widget>,
}

/// A desktop that exists only in memory: records every dispatch, toggles
/// widgets when they are clicked, and paints frames from its own state.
pub struct VirtualDesktop {
    session_id: SessionId,
    width: u32,
    height: u32,
    clock: Arc<dyn Clock>,
    frames: AtomicU64,
    state: Mutex<VirtualState>,
}

impl VirtualDesktop {
    pub fn new(session_id: SessionId, clock: Arc<dyn Clock>) -> Self {
        Self::with_size(session_id, clock, 320, 200)
    }

    pub fn with_size(
        session_id: SessionId,
        clock: Arc<dyn Clock>,
        width: u32,
        height: u32,
    ) -> Self {
        Self {
            session_id,
            width,
            height,
            clock,
            frames: AtomicU64::new(0),
            state: Mutex::new(VirtualState {
                widgets: BTreeMap::from([
                    (
                        1,
                        Widget {
                            id: 1,
                            region: Region::new(40, 60, 80, 40),
                            toggled: false,
                        },
                    ),
                    (
                        2,
                        Widget {
                            id: 2,
                            region: Region::new(200, 60, 80, 40),
                            toggled: false,
                        },
                    ),
                ]),
                ..VirtualState::default()
            }),
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Every sub-operation received so far, in order.
    pub fn dispatches(&self) -> Vec<DispatchRecord> {
        self.state
            .lock()
            .expect("virtual desktop lock")
            .dispatches
            .clone()
    }

    /// Every sub-operation received for one action, in order.
    pub fn dispatches_for(&self, action_id: &ActionId) -> Vec<DispatchRecord> {
        self.dispatches()
            .into_iter()
            .filter(|d| &d.action_id == action_id)
            .collect()
    }

    pub fn restores(&self) -> Vec<RestoreReceipt> {
        self.state
            .lock()
            .expect("virtual desktop lock")
            .restores
            .clone()
    }

    pub fn widgets(&self) -> Vec<Widget> {
        self.state
            .lock()
            .expect("virtual desktop lock")
            .widgets
            .values()
            .copied()
            .collect()
    }

    pub fn typed_text(&self) -> String {
        self.state
            .lock()
            .expect("virtual desktop lock")
            .typed
            .clone()
    }

    /// Input state that is currently held down in the virtual desktop.
    pub fn held(&self) -> BTreeSet<InputStateKind> {
        let state = self.state.lock().expect("virtual desktop lock");
        let mut held = BTreeSet::new();
        held.extend(
            state
                .buttons_down
                .iter()
                .map(|button| InputStateKind::PointerButton { button: *button }),
        );
        held.extend(
            state
                .keys_down
                .iter()
                .map(|code| InputStateKind::Key { code: code.clone() }),
        );
        held
    }
}

#[async_trait]
impl DesktopBackend for VirtualDesktop {
    fn name(&self) -> &'static str {
        "virtual"
    }

    async fn capture(&self, cause: CaptureCause) -> Result<CapturedFrame, DesktopError> {
        let frame_id = self.frames.fetch_add(1, Ordering::SeqCst) + 1;
        let state = self.state.lock().expect("virtual desktop lock");
        let mut pixels = vec![0u8; (self.width * self.height * 4) as usize];
        // background gradient
        for y in 0..self.height {
            for x in 0..self.width {
                let i = ((y * self.width + x) * 4) as usize;
                pixels[i] = 18 + u8::try_from(x * 20 / self.width).unwrap_or(u8::MAX);
                pixels[i + 1] = 22 + u8::try_from(y * 30 / self.height).unwrap_or(u8::MAX);
                pixels[i + 2] = 34;
                pixels[i + 3] = 255;
            }
        }
        for widget in state.widgets.values() {
            paint(
                &mut pixels,
                self.width,
                &widget.region,
                if widget.toggled {
                    [46, 204, 113, 255]
                } else {
                    [241, 196, 15, 255]
                },
            );
        }
        let content_hash = region_digest(
            &pixels,
            self.width,
            &Region::new(0, 0, self.width, self.height),
        );
        let pixels = Bytes::from(pixels);
        let meta = FrameMeta {
            session_id: self.session_id,
            frame_id: FrameId(frame_id),
            captured_mono_ns: self.clock.now_mono_ns(),
            display_id: 0,
            screen_config_id: "virtual-single-display".to_owned(),
            capture_rect: Region::new(0, 0, self.width, self.height),
            pixel_width: self.width,
            pixel_height: self.height,
            scale_factor_milli: 1000,
            cause,
            keyframe: is_keyframe(cause),
            content_hash: Some(skydive_protocol::ActionHash::from_u64(content_hash)),
            window_snapshot: skydive_protocol::WindowSnapshot {
                app_class: Some("skydive-test-app".to_owned()),
                window_title: Some("Skydive test application".to_owned()),
                window_id: Some(1),
                focus_id: Some("test-app-main".to_owned()),
                controlled_test_app: true,
            },
        };
        Ok(CapturedFrame {
            meta,
            pixels,
            text_hint: Some(state.typed.clone()),
        })
    }

    async fn dispatch(
        &self,
        permit: &DispatchPermit,
        op: &ExecutableCommand,
    ) -> Result<DispatchReceipt, DesktopError> {
        let started = self.clock.now_mono_ns();
        let mut state = self.state.lock().expect("virtual desktop lock");
        match op {
            ExecutableCommand::MovePointer { x, y } => state.pointer = (*x, *y),
            ExecutableCommand::Button { button, pressed } => {
                if *pressed {
                    state.buttons_down.insert(*button);
                    let (px, py) = state.pointer;
                    for widget in state.widgets.values_mut() {
                        if widget.region.contains(px, py) {
                            widget.toggled = !widget.toggled;
                        }
                    }
                } else {
                    state.buttons_down.remove(button);
                }
            }
            ExecutableCommand::Key { code, pressed } => {
                if *pressed {
                    state.keys_down.insert(code.clone());
                } else {
                    state.keys_down.remove(code);
                }
            }
            ExecutableCommand::TypeChunk { text } | ExecutableCommand::Paste { text } => {
                state.typed.push_str(text);
            }
            ExecutableCommand::Scroll { .. } | ExecutableCommand::Sleep { .. } => {}
        }
        let completed = self.clock.now_mono_ns();
        state.dispatches.push(DispatchRecord {
            action_id: permit.action_id,
            permit_id: permit.permit_id,
            command: op.clone(),
            at_mono_ns: completed,
        });
        Ok(DispatchReceipt {
            started_mono_ns: started,
            completed_mono_ns: completed,
        })
    }

    async fn restore_input_state(
        &self,
        entries: &[InputStateEntry],
    ) -> Result<RestoreReceipt, DesktopError> {
        let mut state = self.state.lock().expect("virtual desktop lock");
        let mut restored = Vec::new();
        // newest first
        for entry in entries.iter().rev() {
            let kind = entry.kind.clone();
            match &kind {
                InputStateKind::PointerButton { button } => {
                    state.buttons_down.remove(button);
                }
                InputStateKind::Key { code } => {
                    state.keys_down.remove(code);
                }
                InputStateKind::Modifiers { set } => {
                    for name in set.names() {
                        state.keys_down.remove(name);
                    }
                }
                InputStateKind::PointerPosition
                | InputStateKind::KeyboardMapping { .. }
                | InputStateKind::Clipboard => {}
            }
            restored.push(kind);
        }
        let receipt = RestoreReceipt {
            restored,
            completed_mono_ns: self.clock.now_mono_ns(),
        };
        state.restores.push(receipt.clone());
        Ok(receipt)
    }
}

fn paint(pixels: &mut [u8], width: u32, region: &Region, rgba: [u8; 4]) {
    for y in region.y..region.y.saturating_add(region.h) {
        for x in region.x..region.x.saturating_add(region.w) {
            let i = ((y * width + x) * 4) as usize;
            if let Some(slot) = pixels.get_mut(i..i + 4) {
                slot.copy_from_slice(&rgba);
            }
        }
    }
}

/// Whether a capture with this cause must be kept and processed as a keyframe.
///
/// One rule for every backend, so a frame means the same thing wherever it
/// came from (design 5.4).
pub fn is_keyframe(cause: CaptureCause) -> bool {
    matches!(
        cause,
        CaptureCause::TaskStarted
            | CaptureCause::BeforeActionDispatch
            | CaptureCause::AfterActionDispatch
            | CaptureCause::ModelRequested
            | CaptureCause::WindowGeometryChanged
            | CaptureCause::ResumeFromInterruption
            | CaptureCause::BenchmarkStimulus
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use skydive_protocol::{MouseButton, NormCoord, Target};

    fn click_target(region: Option<Region>) -> ActionKind {
        ActionKind::Click {
            target: Target {
                space: skydive_protocol::CoordinateSpace::FullDisplayNormalized,
                x: NormCoord::new(0).unwrap(),
                y: NormCoord::new(0).unwrap(),
                display_id: 0,
                window_id: None,
                capture_rect: Region::new(0, 0, 320, 200),
                base_frame_id: FrameId(1),
                target_region: region,
                accessibility_ref: None,
            },
            button: MouseButton::Left,
        }
    }

    #[test]
    fn a_click_is_move_press_release_and_a_chord_brackets_its_modifiers() {
        let ops = plan(&click_target(Some(Region::new(40, 60, 80, 40))));
        let commands: Vec<&ExecutableCommand> = ops.iter().map(|op| &op.command).collect();
        assert!(matches!(
            commands[0],
            ExecutableCommand::MovePointer { x: 80, y: 80 }
        ));
        assert!(matches!(
            commands[1],
            ExecutableCommand::Button { pressed: true, .. }
        ));
        assert!(matches!(
            commands[2],
            ExecutableCommand::Button { pressed: false, .. }
        ));

        let chord = plan(&ActionKind::Key {
            target: None,
            chord: skydive_protocol::KeyChord::with("S", skydive_protocol::ModifierSet::CTRL),
        });
        let codes: Vec<(String, bool)> = chord
            .iter()
            .map(|op| match &op.command {
                ExecutableCommand::Key { code, pressed } => (code.clone(), *pressed),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            codes,
            vec![
                ("Ctrl".into(), true),
                ("S".into(), true),
                ("S".into(), false),
                ("Ctrl".into(), false)
            ]
        );
    }

    #[test]
    fn actions_without_os_effect_plan_nothing() {
        assert_eq!(
            plan(&ActionKind::Label {
                text: "x".into(),
                target: None
            }),
            [] as [SubOperation; 0]
        );
        assert_eq!(
            plan(&ActionKind::Done {
                summary: String::new()
            }),
            [] as [SubOperation; 0]
        );
    }

    #[tokio::test]
    async fn the_virtual_desktop_records_toggles_and_restores() {
        let desktop = VirtualDesktop::new(
            SessionId::new(),
            Arc::new(skydive_protocol::VirtualClock::new()),
        );
        let before = desktop.capture(CaptureCause::TaskStarted).await.unwrap();
        let permit = DispatchPermit {
            permit_id: PermitId::new(),
            action_id: ActionId::new(),
            session_id: SessionId::new(),
            task_id: skydive_protocol::TaskId::new(),
            generation: skydive_protocol::Generation(1),
            model_epoch: skydive_protocol::ModelEpoch(1),
            action_hash: skydive_protocol::ActionHash([0; 32]),
            issued_mono_ns: 0,
            expires_mono_ns: u64::MAX,
        };
        for op in plan(&click_target(Some(Region::new(40, 60, 80, 40)))) {
            desktop.dispatch(&permit, &op.command).await.unwrap();
        }
        assert_eq!(desktop.dispatches_for(&permit.action_id).len(), 3);
        let after = desktop
            .capture(CaptureCause::AfterActionDispatch)
            .await
            .unwrap();
        let region = Region::new(40, 60, 80, 40);
        assert_eq!(
            check_effect(&ExpectedEffect::RegionChanged { region }, &before, &after),
            EffectCheck::Holds
        );
        assert_eq!(
            check_effect(&ExpectedEffect::NoUnexpectedChange, &before, &after),
            EffectCheck::DoesNotHold
        );
        assert_eq!(
            check_effect(&ExpectedEffect::ModelValidationRequired, &before, &after),
            EffectCheck::Undecidable
        );

        // press only, as after a crash between press and release
        desktop
            .dispatch(
                &permit,
                &ExecutableCommand::Button {
                    button: 1,
                    pressed: true,
                },
            )
            .await
            .unwrap();
        assert!(desktop
            .held()
            .contains(&InputStateKind::PointerButton { button: 1 }));
        let entries = [InputStateEntry {
            session_id: permit.session_id,
            entry_seq: 1,
            action_id: permit.action_id,
            kind: InputStateKind::PointerButton { button: 1 },
            previous: None,
            written_mono_ns: 0,
            restored_mono_ns: None,
        }];
        let receipt = desktop.restore_input_state(&entries).await.unwrap();
        assert_eq!(
            receipt.restored,
            vec![InputStateKind::PointerButton { button: 1 }]
        );
        assert!(desktop.held().is_empty());
    }
}

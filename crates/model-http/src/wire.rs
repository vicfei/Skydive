//! The shape of what goes to and comes from an OpenAI-compatible chat API,
//! and what a model's answer has to be to become a proposal.

use crate::image::Picture;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use skydive_protocol::*;
use std::fmt::Write;

/// One request, for `POST {base}/chat/completions`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChatRequest {
    pub model: String,
    pub max_tokens: u32,
    pub messages: Vec<Message>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    System { content: String },
    User { content: Vec<ContentPart> },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text { text: String },
    ImageUrl { image_url: Image },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Image {
    pub url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatResponse {
    #[serde(default)]
    pub choices: Vec<Choice>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Choice {
    pub message: ResponseMessage,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResponseMessage {
    pub content: Option<Answer>,
}

/// The assistant's content: one string, or parts that hold the text.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Answer {
    Text(String),
    Parts(Vec<Part>),
}

#[derive(Debug, Clone, Deserialize)]
pub struct Part {
    pub r#type: String,
    #[serde(default)]
    pub text: Option<String>,
}

impl ChatResponse {
    /// What the assistant said, from its first choice.
    pub fn text(&self) -> Option<String> {
        let message = &self.choices.first()?.message;
        Some(match message.content.as_ref()? {
            Answer::Text(text) => text.clone(),
            Answer::Parts(parts) => parts
                .iter()
                .filter(|part| part.r#type == "text")
                .filter_map(|part| part.text.as_deref())
                .collect::<Vec<_>>()
                .join(""),
        })
    }
}

/// How long a rationale is kept. It is a summary, for the record.
const RATIONALE_CHARS: usize = 240;

/// What the model is told on every request.
pub const SYSTEM_PROMPT: &str = "\
You are the eyes and the judgement of a desktop agent. You see one screenshot at a time and answer with exactly one next action. You never act yourself: a separate core carries every action out, checks each one before and after, may ask the user first, and may refuse it.

Rules:
- Answer with one JSON object and nothing else: no prose before or after it, no code fences.
- Propose exactly one action per answer. The smallest action that makes progress is the right one.
- Coordinates are integers from 0 to 1000 across the whole screenshot: x=0 is the left edge, y=0 is the top edge, and 1000 is the opposite edge.
- Never assume that an action happened. WHAT HAPPENED SO FAR says what did. If it does not say that an action succeeded, the action did not succeed.
- Do not repeat an action that was refused or that failed. Look at the screenshot again and find another way, or answer with kind \"wait\" if the screen needs time to change.
- Typed text goes to whatever has keyboard focus in the screenshot. Look at what has focus before you type, and never type into a field that may be a password or a secure prompt.
- When the task is complete, or cannot be completed, answer with kind \"done\" and say in \"summary\" what was achieved.
- When you say the task is done, the user is asked whether they agree. If WHAT HAPPENED SO FAR says they do not, look at the screen again and keep going. Do not simply say it is done again.

The JSON object:
{\"rationale\": \"<one short sentence>\", \"action\": <one of the actions below>, \"expected_effect\": <one of the effects below, or null>}

Actions:
{\"kind\": \"click\", \"x\": 250, \"y\": 400, \"button\": \"left\"}
{\"kind\": \"key\", \"key\": \"Enter\", \"modifiers\": [\"ctrl\"], \"x\": 500, \"y\": 300}
     \"key\" is one key by name, exactly as written: a letter, a digit, or Enter, Tab, Escape, Backspace, Delete, space, Up, Down, Left, Right, Home, End, PageUp, PageDown. \"modifiers\" may hold ctrl, shift, alt and super. \"x\" and \"y\" are optional: where the pointer should be put first.
{\"kind\": \"type\", \"text\": \"hello\"}
{\"kind\": \"scroll\", \"x\": 500, \"y\": 500, \"dx\": 0, \"dy\": -3}
     \"dx\" and \"dy\" are notches; positive is right and down.
{\"kind\": \"wait\", \"duration_ms\": 500}
{\"kind\": \"done\", \"summary\": \"<what was achieved>\"}

Expected effects, each of which says how the next screenshot can show that the action worked:
{\"region_changed\": {\"x\": 40, \"y\": 60, \"w\": 80, \"h\": 40}}
     the box that should look different, in the same 0..1000 coordinates
{\"window_changed\": true}
     a different window should be in front
{\"focus_changed\": \"<the control that should have focus>\"}
{\"text_present\": {\"text\": \"hello\", \"region\": {\"x\": 200, \"y\": 60, \"w\": 80, \"h\": 40}}}
     the region is optional
{\"no_unexpected_change\": true}
     nothing on the screen should have changed
{\"model_validation_required\": true}
     only another look can tell; a last resort
null
     when nothing on screen can show whether it worked";

/// Everything the model is shown in one request, besides the system prompt.
#[derive(Debug, Clone, PartialEq)]
pub struct Turn<'a> {
    /// What the user asked for.
    pub task: &'a str,
    /// What became of the model's earlier suggestions, oldest first.
    pub history: &'a [String],
    /// The frame the model is asked to look at.
    pub frame: &'a FrameMeta,
    pub picture: &'a Picture,
    /// How old the frame was when it was sent.
    pub age_ms: u64,
    /// A keyframe that arrived late.
    pub delayed: bool,
}

/// The user's part of a request: what is wanted, what happened, and the screenshot.
pub fn user_message(turn: &Turn) -> Message {
    let mut text = format!("TASK: {}\n\nWHAT HAPPENED SO FAR:", turn.task.trim());
    if turn.history.is_empty() {
        text.push_str("\nNothing yet. This is your first action.");
    } else {
        for line in turn.history {
            text.push('\n');
            text.push_str(line);
        }
    }
    let _ = write!(
        text,
        "\n\nSCREENSHOT: {}x{} pixels.",
        turn.picture.width, turn.picture.height
    );
    if turn.age_ms > 0 {
        let _ = write!(text, " It was captured {} ms ago.", turn.age_ms);
    }
    if turn.delayed {
        text.push_str(
            " This keyframe arrived late: the screen may have changed since it was captured.",
        );
    }
    Message::User {
        content: vec![
            ContentPart::Text { text },
            ContentPart::ImageUrl {
                image_url: Image {
                    url: format!(
                        "data:image/jpeg;base64,{}",
                        base64::engine::general_purpose::STANDARD.encode(&turn.picture.jpeg)
                    ),
                },
            },
        ],
    }
}

/// The JSON object in a model's answer, wherever in the text it put it.
pub fn json_object(answer: &str) -> Option<&str> {
    let trimmed = answer.trim();
    let unfenced = trimmed.strip_prefix("```").map_or(trimmed, |rest| {
        let rest = rest.trim_start_matches(|c: char| c.is_ascii_alphabetic());
        rest.trim_end_matches("```").trim()
    });
    let start = unfenced.find('{')?;
    let end = unfenced.rfind('}')?;
    (end >= start).then(|| &unfenced[start..=end])
}

/// Reads a model's answer as one proposal on the frame it was shown. Anything
/// that is not exactly one action, in the agreed shape, is refused by name.
pub fn proposal_from_json(
    value: &Value,
    frame: &FrameMeta,
    planner_id: &str,
    proposal_id: String,
) -> Result<ProposedAction, String> {
    let object = value.as_object().ok_or("the answer is not a JSON object")?;
    let action = object.get("action").ok_or("the answer names no action")?;
    let kind = kind_from_json(action)?;
    let expected_effect = match object.get("expected_effect") {
        None | Some(Value::Null) => None,
        Some(effect) => Some(effect_from_json(effect, frame)?),
    };
    Ok(ProposedAction {
        proposal_id,
        planner_id: planner_id.to_owned(),
        kind,
        // A chat model cannot reference frames: it was shown one, and says what
        // it would do. The gateway binds the proposal to the frame the adapter
        // was shown most recently, and the core re-verifies the target on a
        // fresh keyframe before a permit (design 5.6, AdapterInferred).
        basis: ProposalBasis::Unspecified,
        rationale_summary: object
            .get("rationale")
            .and_then(Value::as_str)
            .map(|rationale| rationale.trim().chars().take(RATIONALE_CHARS).collect()),
        expected_effect,
        proposed_expiry_ms: None,
        model_risk_hint: None,
    })
}

/// Reads a model's answer as a proposal, and as a few words on what was
/// suggested, for the history the next request carries.
pub fn read_answer(
    answer: &str,
    frame: &FrameMeta,
    planner_id: &str,
    proposal_id: String,
) -> Result<(ProposedAction, String), String> {
    let json = json_object(answer).ok_or("the answer holds no JSON object")?;
    let value: Value =
        serde_json::from_str(json).map_err(|error| format!("the answer is not JSON: {error}"))?;
    let what = describe(&value["action"]);
    let proposal = proposal_from_json(&value, frame, planner_id, proposal_id)?;
    Ok((proposal, what))
}

/// What was suggested, in a few words.
fn describe(action: &Value) -> String {
    let field = |key: &str| match action.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    };
    match field("kind").as_str() {
        "click" => {
            let button = field("button");
            let button = if button.is_empty() {
                "left".to_owned()
            } else {
                button
            };
            format!("click {button} at ({}, {})", field("x"), field("y"))
        }
        "key" => {
            let chord = action
                .get("modifiers")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .chain(std::iter::once(field("key").as_str()))
                .collect::<Vec<_>>()
                .join("+");
            format!("press {chord}")
        }
        "type" => format!("type {:?}", field("text")),
        "scroll" => format!("scroll dx={} dy={}", field("dx"), field("dy")),
        "wait" => format!("wait {} ms", field("duration_ms")),
        "done" => "say the task is done".to_owned(),
        _ => "act".to_owned(),
    }
}

fn kind_from_json(action: &Value) -> Result<ProposedKind, String> {
    let kind = action
        .get("kind")
        .and_then(Value::as_str)
        .ok_or("the action names no kind")?;
    let optional_point = || -> Result<Option<ProposalTarget>, String> {
        if action.get("x").is_some() || action.get("y").is_some() {
            Ok(Some(point_from_json(action)?))
        } else {
            Ok(None)
        }
    };
    match kind {
        "click" => {
            let button = match action.get("button") {
                None => MouseButton::Left,
                Some(Value::String(button)) => MouseButton::parse(button)
                    .ok_or_else(|| format!("{button:?} is not a mouse button"))?,
                Some(_) => return Err("the button is not a name".to_owned()),
            };
            Ok(ProposedKind::Click {
                target: point_from_json(action)?,
                button,
            })
        }
        "key" => {
            let key = non_empty_text(action, "key")?;
            let mut modifiers = ModifierSet::NONE;
            for name in action
                .get("modifiers")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let name = name
                    .as_str()
                    .ok_or("the modifiers are not names")?
                    .to_ascii_lowercase();
                let bit = match name.as_str() {
                    "ctrl" | "control" => ModifierSet::CTRL,
                    "shift" => ModifierSet::SHIFT,
                    "alt" | "option" => ModifierSet::ALT,
                    "super" | "meta" | "cmd" | "command" | "win" => ModifierSet::SUPER,
                    other => return Err(format!("{other:?} is not a modifier")),
                };
                modifiers = ModifierSet(modifiers.0 | bit.0);
            }
            Ok(ProposedKind::Key {
                target: optional_point()?,
                chord: KeyChord { key, modifiers },
            })
        }
        "type" => Ok(ProposedKind::Type {
            text: non_empty_text(action, "text")?,
            input_mode: TextInputMode::Keystroke,
        }),
        "scroll" => {
            let delta_x = i32::try_from(number(action, "dx")?)
                .map_err(|_| "dx is not a number of notches".to_owned())?;
            let delta_y = i32::try_from(number(action, "dy")?)
                .map_err(|_| "dy is not a number of notches".to_owned())?;
            if delta_x == 0 && delta_y == 0 {
                return Err("the scroll goes nowhere".to_owned());
            }
            Ok(ProposedKind::Scroll {
                target: optional_point()?,
                delta_x,
                delta_y,
            })
        }
        "wait" => {
            let duration_ms = integer(action, "duration_ms")?;
            if duration_ms == 0 {
                return Err("the wait waits nothing".to_owned());
            }
            Ok(ProposedKind::Wait { duration_ms })
        }
        "done" => {
            let summary = non_empty_text(action, "summary")?;
            Ok(ProposedKind::Done { summary })
        }
        other => Err(format!("{other:?} is not an action kind")),
    }
}

fn effect_from_json(effect: &Value, frame: &FrameMeta) -> Result<ExpectedEffect, String> {
    let fields = effect
        .as_object()
        .ok_or("the expected effect is not a JSON object")?;
    let (name, value) = fields
        .iter()
        .next()
        .ok_or("the expected effect names nothing")?;
    if fields.len() > 1 {
        return Err("the expected effect names more than one effect".to_owned());
    }
    match name.as_str() {
        "region_changed" => Ok(ExpectedEffect::RegionChanged {
            region: region_from_json(value, frame)?,
        }),
        "window_changed" => Ok(ExpectedEffect::WindowChanged),
        "focus_changed" => Ok(ExpectedEffect::FocusChanged {
            expected_focus: value
                .as_str()
                .ok_or("focus_changed is not a name")?
                .trim()
                .to_owned(),
        }),
        "text_present" => Ok(ExpectedEffect::TextPresent {
            region: match value.get("region") {
                None | Some(Value::Null) => None,
                Some(region) => Some(region_from_json(region, frame)?),
            },
            text: non_empty_text(value, "text")?,
        }),
        "no_unexpected_change" => Ok(ExpectedEffect::NoUnexpectedChange),
        "model_validation_required" => Ok(ExpectedEffect::ModelValidationRequired),
        other => Err(format!("{other:?} is not an expected effect")),
    }
}

/// A point the model named, as the frame's pixels have it.
fn point_from_json(object: &Value) -> Result<ProposalTarget, String> {
    let x = coordinate(object, "x")?;
    let y = coordinate(object, "y")?;
    Ok(ProposalTarget {
        space: CoordinateSpace::FullDisplayNormalized,
        x,
        y,
        accessibility_ref: None,
    })
}

fn coordinate(object: &Value, key: &str) -> Result<NormCoord, String> {
    let value = integer(object, key)?;
    NormCoord::new(u16::try_from(value).map_err(|_| format!("the {key} is out of range"))?)
        .map_err(|_| format!("the {key} is out of range"))
}

/// A box the model named in 0..1000 coordinates, in the pixels of the frame.
fn region_from_json(object: &Value, frame: &FrameMeta) -> Result<Region, String> {
    let x = integer(object, "x")?;
    let y = integer(object, "y")?;
    let w = integer(object, "w")?;
    let h = integer(object, "h")?;
    for (name, value) in [("x", x), ("y", y), ("w", w), ("h", h)] {
        if value > u64::from(NormCoord::MAX) {
            return Err(format!("the region's {name} is out of range"));
        }
    }
    let rect = frame.capture_rect;
    // where a share of the screen's width or height starts, on the screen
    let along = |share: u64, origin: u32, len: u32| origin.saturating_add(scaled(share, len));
    Ok(Region::new(
        along(x, rect.x, rect.w),
        along(y, rect.y, rect.h),
        scaled(w, rect.w).max(1),
        scaled(h, rect.h).max(1),
    ))
}

/// `share` thousandths of `len`, as whole pixels.
fn scaled(share: u64, len: u32) -> u32 {
    u32::try_from(share * u64::from(len) / 1000).unwrap_or(u32::MAX)
}

/// A whole number. `250.0` is `250`, as far as a model's answer goes.
fn number(object: &Value, key: &str) -> Result<i64, String> {
    let value = object
        .get(key)
        .ok_or_else(|| format!("the action names no {key}"))?;
    value
        .as_i64()
        .or_else(|| {
            let float = value.as_f64()?;
            // a whole number the model wrote with a point, small enough to be exact
            if float.fract() != 0.0 || float.abs() >= 9.0e15 {
                return None;
            }
            #[allow(
                clippy::cast_possible_truncation,
                reason = "checked above to be whole and small"
            )]
            Some(float as i64)
        })
        .ok_or_else(|| format!("the {key} is not a whole number"))
}

fn integer(object: &Value, key: &str) -> Result<u64, String> {
    u64::try_from(number(object, key)?).map_err(|_| format!("the {key} is negative"))
}

fn non_empty_text(object: &Value, key: &str) -> Result<String, String> {
    let text = object
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("the action names no {key}"))?;
    if text.trim().is_empty() {
        return Err(format!("the {key} is empty"));
    }
    Ok(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> FrameMeta {
        FrameMeta {
            session_id: SessionId::new(),
            frame_id: FrameId(7),
            captured_mono_ns: 0,
            display_id: 0,
            screen_config_id: String::new(),
            capture_rect: Region::new(0, 0, 320, 200),
            pixel_width: 320,
            pixel_height: 200,
            scale_factor_milli: 1000,
            cause: CaptureCause::Periodic,
            keyframe: true,
            content_hash: None,
            window_snapshot: WindowSnapshot {
                app_class: None,
                window_title: None,
                window_id: None,
                focus_id: None,
                controlled_test_app: false,
            },
        }
    }

    fn proposal(answer: &str) -> Result<ProposedAction, String> {
        let value = serde_json::from_str(json_object(answer).unwrap()).unwrap();
        proposal_from_json(&value, &frame(), "test-model", "http-1".to_owned())
    }

    #[test]
    fn a_click_is_read_with_its_point_and_what_it_expects() {
        let proposal = proposal(
            r#"{"rationale":"The lamp is off.","action":{"kind":"click","x":250,"y":400},
                "expected_effect":{"region_changed":{"x":125,"y":300,"w":250,"h":200}}}"#,
        )
        .unwrap();
        assert_eq!(proposal.basis, ProposalBasis::Unspecified);
        assert_eq!(proposal.planner_id, "test-model");
        assert_eq!(
            proposal.kind,
            ProposedKind::Click {
                target: ProposalTarget {
                    space: CoordinateSpace::FullDisplayNormalized,
                    x: NormCoord::new(250).unwrap(),
                    y: NormCoord::new(400).unwrap(),
                    accessibility_ref: None,
                },
                button: MouseButton::Left,
            }
        );
        // 0..1000 coordinates, in the pixels of a 320x200 frame
        assert_eq!(
            proposal.expected_effect,
            Some(ExpectedEffect::RegionChanged {
                region: Region::new(40, 60, 80, 40)
            })
        );
    }

    #[test]
    fn every_other_kind_is_read_in_the_agreed_shape() {
        let key = proposal(
            r#"{"action":{"kind":"key","key":"s","modifiers":["Ctrl","shift"],"x":10,"y":10}}"#,
        )
        .unwrap();
        let ProposedKind::Key { target, chord } = key.kind else {
            unreachable!()
        };
        assert!(target.is_some());
        assert_eq!(chord.key, "s");
        assert!(chord.modifiers.contains(ModifierSet::CTRL));
        assert!(chord.modifiers.contains(ModifierSet::SHIFT));
        assert!(key.expected_effect.is_none());

        let r#type = proposal(
            r#"{"action":{"kind":"type","text":"hello"},"expected_effect":{"text_present":{"text":"hello"}}}"#,
        )
        .unwrap();
        assert_eq!(
            r#type.kind,
            ProposedKind::Type {
                text: "hello".to_owned(),
                input_mode: TextInputMode::Keystroke
            }
        );
        assert_eq!(
            r#type.expected_effect,
            Some(ExpectedEffect::TextPresent {
                region: None,
                text: "hello".to_owned()
            })
        );

        // notches may be negative, and a whole number a model wrote with a point
        let scroll = proposal(r#"{"action":{"kind":"scroll","dx":-2.0,"dy":3}}"#).unwrap();
        assert_eq!(
            scroll.kind,
            ProposedKind::Scroll {
                target: None,
                delta_x: -2,
                delta_y: 3
            }
        );
        assert_eq!(
            proposal(r#"{"action":{"kind":"wait","duration_ms":500}}"#)
                .unwrap()
                .kind,
            ProposedKind::Wait { duration_ms: 500 }
        );
        assert_eq!(
            proposal(r#"{"action":{"kind":"done","summary":"The lamp is on."}}"#)
                .unwrap()
                .kind,
            ProposedKind::Done {
                summary: "The lamp is on.".to_owned()
            }
        );
    }

    #[test]
    fn anything_that_is_not_one_action_in_the_agreed_shape_is_refused_by_name() {
        for (answer, expected) in [
            (r#"{"action":{}}"#, "names no kind"),
            (r#"{"action":{"kind":"fly"}}"#, "not an action kind"),
            (r#"{"rationale":"thinking"}"#, "names no action"),
            (r#"{"action":{"kind":"click","x":250}}"#, "names no y"),
            (
                r#"{"action":{"kind":"click","x":1001,"y":10}}"#,
                "out of range",
            ),
            (
                r#"{"action":{"kind":"click","x":1.5,"y":10}}"#,
                "not a whole number",
            ),
            (
                r#"{"action":{"kind":"click","x":10,"y":10,"button":"thumb"}}"#,
                "not a mouse button",
            ),
            (
                r#"{"action":{"kind":"key","key":"h","modifiers":["hyper"]}}"#,
                "not a modifier",
            ),
            (
                r#"{"action":{"kind":"click","x":-5,"y":10}}"#,
                "is negative",
            ),
            (r#"{"action":{"kind":"type","text":"  "}}"#, "is empty"),
            (
                r#"{"action":{"kind":"scroll","dx":0,"dy":0}}"#,
                "goes nowhere",
            ),
            (
                r#"{"action":{"kind":"wait","duration_ms":0}}"#,
                "waits nothing",
            ),
            (
                r#"{"action":{"kind":"click","x":10,"y":10},"expected_effect":{"colour_changed":true}}"#,
                "not an expected effect",
            ),
            (
                r#"{"action":{"kind":"click","x":10,"y":10},"expected_effect":{"window_changed":true,"focus_changed":"a"}}"#,
                "more than one",
            ),
            (
                r#"{"action":{"kind":"click","x":10,"y":10},"expected_effect":{"region_changed":{"x":0,"y":0}}}"#,
                "names no w",
            ),
        ] {
            let error = proposal(answer).unwrap_err();
            assert!(error.contains(expected), "{answer}: {error}");
        }
        assert!(serde_json::from_str::<Value>("[1,2]")
            .map(|value| proposal_from_json(&value, &frame(), "m", "p".into()).unwrap_err())
            .unwrap()
            .contains("not a JSON object"));
    }

    #[test]
    fn the_object_is_found_wherever_the_model_put_it() {
        assert_eq!(
            json_object("Sure! {\"a\":1} Hope that helps."),
            Some("{\"a\":1}")
        );
        assert_eq!(
            json_object("```json\n{\"a\":{\"b\":2}}\n```"),
            Some("{\"a\":{\"b\":2}}")
        );
        assert_eq!(json_object("```JSON {\"a\":1} ```"), Some("{\"a\":1}"));
        assert_eq!(json_object("no object here"), None);
        assert_eq!(json_object("} {"), None);
    }

    #[test]
    fn the_answer_is_read_whether_it_comes_as_text_or_as_parts() {
        let text: ChatResponse =
            serde_json::from_str(r#"{"choices":[{"message":{"content":"{\"a\":1}"}}]}"#).unwrap();
        assert_eq!(text.text().as_deref(), Some("{\"a\":1}"));
        let parts: ChatResponse = serde_json::from_str(
            r#"{"choices":[{"message":{"content":[{"type":"text","text":"{"},{"type":"text","text":"}"},{"type":"image","text":"x"}]}}]}"#,
        )
        .unwrap();
        assert_eq!(parts.text().as_deref(), Some("{}"));
        let empty: ChatResponse = serde_json::from_str("{}").unwrap();
        assert_eq!(empty.text(), None);
    }

    #[test]
    fn the_request_carries_the_task_what_happened_and_the_screenshot() {
        let picture = Picture {
            jpeg: vec![0xFF, 0xD8, 0xFF, 0xD9],
            width: 320,
            height: 200,
        };
        let frame = frame();
        let turn = Turn {
            task: "switch the lamp on",
            history: &[],
            frame: &frame,
            picture: &picture,
            age_ms: 12,
            delayed: true,
        };
        let Message::User { content } = user_message(&turn) else {
            unreachable!()
        };
        let [ContentPart::Text { text }, ContentPart::ImageUrl { image_url }] = content.as_slice()
        else {
            unreachable!()
        };
        assert!(text.starts_with("TASK: switch the lamp on\n\nWHAT HAPPENED SO FAR:\nNothing yet."));
        assert!(text.contains("SCREENSHOT: 320x200 pixels. It was captured 12 ms ago."));
        assert!(text.contains("late"));
        assert_eq!(image_url.url, "data:image/jpeg;base64,/9j/2Q==");

        let turn = Turn {
            history: &["You clicked the lamp: succeeded.".to_owned()],
            age_ms: 0,
            delayed: false,
            ..turn
        };
        let Message::User { content } = user_message(&turn) else {
            unreachable!()
        };
        let ContentPart::Text { text } = &content[0] else {
            unreachable!()
        };
        assert!(text.contains("\nYou clicked the lamp: succeeded."));
        assert!(!text.contains("Nothing yet"));
        assert!(!text.contains("ms ago"));

        let request = ChatRequest {
            model: "a-model".to_owned(),
            max_tokens: 512,
            messages: vec![
                Message::System {
                    content: SYSTEM_PROMPT.to_owned(),
                },
                user_message(&turn),
            ],
        };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["model"], "a-model");
        assert_eq!(json["max_tokens"], 512);
        assert_eq!(json["messages"][0]["role"], "system");
        assert_eq!(json["messages"][1]["role"], "user");
        assert_eq!(json["messages"][1]["content"][1]["type"], "image_url");
    }
}

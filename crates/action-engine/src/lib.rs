//! The action engine: validation, risk classification, binding and the state machine.
//!
//! This crate decides what a proposal *is*; when it *runs* is the core
//! runtime's business. Everything here is deterministic and synchronous except
//! the semantic probe, so that replay can reproduce every decision.

pub mod hash;
pub mod risk;
pub mod state_machine;
pub mod target;
pub mod validate;

pub use hash::{action_hash, dedupe_key};
pub use risk::{
    classify, is_permitted, Classification, ControlInfo, NoProbe, ProbeBudget, RiskPolicy,
    SemanticProbe, StaticProbe,
};
pub use skydive_protocol::{ActionFailure, ActionKind, ActionState, FailureCode};
pub use state_machine::{recovery_target, step, step_live, IllegalTransition, Transition, TABLE};
pub use target::{bind_kind, bind_target, pixel_position, target_pixel, TARGET_REGION_RADIUS_PX};
pub use validate::{basis_is_explicit, validate, KeyPolicy};

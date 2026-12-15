//! Shared vocabulary of the Skydive core.
//!
//! This crate holds what every other crate must agree on: identifiers, clocks,
//! the domain model of §9 of the design, the authoritative events of §10 and
//! the Protobuf wire types. It contains no behaviour beyond validation of its
//! own values, so that it stays cheap to depend on.

pub mod domain;
pub mod events;
pub mod ids;
pub mod pb;
pub mod time;

pub use domain::*;
pub use events::{ActorId, CoreEvent, EventEnvelope, Severity, SCHEMA_VERSION};
pub use ids::*;
pub use time::{BoottimeClock, Clock, VirtualClock};

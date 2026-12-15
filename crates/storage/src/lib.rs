//! SQLite event log, projections and crash recovery (design §10–§11).

pub mod store;
pub mod worker;

pub use skydive_protocol::{InputStateEntry, LogGap};
pub use store::{ProjectionChanges, RecoveryReport, Storage, StorageError};
pub use worker::{spawn, Backpressure, FaultInjector, StorageCmd, StorageHandle};

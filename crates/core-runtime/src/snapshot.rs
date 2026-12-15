//! A read-only view of core state for the UI, tests and the debug views (design §13.1).

use skydive_protocol::*;
use skydive_telemetry::{Counters, LatencySummary};
use std::collections::BTreeMap;

/// Health of the media pipeline as the core sees it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MediaHealthView {
    pub latest_frame_id: Option<FrameId>,
    pub latest_frame_captured_mono_ns: Option<u64>,
    pub frames_received: u64,
    pub frames_sent_to_model: u64,
}

/// Health of the model connection as the core sees it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelHealthView {
    pub connected: bool,
    pub capabilities: Option<ModelCapabilities>,
}

/// Latencies per metric.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PerformanceView {
    pub metrics: BTreeMap<&'static str, LatencySummary>,
}

/// The whole of what the UI is allowed to know.
#[derive(Debug, Clone, PartialEq)]
pub struct CoreSnapshot {
    pub session: Session,
    pub task: Option<Task>,
    pub gate: ControlGateSnapshot,
    pub actions: Vec<Action>,
    pub approvals: Vec<Approval>,
    pub open_ledger_entries: usize,
    pub media: MediaHealthView,
    pub model: ModelHealthView,
    pub performance: PerformanceView,
    pub counters: Counters,
    pub outbox_len: usize,
    pub storage_unavailable: bool,
    /// Writes handed to storage, and writes storage has answered.
    pub writes_sent: u64,
    pub writes_acknowledged: u64,
    /// A non-durable write is with storage and has not been answered yet.
    pub flush_in_flight: bool,
    /// Dispatch transactions storage has not answered yet.
    pub durable_pending: usize,
    /// Why storage last refused a write, for as long as it keeps refusing.
    pub storage_error: Option<String>,
    pub event_seq: EventSeq,
}

impl CoreSnapshot {
    pub fn action(&self, action_id: &ActionId) -> Option<&Action> {
        self.actions.iter().find(|a| &a.action_id == action_id)
    }

    /// Actions that are not in a terminal state.
    pub fn live_actions(&self) -> Vec<&Action> {
        self.actions
            .iter()
            .filter(|a| !a.state.is_terminal())
            .collect()
    }
}

//! The core actor: the single logical writer (design §4.1–§4.4, §7–§8).
//!
//! Everything that changes state passes through `handle`. The actor owns the
//! action map, the generation, the epoch, the ledger and the outbox; every
//! other component only sends it facts and receives orders.
//!
//! The `impl` blocks are split by concern: `control.rs` is what the user asks
//! for, `model.rs` what the model proposes, `media.rs` what the screen shows
//! and `dispatch.rs` what reaches the desktop. This file is the loop and the
//! persistence plumbing they all share.

mod control;
mod dispatch;
mod media;
mod model;

use crate::config::CoreConfig;
use crate::gate::ControlGate;
use crate::ingress::{
    CaptureRequest, CoreIn, ExecutorEvent, ExecutorOrder, FrameOut, Ingress, TimerEvent, UiRequest,
};
use crate::snapshot::{CoreSnapshot, MediaHealthView, ModelHealthView, PerformanceView};
use skydive_action::{IllegalTransition, SemanticProbe, Transition};
use skydive_desktop::CapturedFrame;
use skydive_media::scheduler::FrameScheduler;
use skydive_media::MailboxSender;
use skydive_protocol::*;
use skydive_storage::{Backpressure, ProjectionChanges, StorageError, StorageHandle};
use skydive_telemetry::{Metric, Telemetry};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, watch};

/// How long the core waits for the probe before treating its answer as absent (design §16.2).
pub(super) const PROBE_BUDGET: Duration = Duration::from_millis(50);
/// How long the actor waits for the executor to confirm that input state was
/// put back before it stops anyway. What is still open stays open for the next boot.
const SHUTDOWN_RESTORE_TIMEOUT_MS: u64 = 2_000;
/// Frames kept for binding proposals and for the before/after comparison.
const RECENT_FRAMES: usize = 8;
/// Frame identifiers the actor still accepts as a basis.
const FRAME_REGISTRY_CAP: usize = 256;

/// A dispatch-path write that has not been acknowledged yet.
struct PendingDurable {
    action_id: ActionId,
    permit: DispatchPermit,
    /// The dispatch's own events and rows.
    own_events: Vec<EventEnvelope>,
    own_changes: ProjectionChanges,
    /// Events and rows still waiting when the dispatch began. They travel in
    /// the same transaction, so a permit is never persisted ahead of what led to it.
    prefix_events: Vec<EventEnvelope>,
    prefix_changes: ProjectionChanges,
    audit_started_mono_ns: u64,
    /// Whether storage already has this transaction. It is handed over exactly once:
    /// a second copy could not commit, and its failure would read as the real answer.
    with_storage: bool,
    /// The user moved on while storage was busy: the permit must not be handed out.
    cancelled: bool,
}

struct PendingObservation {
    expected: Option<ExpectedEffect>,
    permit_issued_mono_ns: Option<u64>,
}

/// Whose input state an outstanding restore order covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreTarget {
    One(ActionId),
    All,
}

/// The task context the gateway forwards to the model when a task starts.
#[derive(Debug, Clone)]
pub struct TaskOut {
    pub task_id: TaskId,
    /// The task this one continues after a stop or a take-over, if any.
    pub supersedes_task_id: Option<TaskId>,
    pub generation: Generation,
    pub model_epoch: ModelEpoch,
    pub user_intent: String,
}

/// The wires and collaborators the actor is connected to.
pub struct CoreWires {
    pub config: CoreConfig,
    pub clock: Arc<dyn Clock>,
    pub gate: ControlGate,
    pub storage: StorageHandle,
    pub executor: mpsc::UnboundedSender<ExecutorOrder>,
    pub capture: mpsc::Sender<CaptureRequest>,
    pub frames_out: MailboxSender<FrameOut>,
    pub tasks_out: mpsc::UnboundedSender<TaskOut>,
    pub events_out: broadcast::Sender<Arc<EventEnvelope>>,
    pub probe: Arc<dyn SemanticProbe>,
    pub acks: mpsc::Sender<CoreIn>,
    pub telemetry: Arc<Telemetry>,
    pub running: watch::Sender<bool>,
}

/// Everything the actor needs besides its messages.
pub struct CoreActor {
    config: CoreConfig,
    clock: Arc<dyn Clock>,
    gate: ControlGate,
    storage: StorageHandle,
    executor: mpsc::UnboundedSender<ExecutorOrder>,
    capture: mpsc::Sender<CaptureRequest>,
    frames_out: MailboxSender<FrameOut>,
    tasks_out: mpsc::UnboundedSender<TaskOut>,
    events_out: broadcast::Sender<Arc<EventEnvelope>>,
    probe: Arc<dyn SemanticProbe>,
    acks: mpsc::Sender<CoreIn>,
    telemetry: Arc<Telemetry>,
    running: watch::Sender<bool>,

    session: Session,
    task: Option<Task>,
    actions: BTreeMap<ActionId, Action>,
    approvals: BTreeMap<ApprovalId, Approval>,
    dedupe: HashSet<String>,
    /// When each action's proposal arrived: the start of the proposal-to-dispatch latency.
    proposed_at: HashMap<ActionId, u64>,
    /// For actions a benchmark stimulus triggered: when that stimulus frame was captured.
    action_origin: HashMap<ActionId, u64>,
    ledger: Vec<InputStateEntry>,
    ledger_seq: u64,
    /// Restore orders the executor has not reported on yet, oldest first.
    restore_queue: VecDeque<RestoreTarget>,
    next_seq: u64,
    trace_id: TraceId,

    outbox: Vec<EventEnvelope>,
    outbox_changes: ProjectionChanges,
    flush_in_flight: Option<(u64, Vec<EventEnvelope>, ProjectionChanges)>,
    durable_pending: BTreeMap<u64, PendingDurable>,
    write_tag: u64,
    writes_sent: u64,
    writes_acknowledged: u64,
    storage_unavailable: bool,
    storage_error: Option<String>,
    storage_retry_armed: bool,

    observations: HashMap<ActionId, PendingObservation>,
    /// Actions with an inferred basis, waiting for a fresh frame to re-verify their target.
    awaiting_pre_frame: HashSet<ActionId>,
    /// For each frame still usable as a basis: when it was captured and on which model epoch.
    frame_registry: BTreeMap<FrameId, (u64, ModelEpoch)>,
    recent_frames: VecDeque<CapturedFrame>,
    latest_frame: Option<FrameMeta>,
    frames_received: u64,
    frames_sent: u64,
    /// What the model has been shown, and whether the next frame is worth its attention.
    scheduler: FrameScheduler,

    model_connected: bool,
    model_capabilities: Option<ModelCapabilities>,
    model_connection: Option<ConnectionIdentity>,
    /// The one action between its permit and the end of its observation.
    in_flight: Option<ActionId>,
    ready_queue: VecDeque<ActionId>,
    shutdown: bool,
    shutdown_pending: bool,
    round: u64,
}

impl CoreActor {
    pub fn new(
        wires: CoreWires,
        session: Session,
        recovered_ledger: Vec<InputStateEntry>,
        next_seq: u64,
    ) -> Self {
        let ledger_seq = recovered_ledger
            .iter()
            .map(|entry| entry.entry_seq)
            .max()
            .unwrap_or(0);
        Self {
            scheduler: FrameScheduler::new(wires.config.max_model_fps),
            config: wires.config,
            clock: wires.clock,
            gate: wires.gate,
            storage: wires.storage,
            executor: wires.executor,
            capture: wires.capture,
            frames_out: wires.frames_out,
            tasks_out: wires.tasks_out,
            events_out: wires.events_out,
            probe: wires.probe,
            acks: wires.acks,
            telemetry: wires.telemetry,
            running: wires.running,
            session,
            task: None,
            actions: BTreeMap::new(),
            approvals: BTreeMap::new(),
            dedupe: HashSet::new(),
            proposed_at: HashMap::new(),
            action_origin: HashMap::new(),
            ledger: recovered_ledger,
            ledger_seq,
            restore_queue: VecDeque::new(),
            next_seq,
            trace_id: TraceId::new(),
            outbox: Vec::new(),
            outbox_changes: ProjectionChanges::default(),
            flush_in_flight: None,
            durable_pending: BTreeMap::new(),
            write_tag: 0,
            writes_sent: 0,
            writes_acknowledged: 0,
            storage_unavailable: false,
            storage_error: None,
            storage_retry_armed: false,
            observations: HashMap::new(),
            awaiting_pre_frame: HashSet::new(),
            frame_registry: BTreeMap::new(),
            recent_frames: VecDeque::new(),
            latest_frame: None,
            frames_received: 0,
            frames_sent: 0,
            model_connected: false,
            model_capabilities: None,
            model_connection: None,
            in_flight: None,
            ready_queue: VecDeque::new(),
            shutdown: false,
            shutdown_pending: false,
            round: 0,
        }
    }

    // -----------------------------------------------------------------------
    // Loop
    // -----------------------------------------------------------------------

    pub async fn run(mut self, mut ingress: Ingress) {
        self.emit(CoreEvent::SessionStarted {
            boot_id: self.session.boot_id.clone(),
        });
        self.session.lifecycle = SessionLifecycle::Ready;
        self.push_session();
        // Input state a crash left behind is put back before any gate opens (design §11.6).
        if self
            .ledger
            .iter()
            .any(skydive_protocol::InputStateEntry::is_open)
        {
            let count = self.ledger.iter().filter(|entry| entry.is_open()).count();
            tracing::info!(count, "putting back input state left behind by a crash");
            self.restore_all();
        }
        self.flush();
        while !self.shutdown {
            let Some(input) = ingress.next(self.round).await else {
                break;
            };
            self.round += 1;
            self.handle(input).await;
            self.after_round();
        }
        self.finish().await;
    }

    async fn handle(&mut self, input: CoreIn) {
        if self.shutdown_pending {
            // Only what is needed to stop cleanly still reaches the actor.
            match input {
                CoreIn::Executor(event) => {
                    let restored = matches!(event, ExecutorEvent::Restored { .. });
                    self.on_executor(event);
                    if restored {
                        self.shutdown = true;
                    }
                }
                CoreIn::StorageAck { tag, result } => self.on_storage_ack(tag, result),
                CoreIn::Ui(UiRequest::Snapshot { reply }) => {
                    let _ = reply.send(self.snapshot());
                }
                CoreIn::Timer(TimerEvent::ShutdownTimeout) => {
                    tracing::warn!("the executor did not confirm the restore; stopping anyway");
                    self.shutdown = true;
                }
                CoreIn::Timer(_) | CoreIn::Control(_) | CoreIn::Model(_) | CoreIn::Media(_) => {}
            }
            self.maybe_finish_shutdown();
            return;
        }
        match input {
            CoreIn::Control(command) => self.on_control(command),
            CoreIn::StorageAck { tag, result } => self.on_storage_ack(tag, result),
            CoreIn::Executor(event) => self.on_executor(event),
            CoreIn::Model(event) => self.on_model(event).await,
            CoreIn::Media(event) => self.on_media(event),
            CoreIn::Timer(timer) => self.on_timer(timer),
            CoreIn::Ui(UiRequest::Snapshot { reply }) => {
                let _ = reply.send(self.snapshot());
            }
        }
    }

    fn after_round(&mut self) {
        if self.shutdown {
            return;
        }
        if !self.shutdown_pending {
            self.maybe_dispatch_next();
        }
        self.flush();
        self.maybe_finish_shutdown();
    }

    /// The session ends once the restore is confirmed and storage has answered
    /// everything it was asked. A dispatch transaction that is still unanswered
    /// is exactly what the next boot must not have to guess about.
    fn maybe_finish_shutdown(&mut self) {
        if !self.shutdown_pending
            || self.shutdown
            || !self.restore_queue.is_empty()
            || !self.durable_pending.is_empty()
            || self.flush_in_flight.is_some()
        {
            return;
        }
        self.shutdown = true;
    }

    // -----------------------------------------------------------------------
    // Time and events
    // -----------------------------------------------------------------------

    pub(super) fn now(&self) -> u64 {
        self.clock.now_mono_ns()
    }

    pub(super) fn ms(ms: u64) -> u64 {
        ms.saturating_mul(1_000_000)
    }

    fn envelope(&mut self, payload: CoreEvent) -> EventEnvelope {
        let event_seq = EventSeq(self.next_seq);
        self.next_seq += 1;
        EventEnvelope {
            event_id: EventId::new(),
            event_seq,
            session_id: self.session.session_id,
            task_id: self.task.as_ref().map(|t| t.task_id),
            generation: Some(self.session.generation),
            model_epoch: Some(self.session.model_epoch),
            monotonic_ns: self.now(),
            wall_time_ns: self.clock.now_wall_ns(),
            trace_id: self.trace_id,
            causation_id: None,
            correlation_id: None,
            actor: ActorId::Core,
            schema_version: SCHEMA_VERSION,
            payload,
        }
    }

    fn publish(&self, event: &EventEnvelope) {
        let _ = self.events_out.send(Arc::new(event.clone()));
    }

    /// Appends an event to the outbox: published now, persisted with the next flush.
    pub(super) fn emit(&mut self, payload: CoreEvent) {
        let event = self.envelope(payload);
        self.publish(&event);
        self.outbox.push(event);
    }

    /// Appends an event to a transaction sink. It is published when the sink is committed.
    pub(super) fn emit_into(&mut self, sink: &mut Vec<EventEnvelope>, payload: CoreEvent) {
        sink.push(self.envelope(payload));
    }

    /// Publishes a sink's events and hands them to the outbox, in order.
    pub(super) fn commit(&mut self, sink: Vec<EventEnvelope>) {
        for event in &sink {
            self.publish(event);
        }
        self.outbox.extend(sink);
    }

    pub(super) fn push_session(&mut self) {
        self.outbox_changes.session = Some(self.session.clone());
    }

    pub(super) fn push_task(&mut self) {
        if let Some(task) = &self.task {
            self.outbox_changes.tasks.push(task.clone());
        }
    }

    pub(super) fn schedule(&self, timer: TimerEvent, at_mono_ns: u64) {
        let delay = Duration::from_nanos(at_mono_ns.saturating_sub(self.now()));
        let tx = self.acks.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = tx.send(CoreIn::Timer(timer)).await;
        });
    }

    pub(super) fn schedule_ms(&self, timer: TimerEvent, ms: u64) {
        self.schedule(timer, self.now().saturating_add(Self::ms(ms)));
    }

    pub(super) fn request_capture(&self, cause: CaptureCause, for_action: Option<ActionId>) {
        let _ = self.capture.try_send(CaptureRequest { cause, for_action });
    }

    /// Moves an action along the state machine and records the step.
    pub(super) fn transition(
        &mut self,
        action_id: ActionId,
        transition: Transition,
        sink: &mut Vec<EventEnvelope>,
    ) -> Result<ActionState, IllegalTransition> {
        let from = self
            .actions
            .get(&action_id)
            .ok_or(IllegalTransition {
                from: ActionState::Unknown,
                transition,
            })?
            .state;
        let to = skydive_action::step_live(from, transition)?;
        self.emit_into(
            sink,
            CoreEvent::ActionStateChanged {
                action_id,
                from,
                to,
            },
        );
        let now = self.now();
        if let Some(action) = self.actions.get_mut(&action_id) {
            action.state = to;
            action.updated_mono_ns = now;
        }
        Ok(to)
    }

    pub(super) fn fail(&mut self, action_id: ActionId, failure: ActionFailure) {
        let now = self.now();
        if let Some(action) = self.actions.get_mut(&action_id) {
            action.failure = Some(failure);
            action.updated_mono_ns = now;
        }
    }

    /// Records the current action for the projections.
    pub(super) fn push_action(&mut self, action_id: ActionId) {
        if let Some(action) = self.actions.get(&action_id) {
            self.outbox_changes.actions.push(action.clone());
        }
    }

    pub(super) fn set_task_state(&mut self, state: TaskState) {
        let now = self.now();
        let Some(task) = self.task.as_mut() else {
            return;
        };
        // A parked task stays parked: only the user moves it, with a resume or a new task.
        let parked = matches!(
            task.state,
            TaskState::PausedByUser | TaskState::BlockedBySafety
        );
        if task.state == state || task.state.is_terminal() || parked {
            return;
        }
        task.state = state;
        task.updated_mono_ns = now;
        let task_id = task.task_id;
        self.emit(CoreEvent::TaskStateChanged { task_id, state });
        self.push_task();
    }

    /// Ends the task with typed evidence of why its last action counts as success.
    pub(super) fn complete_task(
        &mut self,
        evidence: SuccessEvidence,
        sink: &mut Vec<EventEnvelope>,
    ) {
        let now = self.now();
        let Some(task) = self.task.as_mut() else {
            return;
        };
        task.state = TaskState::Completed;
        task.completion = Some(evidence);
        task.updated_mono_ns = now;
        let task_id = task.task_id;
        self.push_task();
        self.emit_into(
            sink,
            CoreEvent::TaskStateChanged {
                task_id,
                state: TaskState::Completed,
            },
        );
    }

    // -----------------------------------------------------------------------
    // Persistence plumbing (design §10, §11)
    // -----------------------------------------------------------------------

    pub(super) fn flush(&mut self) {
        // After a failure the retry timer decides when storage is asked again.
        // Retrying on every callback would spin the actor and starve everything else.
        if self.storage_retry_armed
            || !self.durable_pending.is_empty()
            || self.flush_in_flight.is_some()
            || self.outbox.is_empty()
        {
            return;
        }
        self.enforce_outbox_cap();
        let events = std::mem::take(&mut self.outbox);
        let changes = std::mem::take(&mut self.outbox_changes);
        self.write_tag += 1;
        let tag = self.write_tag;
        let acks = self.acks.clone();
        let attempt = self.storage.try_write(
            events.clone(),
            changes.clone(),
            false,
            move |result| async move {
                let _ = acks.send(CoreIn::StorageAck { tag, result }).await;
            },
        );
        if let Ok(()) = attempt {
            self.storage_retry_armed = false;
            self.writes_sent += 1;
            self.flush_in_flight = Some((tag, events, changes));
        } else {
            self.outbox = events;
            self.outbox_changes = changes;
            self.arm_storage_retry();
        }
    }

    /// I12: authoritative events are never dropped silently. If the outbox
    /// outgrows its cap while storage is unavailable, the loss becomes a gap
    /// and the core stops itself, because it can no longer prove what it did.
    fn enforce_outbox_cap(&mut self) {
        if self.outbox.len() < self.config.outbox_cap {
            return;
        }
        let dropped: Vec<EventEnvelope> = self.outbox.drain(..self.outbox.len() / 2).collect();
        let (Some(first), Some(last)) = (dropped.first(), dropped.last()) else {
            return;
        };
        let from_seq = first.event_seq.0;
        let to_seq = last.event_seq.0;
        self.session.replay_complete = false;
        self.outbox_changes.gaps.push(LogGap {
            session_id: self.session.session_id,
            from_seq,
            to_seq,
            cause: "storage_unavailable".to_owned(),
        });
        self.degrade(DegradedMode::SafeStopped);
        self.emit(CoreEvent::EventLogGap {
            from_seq,
            to_seq,
            cause: "storage_unavailable".to_owned(),
        });
        tracing::error!(
            from_seq,
            to_seq,
            "authoritative events were lost; the session is no longer fully replayable"
        );
    }

    /// A degraded mode that is not `Normal` closes the gate. Reopening it is
    /// always an explicit act (`resume_accepting`), never a side effect.
    pub(super) fn degrade(&mut self, mode: DegradedMode) {
        self.session.degraded_mode = mode;
        if mode != DegradedMode::Normal {
            self.gate.close();
        }
        self.push_session();
    }

    pub(super) fn arm_storage_retry(&mut self) {
        if !self.storage_retry_armed {
            self.storage_retry_armed = true;
            self.schedule_ms(TimerEvent::StorageRetry, self.config.storage_retry_ms);
        }
    }

    fn storage_failed(&mut self, error: &StorageError) {
        self.storage_unavailable = true;
        self.storage_error = Some(error.to_string());
        self.degrade(DegradedMode::ObserveOnly);
        self.arm_storage_retry();
    }

    /// Storage took a write again. A session that was read-only only because of
    /// storage starts accepting proposals again; one the user paused stays paused.
    fn storage_recovered(&mut self) {
        self.storage_unavailable = false;
        self.storage_error = None;
        if self.session.degraded_mode == DegradedMode::ObserveOnly {
            self.session.degraded_mode = DegradedMode::Normal;
            self.push_session();
            if self.session.lifecycle == SessionLifecycle::Running {
                self.gate.open();
            }
        }
    }

    /// Hands a dispatch transaction to storage, unless it has been handed over already.
    pub(super) fn send_durable(&mut self, tag: u64) -> Result<(), Backpressure> {
        if self
            .durable_pending
            .get(&tag)
            .is_none_or(|pending| pending.with_storage)
        {
            return Ok(());
        }
        let Some(pending) = self.durable_pending.get(&tag) else {
            return Ok(());
        };
        let mut events = pending.prefix_events.clone();
        events.extend(pending.own_events.iter().cloned());
        let mut changes = pending.prefix_changes.clone();
        changes.merge(pending.own_changes.clone());
        let acks = self.acks.clone();
        self.writes_sent += 1;
        let handed = self
            .storage
            .try_write(events, changes, true, move |result| async move {
                let _ = acks.send(CoreIn::StorageAck { tag, result }).await;
            });
        if handed.is_ok() {
            self.durable_pending
                .get_mut(&tag)
                .expect("the transaction is still pending")
                .with_storage = true;
        }
        handed
    }

    fn on_storage_ack(&mut self, tag: u64, result: Result<(), StorageError>) {
        self.writes_acknowledged += 1;
        tracing::debug!(tag, ok = result.is_ok(), "storage answered");
        if let Some(pending) = self.durable_pending.remove(&tag) {
            self.on_durable_ack(pending, result);
            self.after_storage_change();
            return;
        }
        // a non-durable flush came back. An answer for anything else leaves the
        // flush where it is: its own events are still with storage.
        if self
            .flush_in_flight
            .as_ref()
            .is_some_and(|(in_flight, _, _)| *in_flight == tag)
        {
            if let Some((_, events, changes)) = self.flush_in_flight.take() {
                match result {
                    Ok(()) => self.storage_recovered(),
                    Err(error) => {
                        self.outbox.splice(0..0, events);
                        self.outbox_changes.merge(changes);
                        tracing::error!(%error, "authoritative events could not be persisted; retrying");
                        self.storage_failed(&error);
                    }
                }
            }
        }
        self.after_storage_change();
    }

    /// The answer to the pre-dispatch transaction (design §11.3, I8).
    fn on_durable_ack(&mut self, pending: PendingDurable, result: Result<(), StorageError>) {
        let action_id = pending.action_id;
        match result {
            Ok(()) => {
                // the transaction is durable. Its own events were held until now,
                // because until now they might have been withdrawn; what came
                // before it was published when it happened, and is not again
                for event in &pending.own_events {
                    self.publish(event);
                }
                self.telemetry
                    .record_ns(Metric::Audit, pending.audit_started_mono_ns, self.now());
                let still_valid = !pending.cancelled
                    && self.session.degraded_mode == DegradedMode::Normal
                    && self.actions.get(&action_id).is_some_and(|a| {
                        a.state == ActionState::Dispatching
                            && a.context.generation == self.gate.generation()
                    });
                if still_valid && self.gate.is_accepting() {
                    // the permit leaves the core only now that the audit record is durable
                    if let Some(action) = self.actions.get(&action_id) {
                        let plan = skydive_desktop::plan(&action.kind);
                        let _ = self.executor.send(ExecutorOrder::Dispatch {
                            permit: pending.permit,
                            plan,
                        });
                        self.in_flight = Some(action_id);
                        self.set_task_state(TaskState::Executing);
                    }
                } else {
                    // the user moved on while storage was busy: the permit never left the core
                    let mut sink = Vec::new();
                    if self
                        .transition(action_id, Transition::Cancel, &mut sink)
                        .is_ok()
                    {
                        self.fail(action_id, ActionFailure::new(FailureCode::GenerationStale));
                        self.push_action(action_id);
                        self.close_ledger_of(action_id, &mut sink);
                    }
                    self.commit(sink);
                }
            }
            Err(error) => {
                // The transaction never reached the log, so the permit never left the
                // core. The events did happen, though: it was issued in memory and is
                // withdrawn now. They stay in the log, so the log keeps no hole.
                self.outbox.splice(0..0, pending.prefix_events);
                self.outbox_changes.merge(pending.prefix_changes);
                for event in &pending.own_events {
                    self.publish(event);
                }
                self.outbox.extend(pending.own_events.iter().cloned());
                self.storage_failed(&error);
                let mut sink = Vec::new();
                // nothing reached the OS, so nothing is held
                self.close_ledger_of(action_id, &mut sink);
                if self
                    .transition(action_id, Transition::Fail, &mut sink)
                    .is_ok()
                {
                    self.fail(
                        action_id,
                        ActionFailure::with_detail(
                            FailureCode::StorageUnavailable,
                            error.to_string(),
                        ),
                    );
                    self.push_action(action_id);
                    tracing::error!(%error, action = %action_id, "the pre-dispatch audit record could not be persisted; the action failed closed");
                }
                self.emit_into(
                    &mut sink,
                    CoreEvent::ErrorRaised {
                        code: "storage_unavailable".to_owned(),
                        severity: Severity::Error,
                    },
                );
                self.commit(sink);
                self.observations.remove(&action_id);
                self.set_task_state(TaskState::Observing);
            }
        }
    }

    fn after_storage_change(&mut self) {
        // the oldest dispatch transaction that has not reached storage yet goes first
        if self.storage_retry_armed {
            return;
        }
        let tags: Vec<u64> = self.durable_pending.keys().copied().collect();
        for tag in tags {
            if self.send_durable(tag).is_err() {
                self.arm_storage_retry();
                break;
            }
        }
        self.flush();
    }

    /// Closes the ledger entries of an action: the state they described is back to what it was.
    pub(super) fn close_ledger_of(&mut self, action_id: ActionId, sink: &mut Vec<EventEnvelope>) {
        let now = self.now();
        let mut settled = Vec::new();
        for entry in &mut self.ledger {
            if entry.action_id == action_id && entry.restored_mono_ns.is_none() {
                entry.restored_mono_ns = Some(now);
                settled.push(entry.clone());
            }
        }
        for entry in &settled {
            self.emit_into(
                sink,
                CoreEvent::InputStateRestored {
                    action_id,
                    entry: entry.kind.clone(),
                },
            );
        }
        self.outbox_changes.ledger_restored.extend(settled);
    }

    /// Orders the executor to put back everything that is still held. Returns
    /// whether there was something to restore and someone to restore it.
    pub(super) fn restore_all(&mut self) -> bool {
        let open: Vec<InputStateEntry> = self
            .ledger
            .iter()
            .filter(|entry| entry.is_open())
            .cloned()
            .collect();
        if open.is_empty() {
            return false;
        }
        if self
            .executor
            .send(ExecutorOrder::Restore { entries: open })
            .is_err()
        {
            tracing::warn!(
                "no executor to put back held input state; it stays open for the next boot"
            );
            return false;
        }
        self.restore_queue.push_back(RestoreTarget::All);
        true
    }

    async fn finish(&mut self) {
        self.session.lifecycle = SessionLifecycle::Stopped;
        self.push_session();
        self.emit(CoreEvent::SessionStopped);
        let _ = self.running.send(false);
        // Writes storage was handed but has not answered may or may not have
        // committed. Their events are written once more and a row that exists is
        // left alone, so the log is complete either way.
        let mut owed: Vec<EventEnvelope> = Vec::new();
        if let Some((_, events, changes)) = self.flush_in_flight.take() {
            owed.extend(events);
            self.outbox_changes.merge(changes);
        }
        for (_, pending) in std::mem::take(&mut self.durable_pending) {
            owed.extend(pending.prefix_events);
            owed.extend(pending.own_events);
            self.outbox_changes.merge(pending.prefix_changes);
            self.outbox_changes.merge(pending.own_changes);
        }
        if !owed.is_empty() {
            self.outbox.splice(0..0, owed);
            self.outbox.sort_by_key(|event| event.event_seq);
        }
        let events = std::mem::take(&mut self.outbox);
        let changes = std::mem::take(&mut self.outbox_changes);
        if let Err(error) = self.storage.write_idempotent(events, changes).await {
            tracing::error!(%error, "the final write could not be made durable");
        }
    }

    // -----------------------------------------------------------------------
    // Snapshot
    // -----------------------------------------------------------------------

    fn snapshot(&self) -> CoreSnapshot {
        let mut metrics = BTreeMap::new();
        for metric in Metric::ALL {
            metrics.insert(metric.name(), self.telemetry.summary(*metric));
        }
        CoreSnapshot {
            session: self.session.clone(),
            task: self.task.clone(),
            gate: self.gate.snapshot(),
            actions: self.actions.values().cloned().collect(),
            approvals: self.approvals.values().cloned().collect(),
            open_ledger_entries: self.ledger.iter().filter(|entry| entry.is_open()).count(),
            media: MediaHealthView {
                latest_frame_id: self.latest_frame.as_ref().map(|f| f.frame_id),
                latest_frame_captured_mono_ns: self
                    .latest_frame
                    .as_ref()
                    .map(|f| f.captured_mono_ns),
                frames_received: self.frames_received,
                frames_sent_to_model: self.frames_sent,
            },
            model: ModelHealthView {
                connected: self.model_connected,
                capabilities: self.model_capabilities.clone(),
            },
            performance: PerformanceView { metrics },
            counters: self.telemetry.counters(),
            outbox_len: self.outbox.len(),
            storage_unavailable: self.storage_unavailable,
            writes_sent: self.writes_sent,
            writes_acknowledged: self.writes_acknowledged,
            flush_in_flight: self.flush_in_flight.is_some(),
            durable_pending: self.durable_pending.len(),
            storage_error: self.storage_error.clone(),
            event_seq: EventSeq(self.next_seq.saturating_sub(1)),
        }
    }
}

/// Asks the core for its current state without touching it.
pub async fn snapshot_of(ingress: &crate::ingress::IngressHandle) -> CoreSnapshot {
    let (reply, rx) = tokio::sync::oneshot::channel();
    let _ = ingress.ui().send(UiRequest::Snapshot { reply }).await;
    rx.await.expect("the core answers snapshot requests")
}

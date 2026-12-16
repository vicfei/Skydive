//! The single-writer core: permits, the control gate, the executor and the
//! actor that decides everything (design §4).
//!
//! [`Core`] wires the actor to its storage thread, capture driver and executor.
//! [`CoreHandle`] is the only way anything outside talks to it: a handful of
//! commands, the model and media inlets, and read-only views.

pub mod actor;
pub mod capture;
pub mod config;
pub mod executor;
pub mod gate;
pub mod ingress;
pub mod snapshot;

pub use actor::{snapshot_of, TaskOut};
pub use config::CoreConfig;
pub use executor::{CrashPoint, ExecutorConfig};
pub use gate::{ControlGate, GateRefusal};
pub use ingress::{ControlCommand, ExecutorOrder, FrameOut, IngressHandle, MediaEvent, ModelEvent};
pub use snapshot::{CoreSnapshot, MediaHealthView, ModelHealthView, PerformanceView};

use actor::{CoreActor, CoreWires};
use ingress::{CaptureRequest, Ingress};
use skydive_action::{NoProbe, SemanticProbe};
use skydive_desktop::{DesktopBackend, VirtualDesktop};
use skydive_media::{mailbox, MailboxReceiver};
use skydive_protocol::*;
use skydive_storage::{RecoveryReport, Storage, StorageError, StorageHandle};
use skydive_telemetry::Telemetry;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc, watch};

/// The screen identity a session has before its first frame.
const UNBOUND_SCREEN: &str = "unbound";
/// How far a live subscriber may lag behind the event stream before it misses events.
const EVENT_BUFFER: usize = 4_096;
/// How many explicit capture requests may wait at once.
const CAPTURE_QUEUE: usize = 64;

/// Where a core keeps its event log.
#[derive(Debug, Clone)]
pub enum StorageChoice {
    /// A database that lives and dies with the process: tests and dry runs.
    Memory,
    /// A database file. Surviving a crash and being replayed is the point.
    File(PathBuf),
}

/// What a core is built from. The defaults need no desktop at all: an in-memory
/// database and the virtual desktop, so the whole control loop can run anywhere.
#[derive(Clone)]
pub struct Core {
    clock: Arc<dyn Clock>,
    storage: StorageChoice,
    config: CoreConfig,
    executor_config: ExecutorConfig,
    desktop: Option<Arc<dyn DesktopBackend>>,
    probe: Arc<dyn SemanticProbe>,
}

impl Core {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            storage: StorageChoice::Memory,
            config: CoreConfig::default(),
            executor_config: ExecutorConfig::default(),
            desktop: None,
            probe: Arc::new(NoProbe),
        }
    }

    pub fn config(self, config: CoreConfig) -> Self {
        Self { config, ..self }
    }

    /// A test seam: makes the executor end at a chosen point, the way a crash would.
    pub fn executor_config(self, executor_config: ExecutorConfig) -> Self {
        Self {
            executor_config,
            ..self
        }
    }

    pub fn desktop(self, desktop: Arc<dyn DesktopBackend>) -> Self {
        Self {
            desktop: Some(desktop),
            ..self
        }
    }

    pub fn probe(self, probe: Arc<dyn SemanticProbe>) -> Self {
        Self { probe, ..self }
    }

    pub fn storage(self, storage: StorageChoice) -> Self {
        Self { storage, ..self }
    }

    /// Runs recovery, starts every component, and returns once the actor is running.
    /// Call it from inside a Tokio runtime: the components are spawned onto it.
    pub fn start(self) -> Result<CoreHandle, StorageError> {
        let Core {
            clock,
            storage,
            config,
            executor_config,
            desktop,
            probe,
        } = self;
        let storage = match storage {
            StorageChoice::Memory => Storage::open_in_memory()?,
            StorageChoice::File(path) => Storage::open(&path)?,
        };
        let session_id = SessionId::new();
        let boot_id = clock.boot_id().to_owned();
        // Recovery runs before anything else, so no gate ever opens on a stale projection.
        let (storage, recovery, storage_thread) =
            skydive_storage::spawn(storage, &boot_id, clock.now_mono_ns(), clock.now_wall_ns())?;
        let desktop: Arc<dyn DesktopBackend> =
            desktop.unwrap_or_else(|| Arc::new(VirtualDesktop::new(session_id, clock.clone())));
        let gate = ControlGate::new(session_id);
        let session = Session {
            session_id,
            boot_id,
            started_wall_ns: clock.now_wall_ns(),
            started_mono_ns: clock.now_mono_ns(),
            current_task_id: None,
            generation: Generation(0),
            model_epoch: ModelEpoch(0),
            screen_config_id: UNBOUND_SCREEN.to_owned(),
            lifecycle: SessionLifecycle::Starting,
            // closed until a task starts: nothing is accepted before the user asks for something
            degraded_mode: DegradedMode::SafeStopped,
            policy_version: config.policy_version.clone(),
            replay_complete: recovery.log_gaps.is_empty(),
            log_may_be_truncated: recovery.cross_boot,
        };
        let telemetry = Arc::new(Telemetry::new());
        let (ingress, ingress_handle, executor_events) = Ingress::new();
        let (capture, capture_requests) = mpsc::channel(CAPTURE_QUEUE);
        let (frames_out, frames) = mailbox(config.model_frame_queue, telemetry.clone());
        let (tasks_out, tasks) = mpsc::unbounded_channel::<TaskOut>();
        let (events_out, _) = broadcast::channel(EVENT_BUFFER);
        let (running, running_signals) = watch::channel(false);
        let (orders, order_queue) = mpsc::unbounded_channel::<ExecutorOrder>();

        let helpers = vec![
            tokio::spawn(executor::run(
                order_queue,
                gate.clone(),
                desktop.clone(),
                clock.clone(),
                executor_events,
                executor_config,
            )),
            tokio::spawn(capture::run(
                capture_requests,
                desktop.clone(),
                config.capture_fps,
                running_signals,
                ingress_handle.media().clone(),
                telemetry.clone(),
            )),
        ];

        let next_seq = recovery.last_event_seq.saturating_add(1);
        let actor = CoreActor::new(
            CoreWires {
                config,
                clock: clock.clone(),
                gate: gate.clone(),
                storage: storage.clone(),
                executor: orders,
                capture: capture.clone(),
                frames_out,
                tasks_out,
                events_out: events_out.clone(),
                probe,
                acks: ingress_handle.storage_ack().clone(),
                telemetry: telemetry.clone(),
                running,
            },
            session,
            recovery.open_ledger.clone(),
            next_seq,
        );
        let (stopped, stopped_signal) = watch::channel(false);
        let actor = tokio::spawn({
            let signal = StopSignal(stopped);
            async move {
                // held until the actor is done, however it is done
                let _signal = signal;
                actor.run(ingress).await;
            }
        });

        Ok(CoreHandle {
            ingress: ingress_handle,
            stopped: stopped_signal,
            stimulus: capture,
            gate,
            storage,
            session_id,
            events: events_out,
            telemetry,
            recovery: Arc::new(recovery),
            frames: Arc::new(Mutex::new(Some(frames))),
            tasks: Arc::new(Mutex::new(Some(tasks))),
            actor: Arc::new(Mutex::new(Some(actor))),
            storage_thread: Arc::new(Mutex::new(Some(storage_thread))),
            helpers: Arc::new(Mutex::new(helpers)),
        })
    }
}

/// Says the core stopped when it is dropped, which is when the actor's task
/// ends, whether it returned or was aborted.
struct StopSignal(watch::Sender<bool>);

impl Drop for StopSignal {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

/// The one handle to a running core. Clone it freely; it holds no state of its own.
#[derive(Clone)]
pub struct CoreHandle {
    ingress: IngressHandle,
    stimulus: mpsc::Sender<CaptureRequest>,
    gate: ControlGate,
    storage: StorageHandle,
    session_id: SessionId,
    events: broadcast::Sender<Arc<EventEnvelope>>,
    stopped: watch::Receiver<bool>,
    telemetry: Arc<Telemetry>,
    recovery: Arc<RecoveryReport>,
    frames: Arc<Mutex<Option<MailboxReceiver<FrameOut>>>>,
    tasks: Arc<Mutex<Option<mpsc::UnboundedReceiver<TaskOut>>>>,
    actor: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    storage_thread: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
    /// The executor and the capture driver, so that a simulated crash can end them too.
    helpers: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl CoreHandle {
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// Returns once the core has stopped, however it stopped: at the end of a
    /// clean shutdown, or the way a crash ends it. What serves on the core's
    /// behalf ends its sockets then, and nothing has to watch it.
    pub async fn stopped(&self) {
        let mut stopped = self.stopped.clone();
        let _ = stopped.wait_for(|stopped| *stopped).await;
    }

    /// What recovery found when this core started.
    pub fn recovery(&self) -> &RecoveryReport {
        &self.recovery
    }

    pub fn gate(&self) -> &ControlGate {
        &self.gate
    }

    pub fn telemetry(&self) -> &Arc<Telemetry> {
        &self.telemetry
    }

    /// The fault injector of the storage thread. Inactive in production.
    pub fn faults(&self) -> &Arc<skydive_storage::FaultInjector> {
        &self.storage.faults
    }

    pub fn storage(&self) -> &StorageHandle {
        &self.storage
    }

    /// The inlet for everything the model side reports.
    pub fn model(&self) -> &mpsc::Sender<ModelEvent> {
        self.ingress.model()
    }

    /// The inlet for media facts.
    pub fn media(&self) -> &mpsc::Sender<MediaEvent> {
        self.ingress.media()
    }

    /// The frames on their way to the model. Taken once, by the gateway.
    pub fn take_frames(&self) -> Option<MailboxReceiver<FrameOut>> {
        self.frames.lock().expect("frame receiver lock").take()
    }

    /// The stream of task starts the model has to be told about. Taken once, by the gateway.
    pub fn take_tasks(&self) -> Option<mpsc::UnboundedReceiver<TaskOut>> {
        self.tasks.lock().expect("task receiver lock").take()
    }

    /// Live events, for the UI and for watching a run. The authoritative record
    /// is the log ([`CoreHandle::events_from_log`]).
    pub fn subscribe_events(&self) -> broadcast::Receiver<Arc<EventEnvelope>> {
        self.events.subscribe()
    }

    /// The authoritative event log, from `from_seq` on, in order.
    pub async fn events_from_log(&self, from_seq: u64) -> Vec<EventEnvelope> {
        self.storage.events_from(from_seq).await.unwrap_or_default()
    }

    pub async fn snapshot(&self) -> CoreSnapshot {
        snapshot_of(&self.ingress).await
    }

    /// Returns once everything the core had decided before the call is persisted.
    pub async fn settled(&self) {
        loop {
            // The actor answers the snapshot itself, so every earlier decision has
            // been made. Events may still be waiting behind an earlier write, so
            // the storage thread is asked to answer a read, which it does only
            // after every write it was handed; then the core is asked again.
            let snapshot = self.snapshot().await;
            let waiting = snapshot.outbox_len
                + snapshot.durable_pending
                + usize::from(snapshot.flush_in_flight);
            let _ = self.storage.events_from(u64::MAX).await;
            if waiting == 0 || snapshot.storage_error.is_some() {
                return;
            }
            tokio::task::yield_now().await;
        }
    }

    pub async fn start_task(&self, text: impl Into<String>) {
        let _ = self
            .ingress
            .control()
            .send(ControlCommand::StartTask { text: text.into() })
            .await;
    }

    /// **Stop.** Closes the gate and advances the generation in one step.
    pub async fn stop(&self, reason: impl Into<String>) {
        let _ = self
            .ingress
            .control()
            .send(ControlCommand::Stop {
                reason: reason.into(),
            })
            .await;
    }

    /// The user grabbed the mouse or keyboard: everything undispatched is void.
    pub async fn takeover(&self, signal: impl Into<String>) {
        let _ = self
            .ingress
            .control()
            .send(ControlCommand::Takeover {
                signal: signal.into(),
            })
            .await;
    }

    pub async fn resume(&self) {
        let _ = self.ingress.control().send(ControlCommand::Resume).await;
    }

    /// Puts a protocol violation on record: a peer on one of the core's
    /// sockets sent what its role may not send (design §12.3). Whoever serves
    /// that socket has already closed the connection.
    pub async fn report_violation(&self, role: &str, detail: impl Into<String>) {
        let _ = self
            .ingress
            .control()
            .send(ControlCommand::ProtocolViolation {
                role: role.to_owned(),
                detail: detail.into(),
            })
            .await;
    }

    /// Answers an approval request. Nothing is ever approved by default.
    pub async fn decide(&self, approval_id: ApprovalId, allow: bool) {
        let _ = self
            .ingress
            .control()
            .send(ControlCommand::ApprovalDecision { approval_id, allow })
            .await;
    }

    /// Asks for a frame for a specific reason, now.
    pub fn stimulus(&self, cause: CaptureCause) {
        let _ = self.stimulus.try_send(CaptureRequest {
            cause,
            for_action: None,
        });
    }

    /// Ends the session cleanly: the gate closes, held input state is put back,
    /// the log is made durable and the core stops.
    pub async fn shutdown(self) {
        let _ = self.ingress.control().send(ControlCommand::Shutdown).await;
        // the lock is not held while the actor finishes
        let actor = self.actor.lock().expect("actor handle lock").take();
        if let Some(actor) = actor {
            let _ = actor.await;
        }
        // dropping the rest of `self` closes the executor's and the driver's channels
        let _ = self
            .storage_thread
            .lock()
            .expect("storage thread handle lock")
            .take();
    }

    /// Ends the session the way a power cut does: nothing is flushed, nothing is
    /// restored, nothing is said. Only tests and rehearsals should want this.
    pub async fn crash(self) {
        if let Some(actor) = self.actor.lock().expect("actor handle lock").take() {
            actor.abort();
        }
        for helper in self.helpers.lock().expect("helper handle lock").drain(..) {
            helper.abort();
        }
        tokio::task::yield_now().await;
        // Writes the dead actor had already handed to its storage thread still land, as
        // they would have if the power had failed a moment later. Recovery has to be
        // correct for whatever is in the file, so wait until they have all landed.
        let _ = self.storage.events_from(u64::MAX).await;
    }
}

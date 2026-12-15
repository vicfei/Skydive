//! The SQLite store: event log, projections and crash recovery (design §11).
//!
//! One thread owns the connection. Everything that changes state arrives as
//! "these events, plus the rows they produce" and is committed in a single
//! transaction, so the log and the projections can never disagree.

use rusqlite::{params, Connection, OptionalExtension};
use skydive_protocol::{
    Action, ActionFailure, ActionState, ActorId, Approval, CoreEvent, DegradedMode, EventEnvelope,
    EventId, EventSeq, Generation, InputStateEntry, LogGap, ModelEpoch, Session, SessionId,
    SessionLifecycle, Severity, Task, TaskId, TaskState, TraceId,
};
use std::path::Path;

/// Changes to projections that belong in the same transaction as a batch of events.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProjectionChanges {
    pub session: Option<Session>,
    pub tasks: Vec<Task>,
    pub actions: Vec<Action>,
    pub approvals: Vec<Approval>,
    pub ledger_opened: Vec<InputStateEntry>,
    pub ledger_restored: Vec<InputStateEntry>,
    pub gaps: Vec<LogGap>,
}

impl ProjectionChanges {
    pub fn with_action(action: Action) -> Self {
        Self {
            actions: vec![action],
            ..Default::default()
        }
    }

    /// Folds a batch that was not persisted (or that rode along with another)
    /// back into this one. The later session row wins; everything else is appended.
    pub fn merge(&mut self, other: ProjectionChanges) {
        if other.session.is_some() {
            self.session = other.session;
        }
        self.tasks.extend(other.tasks);
        self.actions.extend(other.actions);
        self.approvals.extend(other.approvals);
        self.ledger_opened.extend(other.ledger_opened);
        self.ledger_restored.extend(other.ledger_restored);
        self.gaps.extend(other.gaps);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("cannot encode a record: {0}")]
    Encode(String),
    #[error("the storage worker has stopped")]
    Closed,
    /// Raised by the fault injector, and the reason an action fails closed (I8).
    #[error("storage failure (injected for testing)")]
    Injected,
    #[error("the database was written by a newer build (schema {0})")]
    NewerSchema(u32),
}

type Result<T> = std::result::Result<T, StorageError>;

/// Sequence numbers and timestamps are never negative; SQLite keeps integers as `i64`.
fn to_sql(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// A value read back from SQLite. A negative row would mean corruption, and reads as zero rather than wrapping.
fn from_sql(value: i64) -> u64 {
    u64::try_from(value).unwrap_or_default()
}

fn encode(value: &impl serde::Serialize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    ciborium::into_writer(value, &mut buf).map_err(|e| StorageError::Encode(e.to_string()))?;
    Ok(buf)
}

fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    ciborium::from_reader(bytes).map_err(|e| StorageError::Encode(e.to_string()))
}

const SCHEMA_VERSION: u32 = 1;
const SCHEMA_V1: &str = r"
CREATE TABLE sessions (
    session_id TEXT PRIMARY KEY,
    boot_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    model_epoch INTEGER NOT NULL,
    lifecycle TEXT NOT NULL,
    replay_complete INTEGER NOT NULL DEFAULT 1,
    payload_cbor BLOB NOT NULL
);
CREATE TABLE tasks (
    task_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    state TEXT NOT NULL,
    payload_cbor BLOB NOT NULL
);
CREATE TABLE proposals (
    session_id TEXT NOT NULL,
    connection_id TEXT NOT NULL,
    model_epoch INTEGER NOT NULL,
    proposal_id TEXT NOT NULL,
    outcome TEXT NOT NULL,
    reason TEXT,
    payload_cbor BLOB NOT NULL,
    PRIMARY KEY (session_id, connection_id, model_epoch, proposal_id)
);
CREATE TABLE actions (
    action_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    model_epoch INTEGER NOT NULL,
    state TEXT NOT NULL,
    risk TEXT NOT NULL,
    basis_source TEXT NOT NULL,
    action_hash BLOB NOT NULL,
    payload_cbor BLOB NOT NULL
);
CREATE TABLE event_log (
    event_seq INTEGER PRIMARY KEY,
    event_id TEXT UNIQUE NOT NULL,
    session_id TEXT NOT NULL,
    task_id TEXT,
    generation INTEGER,
    model_epoch INTEGER,
    monotonic_ns INTEGER NOT NULL,
    wall_time_ns INTEGER NOT NULL,
    trace_id TEXT NOT NULL,
    causation_id TEXT,
    actor TEXT NOT NULL,
    event_type TEXT NOT NULL,
    schema_version INTEGER NOT NULL,
    payload_cbor BLOB NOT NULL
);
CREATE TABLE log_gaps (
    session_id TEXT NOT NULL,
    from_seq INTEGER NOT NULL,
    to_seq INTEGER NOT NULL,
    cause TEXT NOT NULL,
    PRIMARY KEY (session_id, from_seq)
);
CREATE TABLE approvals (
    approval_id TEXT PRIMARY KEY,
    action_id TEXT NOT NULL,
    action_hash BLOB NOT NULL,
    decision TEXT NOT NULL,
    payload_cbor BLOB NOT NULL
);
CREATE TABLE input_state_ledger (
    session_id TEXT NOT NULL,
    entry_seq INTEGER NOT NULL,
    action_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    restored_mono_ns INTEGER,
    payload_cbor BLOB NOT NULL,
    PRIMARY KEY (session_id, entry_seq)
);
CREATE INDEX idx_actions_task_state ON actions(task_id, state);
CREATE INDEX idx_actions_non_terminal ON actions(state);
CREATE INDEX idx_events_task ON event_log(task_id, event_seq);
CREATE INDEX idx_ledger_open ON input_state_ledger(restored_mono_ns);
";

/// What recovery found and did at startup.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecoveryReport {
    /// Actions recovery moved, already in their recovered state.
    pub actions: Vec<Action>,
    /// Ledger entries still open: the desktop's input state has to be restored.
    pub open_ledger: Vec<InputStateEntry>,
    /// Tasks that were non-terminal and are now `PausedByUser`.
    pub paused_tasks: Vec<TaskId>,
    /// Sessions closed by recovery without a clean `SessionStopped`.
    pub unclean_sessions: Vec<SessionId>,
    /// Whether a previous session was left behind by another boot.
    pub cross_boot: bool,
    /// Sequence ranges missing from the log. What happened in them cannot be replayed.
    pub log_gaps: Vec<LogGap>,
    /// The highest sequence number in the log after recovery. A restarted core continues after it.
    pub last_event_seq: u64,
}

/// A SQLite-backed store. Not `Sync`: exactly one thread owns it.
pub struct Storage {
    conn: Connection,
}

impl std::fmt::Debug for Storage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Storage").finish_non_exhaustive()
    }
}

impl Storage {
    /// Opens (creating if needed) the database at `path` and migrates it.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        if let Some(parent) = path.as_ref().parent() {
            std::fs::create_dir_all(parent).map_err(|e| StorageError::Encode(e.to_string()))?;
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    /// An in-memory database, for tests.
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let version: u32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(StorageError::NewerSchema(version));
        }
        if version < SCHEMA_VERSION {
            conn.execute_batch("BEGIN")?;
            if let Err(e) = conn.execute_batch(SCHEMA_V1) {
                conn.execute_batch("ROLLBACK").ok();
                return Err(e.into());
            }
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            conn.execute_batch("COMMIT")?;
        }
        Ok(Self { conn })
    }

    /// Commits a batch of events together with the projection rows they produce.
    ///
    /// With `durable`, the transaction is written with `synchronous=FULL`, which
    /// is what the pre-dispatch transaction requires (design §11.3).
    pub fn write(
        &mut self,
        events: &[EventEnvelope],
        changes: &ProjectionChanges,
        durable: bool,
    ) -> Result<()> {
        self.write_inner(events, changes, durable, false)
    }

    /// Commits a batch, tolerating events that are already in the log.
    ///
    /// For the last write of a session that stops while storage has not answered
    /// a dispatch transaction: whether that transaction committed is unknown,
    /// so its events are written again and a row that exists is left alone.
    pub fn write_idempotent(
        &mut self,
        events: &[EventEnvelope],
        changes: &ProjectionChanges,
    ) -> Result<()> {
        self.write_inner(events, changes, true, true)
    }

    fn write_inner(
        &mut self,
        events: &[EventEnvelope],
        changes: &ProjectionChanges,
        durable: bool,
        idempotent: bool,
    ) -> Result<()> {
        if durable {
            self.conn.pragma_update(None, "synchronous", "FULL")?;
        }
        let tx = self.conn.transaction()?;
        {
            let insert = if idempotent {
                "INSERT OR IGNORE INTO event_log"
            } else {
                "INSERT INTO event_log"
            };
            let mut insert_event = tx.prepare_cached(&format!(
                "{insert} (event_seq, event_id, session_id, task_id, generation,
                    model_epoch, monotonic_ns, wall_time_ns, trace_id, causation_id, actor,
                    event_type, schema_version, payload_cbor)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)"
            ))?;
            for event in events {
                insert_event.execute(params![
                    to_sql(event.event_seq.0),
                    event.event_id.to_string(),
                    event.session_id.to_string(),
                    event.task_id.map(|t| t.to_string()),
                    event.generation.map(|g| to_sql(g.0)),
                    event.model_epoch.map(|m| to_sql(m.0)),
                    to_sql(event.monotonic_ns),
                    event.wall_time_ns,
                    event.trace_id.to_string(),
                    event.causation_id.map(|c| c.to_string()),
                    event.actor.as_str(),
                    event.payload.type_name(),
                    i64::from(event.schema_version),
                    encode(&event.payload)?,
                ])?;
            }
        }
        if let Some(session) = &changes.session {
            tx.prepare_cached(
                "INSERT INTO sessions (session_id, boot_id, generation, model_epoch, lifecycle,
                    replay_complete, payload_cbor)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(session_id) DO UPDATE SET boot_id = excluded.boot_id,
                    generation = excluded.generation, model_epoch = excluded.model_epoch,
                    lifecycle = excluded.lifecycle, replay_complete = excluded.replay_complete,
                    payload_cbor = excluded.payload_cbor",
            )?
            .execute(params![
                session.session_id.to_string(),
                session.boot_id,
                to_sql(session.generation.0),
                to_sql(session.model_epoch.0),
                session.lifecycle.as_str(),
                i64::from(session.replay_complete),
                encode(session)?,
            ])?;
        }
        for task in &changes.tasks {
            tx.prepare_cached(
                "INSERT INTO tasks (task_id, session_id, generation, state, payload_cbor)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(task_id) DO UPDATE SET state = excluded.state, payload_cbor = excluded.payload_cbor",
            )?
            .execute(params![
                task.task_id.to_string(),
                task.session_id.to_string(),
                to_sql(task.generation.0),
                task.state.as_str(),
                encode(task)?,
            ])?;
        }
        for action in &changes.actions {
            tx.prepare_cached(
                "INSERT INTO actions (action_id, session_id, task_id, generation, model_epoch, state,
                    risk, basis_source, action_hash, payload_cbor)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(action_id) DO UPDATE SET state = excluded.state, risk = excluded.risk,
                    basis_source = excluded.basis_source, action_hash = excluded.action_hash,
                    payload_cbor = excluded.payload_cbor",
            )?
            .execute(params![
                action.action_id.to_string(),
                action.context.session_id.to_string(),
                action.context.task_id.to_string(),
                to_sql(action.context.generation.0),
                to_sql(action.context.model_epoch.0),
                action.state.as_str(),
                action.risk.as_str(),
                action.context.basis_source.as_str(),
                action.action_hash.0.as_slice(),
                encode(action)?,
            ])?;
        }
        for approval in &changes.approvals {
            tx.prepare_cached(
                "INSERT INTO approvals (approval_id, action_id, action_hash, decision, payload_cbor)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(approval_id) DO UPDATE SET decision = excluded.decision, payload_cbor = excluded.payload_cbor",
            )?
            .execute(params![
                approval.approval_id.to_string(),
                approval.action_id.to_string(),
                approval.action_hash.0.as_slice(),
                approval.decision.as_str(),
                encode(approval)?,
            ])?;
        }
        for entry in &changes.ledger_opened {
            tx.prepare_cached(
                "INSERT INTO input_state_ledger (session_id, entry_seq, action_id, kind, restored_mono_ns, payload_cbor)
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5)
                 ON CONFLICT(session_id, entry_seq) DO UPDATE SET restored_mono_ns = NULL, payload_cbor = excluded.payload_cbor",
            )?
            .execute(params![
                entry.session_id.to_string(),
                to_sql(entry.entry_seq),
                entry.action_id.to_string(),
                format!("{:?}", entry.kind),
                encode(entry)?,
            ])?;
        }
        for entry in &changes.ledger_restored {
            tx.prepare_cached(
                "UPDATE input_state_ledger SET restored_mono_ns = ?3, payload_cbor = ?4
                 WHERE session_id = ?1 AND entry_seq = ?2",
            )?
            .execute(params![
                entry.session_id.to_string(),
                to_sql(entry.entry_seq),
                entry.restored_mono_ns.map(to_sql),
                encode(entry)?,
            ])?;
        }
        for gap in &changes.gaps {
            tx.prepare_cached(
                "INSERT INTO log_gaps (session_id, from_seq, to_seq, cause) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(session_id, from_seq) DO NOTHING",
            )?
            .execute(params![
                gap.session_id.to_string(),
                to_sql(gap.from_seq),
                to_sql(gap.to_seq),
                gap.cause
            ])?;
        }
        tx.commit()?;
        if durable {
            self.conn.pragma_update(None, "synchronous", "NORMAL")?;
        }
        Ok(())
    }

    /// The highest sequence number stored.
    pub fn last_event_seq(&self) -> u64 {
        self.conn
            .query_row(
                "SELECT COALESCE(MAX(event_seq), 0) FROM event_log",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map_or_default(from_sql)
    }

    /// Events from `from_seq` onwards, in order.
    pub fn events_from(&self, from_seq: u64) -> Result<Vec<EventEnvelope>> {
        let mut stmt = self.conn.prepare(
            "SELECT event_seq, event_id, session_id, task_id, generation, model_epoch, monotonic_ns,
                    wall_time_ns, trace_id, causation_id, actor, schema_version, payload_cbor
             FROM event_log WHERE event_seq >= ?1 ORDER BY event_seq",
        )?;
        let rows = stmt.query_map([to_sql(from_seq)], |row| {
            let payload: Vec<u8> = row.get(12)?;
            Ok(Loaded {
                event_seq: from_sql(row.get::<_, i64>(0)?),
                event_id: row.get::<_, String>(1)?,
                session_id: row.get::<_, String>(2)?,
                task_id: row.get::<_, Option<String>>(3)?,
                generation: row.get::<_, Option<i64>>(4)?,
                model_epoch: row.get::<_, Option<i64>>(5)?,
                monotonic_ns: from_sql(row.get::<_, i64>(6)?),
                wall_time_ns: row.get::<_, i64>(7)?,
                trace_id: row.get::<_, String>(8)?,
                causation_id: row.get::<_, Option<String>>(9)?,
                actor: row.get::<_, String>(10)?,
                schema_version: u16::try_from(row.get::<_, i64>(11)?).unwrap_or_default(),
                payload,
            })
        })?;
        let mut events = Vec::new();
        for row in rows {
            let loaded = row?;
            events.push(EventEnvelope {
                event_id: EventId(
                    uuid::Uuid::parse_str(&loaded.event_id)
                        .map_err(|e| StorageError::Encode(e.to_string()))?,
                ),
                event_seq: EventSeq(loaded.event_seq),
                session_id: SessionId(
                    uuid::Uuid::parse_str(&loaded.session_id)
                        .map_err(|e| StorageError::Encode(e.to_string()))?,
                ),
                task_id: loaded
                    .task_id
                    .map(|s| uuid::Uuid::parse_str(&s).map(TaskId::from))
                    .transpose()
                    .map_err(|e| StorageError::Encode(e.to_string()))?,
                generation: loaded.generation.map(|g| Generation(from_sql(g))),
                model_epoch: loaded.model_epoch.map(|m| ModelEpoch(from_sql(m))),
                monotonic_ns: loaded.monotonic_ns,
                wall_time_ns: loaded.wall_time_ns,
                trace_id: TraceId(
                    uuid::Uuid::parse_str(&loaded.trace_id)
                        .map_err(|e| StorageError::Encode(e.to_string()))?,
                ),
                causation_id: loaded
                    .causation_id
                    .map(|s| uuid::Uuid::parse_str(&s).map(EventId::from))
                    .transpose()
                    .map_err(|e| StorageError::Encode(e.to_string()))?,
                correlation_id: None,
                actor: ActorId::parse(&loaded.actor).ok_or_else(|| {
                    StorageError::Encode(format!("unknown actor {}", loaded.actor))
                })?,
                schema_version: loaded.schema_version,
                payload: decode::<CoreEvent>(&loaded.payload)?,
            });
        }
        Ok(events)
    }

    /// Actions whose state is not terminal. After a crash, these are the ones that need a decision.
    pub fn non_terminal_actions(&self) -> Result<Vec<Action>> {
        let mut stmt = self.conn.prepare(
            "SELECT payload_cbor FROM actions WHERE state IN \
             ('proposed','validated','awaiting_approval','ready','dispatching','dispatched','observing') ORDER BY action_id",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
        let mut actions = Vec::new();
        for row in rows {
            actions.push(decode::<Action>(&row?)?);
        }
        Ok(actions)
    }

    pub fn non_terminal_tasks(&self) -> Result<Vec<Task>> {
        let mut stmt = self.conn.prepare(
            "SELECT payload_cbor FROM tasks WHERE state IN \
             ('observing','planning','waiting_for_approval','executing','waiting_for_observation')",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
        let mut tasks = Vec::new();
        for row in rows {
            tasks.push(decode::<Task>(&row?)?);
        }
        Ok(tasks)
    }

    pub fn sessions_without_clean_stop(&self) -> Result<Vec<Session>> {
        let mut stmt = self
            .conn
            .prepare("SELECT payload_cbor FROM sessions WHERE lifecycle != 'stopped'")?;
        let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
        let mut sessions = Vec::new();
        for row in rows {
            sessions.push(decode::<Session>(&row?)?);
        }
        Ok(sessions)
    }

    pub fn ledger_open(&self) -> Result<Vec<InputStateEntry>> {
        let mut stmt = self.conn.prepare("SELECT payload_cbor FROM input_state_ledger WHERE restored_mono_ns IS NULL ORDER BY entry_seq DESC")?;
        let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(decode::<InputStateEntry>(&row?)?);
        }
        Ok(entries)
    }

    pub fn ledger_next_seq(&self, session_id: &SessionId) -> u64 {
        self.conn
            .query_row(
                "SELECT COALESCE(MAX(entry_seq), 0) FROM input_state_ledger WHERE session_id = ?1",
                [session_id.to_string()],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
            .map_or_default(from_sql)
            + 1
    }

    /// Sequence ranges that are missing from the log: a range is stored as
    /// `(from, to)` inclusive. An empty log has none.
    pub fn event_seq_gaps(&self) -> Result<Vec<LogGap>> {
        let mut stmt = self
            .conn
            .prepare("SELECT event_seq, session_id FROM event_log ORDER BY event_seq")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut gaps = Vec::new();
        let mut previous: Option<(i64, String)> = None;
        for row in rows {
            let (seq, session_id) = row?;
            if let Some((prev_seq, prev_session)) = &previous {
                if seq > *prev_seq + 1 {
                    gaps.push(LogGap {
                        session_id: SessionId(
                            uuid::Uuid::parse_str(prev_session)
                                .map_err(|e| StorageError::Encode(e.to_string()))?,
                        ),
                        from_seq: from_sql(*prev_seq + 1),
                        to_seq: from_sql(seq - 1),
                        cause: "missing_events".to_owned(),
                    });
                }
            }
            previous = Some((seq, session_id));
        }
        Ok(gaps)
    }

    /// Moves everything a crash left in the air into an honest state (design §11.5).
    ///
    /// Runs once at startup, before any gate opens. It writes its own events, so
    /// the log explains every recovered state.
    pub fn recover(
        &mut self,
        boot_id: &str,
        now_mono_ns: u64,
        now_wall_ns: i64,
    ) -> Result<RecoveryReport> {
        let mut report = RecoveryReport::default();
        let mut events = Vec::new();
        let mut changes = ProjectionChanges::default();
        let mut seq = EventSeq(self.last_event_seq() + 1);

        for mut action in self.non_terminal_actions()? {
            let Some((_, to)) = skydive_action::recovery_target(action.state) else {
                continue;
            };
            let from = action.state;
            action.state = to;
            action.failure = Some(ActionFailure {
                code: match from {
                    ActionState::AwaitingApproval => {
                        skydive_protocol::FailureCode::ApprovalInvalidatedByRestart
                    }
                    ActionState::Dispatching | ActionState::Dispatched | ActionState::Observing => {
                        skydive_protocol::FailureCode::Crash
                    }
                    _ => skydive_protocol::FailureCode::CoreRestart,
                },
                detail: Some(format!("recovered on boot {boot_id}")),
                partial: from.may_hold_a_permit(),
            });
            action.updated_mono_ns = now_mono_ns;
            events.push(envelope(
                &mut seq,
                action.context.session_id,
                Some(action.context.task_id),
                now_mono_ns,
                now_wall_ns,
                CoreEvent::ActionStateChanged {
                    action_id: action.action_id,
                    from,
                    to,
                },
            ));
            changes.actions.push(action.clone());
            report.actions.push(action);
        }

        for mut task in self.non_terminal_tasks()? {
            task.state = TaskState::PausedByUser;
            task.updated_mono_ns = now_mono_ns;
            events.push(envelope(
                &mut seq,
                task.session_id,
                Some(task.task_id),
                now_mono_ns,
                now_wall_ns,
                CoreEvent::TaskStateChanged {
                    task_id: task.task_id,
                    state: TaskState::PausedByUser,
                },
            ));
            changes.tasks.push(task);
        }

        for mut session in self.sessions_without_clean_stop()? {
            session.lifecycle = SessionLifecycle::Stopped;
            session.degraded_mode = DegradedMode::SafeStopped;
            if session.boot_id != boot_id {
                report.cross_boot = true;
                session.log_may_be_truncated = true;
                session.replay_complete = false;
                let from = seq.0 + 1;
                changes.gaps.push(LogGap {
                    session_id: session.session_id,
                    from_seq: from,
                    to_seq: from,
                    cause: "unclean_shutdown".to_owned(),
                });
                events.push(envelope(
                    &mut seq,
                    session.session_id,
                    None,
                    now_mono_ns,
                    now_wall_ns,
                    CoreEvent::EventLogGap {
                        from_seq: from,
                        to_seq: from,
                        cause: "unclean_shutdown".to_owned(),
                    },
                ));
                events.push(envelope(
                    &mut seq,
                    session.session_id,
                    None,
                    now_mono_ns,
                    now_wall_ns,
                    CoreEvent::ErrorRaised {
                        code: "unclean_shutdown".to_owned(),
                        severity: Severity::Error,
                    },
                ));
            }
            changes.session = Some(session.clone());
            report.unclean_sessions.push(session.session_id);
        }

        // A hole in the sequence means events were lost without anyone recording it.
        for gap in self.event_seq_gaps()? {
            events.push(envelope(
                &mut seq,
                gap.session_id,
                None,
                now_mono_ns,
                now_wall_ns,
                CoreEvent::EventLogGap {
                    from_seq: gap.from_seq,
                    to_seq: gap.to_seq,
                    cause: gap.cause.clone(),
                },
            ));
            changes.gaps.push(gap.clone());
            report.log_gaps.push(gap);
        }

        report.paused_tasks = changes.tasks.iter().map(|t| t.task_id).collect();
        report.open_ledger = self.ledger_open()?;
        if !events.is_empty() || !changes.actions.is_empty() {
            self.write(&events, &changes, true)?;
        }
        // after the write: recovery's own events are part of the log a restarted core continues from
        report.last_event_seq = self.last_event_seq();
        Ok(report)
    }
}

struct Loaded {
    event_seq: u64,
    event_id: String,
    session_id: String,
    task_id: Option<String>,
    generation: Option<i64>,
    model_epoch: Option<i64>,
    monotonic_ns: u64,
    wall_time_ns: i64,
    trace_id: String,
    causation_id: Option<String>,
    actor: String,
    schema_version: u16,
    payload: Vec<u8>,
}

fn envelope(
    seq: &mut EventSeq,
    session_id: SessionId,
    task_id: Option<skydive_protocol::TaskId>,
    now_mono_ns: u64,
    now_wall_ns: i64,
    payload: CoreEvent,
) -> EventEnvelope {
    let event_seq = *seq;
    *seq = seq.next();
    EventEnvelope {
        event_id: EventId::new(),
        event_seq,
        session_id,
        task_id,
        generation: None,
        model_epoch: None,
        monotonic_ns: now_mono_ns,
        wall_time_ns: now_wall_ns,
        trace_id: TraceId::new(),
        causation_id: None,
        correlation_id: None,
        actor: ActorId::Replayer,
        schema_version: skydive_protocol::events::SCHEMA_VERSION,
        payload,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skydive_protocol::{
        ActionBasisSource, ActionId, ActionKind, ActionState, ConnectionId, FrameId,
    };

    fn action(state: ActionState, id: u64) -> Action {
        let now = 1_000;
        Action {
            action_id: ActionId(uuid::Uuid::from_u64_pair(0, id)),
            proposal_id: format!("p{id}"),
            context: skydive_protocol::ActionContext {
                session_id: SessionId(uuid::Uuid::from_u64_pair(1, 1)),
                task_id: TaskId(uuid::Uuid::from_u64_pair(2, 2)),
                generation: Generation(1),
                model_epoch: ModelEpoch(1),
                base_frame_id: Some(FrameId(1)),
                basis_source: ActionBasisSource::ModelDeclared,
                screen_config_id: "cfg".into(),
                connection_id: ConnectionId::new(),
                planner_id: "fast".into(),
            },
            preconditions: skydive_protocol::ActionPreconditions {
                session_id: SessionId(uuid::Uuid::from_u64_pair(1, 1)),
                task_id: TaskId(uuid::Uuid::from_u64_pair(2, 2)),
                generation: Generation(1),
                model_epoch: ModelEpoch(1),
                base_frame_id: Some(FrameId(1)),
                basis_source: ActionBasisSource::ModelDeclared,
                screen_config_id: "cfg".into(),
                expected_window_id: None,
                expected_focus_id: None,
                max_basis_age_ms: Some(1_000),
                not_before_mono_ns: 0,
                expires_at_mono_ns: 10_000,
            },
            kind: ActionKind::Wait { duration_ms: 5 },
            risk: skydive_protocol::RiskLevel::None,
            risk_evidence: skydive_protocol::RiskEvidence::Policy {
                rule: "no_os_effect".into(),
            },
            side_effect: skydive_protocol::SideEffectClass::None,
            state,
            action_hash: skydive_protocol::ActionHash([u8::try_from(id).unwrap_or(u8::MAX); 32]),
            dedupe_key: None,
            approval_id: None,
            created_mono_ns: now,
            updated_mono_ns: now,
            dispatch_started_mono_ns: None,
            dispatched_mono_ns: None,
            post_frame_id: None,
            success_evidence: None,
            failure: None,
        }
    }

    fn event(seq: u64, payload: CoreEvent) -> EventEnvelope {
        envelope(
            &mut EventSeq(seq),
            SessionId(uuid::Uuid::from_u64_pair(1, 1)),
            None,
            seq,
            0,
            payload,
        )
    }

    #[test]
    fn events_round_trip_in_order() {
        let mut store = Storage::open_in_memory().unwrap();
        let events = vec![
            event(
                1,
                CoreEvent::SessionStarted {
                    boot_id: "b".into(),
                },
            ),
            event(
                2,
                CoreEvent::GenerationAdvanced {
                    old: 1,
                    new: 2,
                    reason: "stop".into(),
                },
            ),
        ];
        store
            .write(&events, &ProjectionChanges::default(), false)
            .unwrap();
        assert_eq!(store.last_event_seq(), 2);
        let back = store.events_from(1).unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(back[1].payload, events[1].payload);
        assert_eq!(back[1].actor, ActorId::Replayer);
        assert_eq!(store.events_from(3).unwrap().len(), 0);
    }

    #[test]
    fn a_write_is_atomic_across_log_and_projection() {
        let mut store = Storage::open_in_memory().unwrap();
        let mut action = action(ActionState::Ready, 1);
        let changes = ProjectionChanges {
            actions: vec![action.clone()],
            ..Default::default()
        };
        store
            .write(
                &[event(
                    1,
                    CoreEvent::ActionCreated {
                        action: action.clone(),
                    },
                )],
                &changes,
                false,
            )
            .unwrap();
        assert_eq!(
            store.non_terminal_actions().unwrap()[0].state,
            ActionState::Ready
        );

        action.state = ActionState::Dispatching;
        let changes = ProjectionChanges {
            actions: vec![action.clone()],
            ..Default::default()
        };
        store
            .write(
                &[event(
                    2,
                    CoreEvent::ActionStateChanged {
                        action_id: action.action_id,
                        from: ActionState::Ready,
                        to: ActionState::Dispatching,
                    },
                )],
                &changes,
                true,
            )
            .unwrap();
        assert_eq!(
            store.non_terminal_actions().unwrap()[0].state,
            ActionState::Dispatching
        );
    }

    #[test]
    fn recovery_follows_the_table_and_closes_unclean_sessions() {
        let mut store = Storage::open_in_memory().unwrap();
        let states = [
            ActionState::Proposed,
            ActionState::Validated,
            ActionState::Ready,
            ActionState::AwaitingApproval,
            ActionState::Dispatching,
            ActionState::Dispatched,
            ActionState::Observing,
            ActionState::Succeeded,
        ];
        let actions: Vec<Action> = states
            .iter()
            .enumerate()
            .map(|(i, s)| action(*s, i as u64 + 1))
            .collect();
        store
            .write(
                &[event(
                    1,
                    CoreEvent::SessionStarted {
                        boot_id: "old-boot".into(),
                    },
                )],
                &ProjectionChanges {
                    actions: actions.clone(),
                    session: Some(Session {
                        session_id: SessionId(uuid::Uuid::from_u64_pair(1, 1)),
                        boot_id: "old-boot".into(),
                        started_wall_ns: 0,
                        started_mono_ns: 0,
                        current_task_id: None,
                        generation: Generation(1),
                        model_epoch: ModelEpoch(1),
                        screen_config_id: "cfg".into(),
                        lifecycle: SessionLifecycle::Running,
                        degraded_mode: DegradedMode::Normal,
                        policy_version: "v1".into(),
                        replay_complete: true,
                        log_may_be_truncated: false,
                    }),
                    ..Default::default()
                },
                false,
            )
            .unwrap();

        // a new process on a new boot opens the same database
        let store = Storage::open_in_memory_with(store);
        let mut store = store;
        let report = store.recover("new-boot", 5_000, 0).unwrap();
        assert_eq!(
            report.actions.len(),
            7,
            "the succeeded action is left alone"
        );
        let recovered: Vec<ActionState> = report.actions.iter().map(|a| a.state).collect();
        assert_eq!(
            recovered,
            vec![
                ActionState::Cancelled,
                ActionState::Cancelled,
                ActionState::Cancelled,
                ActionState::Expired,
                ActionState::Unknown,
                ActionState::EffectUnknown,
                ActionState::EffectUnknown,
            ]
        );
        assert!(report.cross_boot);
        assert_eq!(report.unclean_sessions.len(), 1);
        assert_eq!(
            store.non_terminal_actions().unwrap(),
            [] as [skydive_protocol::Action; 0]
        );
        // every move is explained in the log
        let log = store.events_from(2).unwrap();
        assert!(log
            .iter()
            .any(|e| matches!(e.payload, CoreEvent::EventLogGap { .. })));
        assert_eq!(
            log.iter()
                .filter(|e| matches!(e.payload, CoreEvent::ActionStateChanged { .. }))
                .count(),
            7
        );
    }

    #[test]
    fn a_hole_in_the_sequence_is_reported_as_a_gap() {
        let mut store = Storage::open_in_memory().unwrap();
        // events 1 and 2, then 5: the transaction holding 3 and 4 never committed
        let session_id = SessionId(uuid::Uuid::from_u64_pair(1, 1));
        store
            .write(
                &[
                    event(
                        1,
                        CoreEvent::SessionStarted {
                            boot_id: "b".into(),
                        },
                    ),
                    event(2, CoreEvent::UserSpeechStarted),
                ],
                &ProjectionChanges::default(),
                false,
            )
            .unwrap();
        store
            .write(
                &[event(5, CoreEvent::UserSpeechEnded)],
                &ProjectionChanges::default(),
                false,
            )
            .unwrap();
        let gaps = store.event_seq_gaps().unwrap();
        assert_eq!(gaps.len(), 1);
        assert_eq!(
            (gaps[0].session_id, gaps[0].from_seq, gaps[0].to_seq),
            (session_id, 3, 4)
        );

        let report = store.recover("b", 9_000, 0).unwrap();
        assert_eq!(
            report.log_gaps, gaps,
            "the gap is persisted so nothing later claims the log is complete"
        );
        let log = store.events_from(6).unwrap();
        assert!(matches!(
            log[0].payload,
            CoreEvent::EventLogGap {
                from_seq: 3,
                to_seq: 4,
                ..
            }
        ));
        assert_eq!(report.last_event_seq, 6);
    }

    impl Storage {
        /// Test helper: continues on a store that already has data.
        fn open_in_memory_with(store: Storage) -> Storage {
            store
        }
    }
}

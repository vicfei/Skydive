//! The storage thread and the handle the core talks to.
//!
//! The core never touches SQLite. It hands events and projection rows to this
//! thread and, for a dispatch-path write, waits for the acknowledgement before
//! anything leaves the core (design §4.1).

use crate::{ProjectionChanges, RecoveryReport, Storage, StorageError};
use skydive_protocol::{EventEnvelope, InputStateEntry};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use tokio::sync::{mpsc, oneshot};

/// Test seam: makes the next writes fail, or every write stall. Inactive in production.
#[derive(Debug, Default)]
pub struct FaultInjector {
    failures: AtomicU32,
    stall_ms: AtomicU64,
}

impl FaultInjector {
    pub fn fail_next(&self, writes: u32) {
        self.failures.store(writes, Ordering::SeqCst);
    }

    pub fn stall_every_write_by_ms(&self, ms: u64) {
        self.stall_ms.store(ms, Ordering::SeqCst);
    }

    pub fn clear(&self) {
        self.failures.store(0, Ordering::SeqCst);
        self.stall_ms.store(0, Ordering::SeqCst);
    }

    fn before_write(&self) -> Result<(), StorageError> {
        let stall = self.stall_ms.load(Ordering::SeqCst);
        if stall > 0 {
            thread::sleep(std::time::Duration::from_millis(stall));
        }
        // take one failure, if any are left
        let mut left = self.failures.load(Ordering::SeqCst);
        let failed = loop {
            if left == 0 {
                break false;
            }
            match self.failures.compare_exchange_weak(
                left,
                left - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break true,
                Err(current) => left = current,
            }
        };
        if failed {
            Err(StorageError::Injected)
        } else {
            Ok(())
        }
    }
}

/// One command for the storage thread.
pub enum StorageCmd {
    Write {
        events: Vec<EventEnvelope>,
        changes: ProjectionChanges,
        durable: bool,
        /// Events already in the log are left alone instead of failing the write.
        idempotent: bool,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    ReadEvents {
        from_seq: u64,
        reply: oneshot::Sender<Result<Vec<EventEnvelope>, StorageError>>,
    },
    ReadLedger {
        reply: oneshot::Sender<Result<Vec<InputStateEntry>, StorageError>>,
    },
}

/// A write the storage queue could not accept right now.
#[derive(Debug, thiserror::Error)]
#[error("the storage queue is full; the write has to be retried")]
pub struct Backpressure;

impl StorageHandle {
    /// Hands a batch to the storage thread without ever waiting.
    ///
    /// The core must be able to keep handling Stop while storage is slow, so
    /// dispatch-path writes go through here and the result comes back through
    /// `done`, which runs once storage has answered. `Err(Backpressure)` means
    /// "keep the batch and try again".
    pub fn try_write<Fut>(
        &self,
        events: Vec<EventEnvelope>,
        changes: ProjectionChanges,
        durable: bool,
        done: impl FnOnce(Result<(), StorageError>) -> Fut + Send + 'static,
    ) -> Result<(), Backpressure>
    where
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let (reply, rx) = oneshot::channel();
        self.tx
            .try_send(StorageCmd::Write {
                events,
                changes,
                durable,
                idempotent: false,
                reply,
            })
            .map_err(|_| Backpressure)?;
        tokio::spawn(async move {
            done(rx.await.unwrap_or(Err(StorageError::Closed))).await;
        });
        Ok(())
    }
}

/// A cheap cloneable handle to the storage thread.
#[derive(Clone)]
pub struct StorageHandle {
    tx: mpsc::Sender<StorageCmd>,
    pub faults: Arc<FaultInjector>,
}

impl StorageHandle {
    /// Commits a batch. `durable` selects the `synchronous=FULL` transaction.
    pub async fn write(
        &self,
        events: Vec<EventEnvelope>,
        changes: ProjectionChanges,
        durable: bool,
    ) -> Result<(), StorageError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::Write {
                events,
                changes,
                durable,
                idempotent: false,
                reply,
            })
            .await
            .map_err(|_| StorageError::Closed)?;
        rx.await.map_err(|_| StorageError::Closed)?
    }

    /// Commits a batch durably, tolerating events that are already in the log.
    pub async fn write_idempotent(
        &self,
        events: Vec<EventEnvelope>,
        changes: ProjectionChanges,
    ) -> Result<(), StorageError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::Write {
                events,
                changes,
                durable: true,
                idempotent: true,
                reply,
            })
            .await
            .map_err(|_| StorageError::Closed)?;
        rx.await.map_err(|_| StorageError::Closed)?
    }

    pub async fn events_from(&self, from_seq: u64) -> Result<Vec<EventEnvelope>, StorageError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ReadEvents { from_seq, reply })
            .await
            .map_err(|_| StorageError::Closed)?;
        rx.await.map_err(|_| StorageError::Closed)?
    }

    pub async fn open_ledger(&self) -> Result<Vec<InputStateEntry>, StorageError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ReadLedger { reply })
            .await
            .map_err(|_| StorageError::Closed)?;
        rx.await.map_err(|_| StorageError::Closed)?
    }
}

/// Runs crash recovery, then serves the store on its own thread.
pub fn spawn(
    mut storage: Storage,
    boot_id: &str,
    now_mono_ns: u64,
    now_wall_ns: i64,
) -> Result<(StorageHandle, RecoveryReport, JoinHandle<()>), StorageError> {
    let report = storage.recover(boot_id, now_mono_ns, now_wall_ns)?;
    let (tx, mut rx) = mpsc::channel::<StorageCmd>(256);
    let faults = Arc::new(FaultInjector::default());
    let thread_faults = Arc::clone(&faults);
    let handle = thread::Builder::new()
        .name("skydive-storage".into())
        .spawn(move || {
            while let Some(cmd) = rx.blocking_recv() {
                match cmd {
                    StorageCmd::Write {
                        events,
                        changes,
                        durable,
                        idempotent,
                        reply,
                    } => {
                        // the fault check comes first: an injected failure means the write did not happen
                        let result = thread_faults.before_write().and_then(|()| {
                            if idempotent {
                                storage.write_idempotent(&events, &changes)
                            } else {
                                storage.write(&events, &changes, durable)
                            }
                        });
                        let _ = reply.send(result);
                    }
                    StorageCmd::ReadEvents { from_seq, reply } => {
                        let _ = reply.send(storage.events_from(from_seq));
                    }
                    StorageCmd::ReadLedger { reply } => {
                        let _ = reply.send(storage.ledger_open());
                    }
                }
            }
        })
        .expect("spawning the storage thread cannot fail while threads can be created");
    Ok((StorageHandle { tx, faults }, report, handle))
}

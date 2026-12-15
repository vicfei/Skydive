//! The control gate (design §4.3, §4.4).
//!
//! The gate is the one piece of core state the executor reads on its own. Stop
//! takes effect at a single atomic store that advances the generation and
//! closes the gate in the same step (L1). The executor's final read (L2)
//! therefore sees either "before the Stop" or "after the Stop", never a mix.

use skydive_protocol::{
    ControlGateSnapshot, DispatchPermit, Generation, ModelEpoch, SessionId, TaskId,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Why the gate refused a permit at L2. Nothing reached the OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateRefusal {
    /// `accepting_actions` is false: Stop, take-over, shutdown or a degraded mode.
    Closed,
    /// The permit belongs to a generation the user has moved past.
    StaleGeneration,
    /// The permit belongs to a model epoch that has been superseded.
    StaleModelEpoch,
    /// The permit outlived its TTL before the executor got to it.
    Expired,
}

impl GateRefusal {
    pub fn as_str(self) -> &'static str {
        match self {
            GateRefusal::Closed => "gate_closed",
            GateRefusal::StaleGeneration => "generation_stale",
            GateRefusal::StaleModelEpoch => "model_epoch_stale",
            GateRefusal::Expired => "permit_expired",
        }
    }
}

struct GateInner {
    session_id: SessionId,
    /// `(generation << 1) | accepting`. One word, so L1 is one store.
    state: AtomicU64,
    model_epoch: AtomicU64,
    task_id: Mutex<Option<TaskId>>,
}

/// Cheap to clone; shared between the actor and the executor.
#[derive(Clone)]
pub struct ControlGate {
    inner: Arc<GateInner>,
}

impl ControlGate {
    /// A closed gate at generation 0. The actor opens it once the session is ready.
    pub fn new(session_id: SessionId) -> Self {
        Self {
            inner: Arc::new(GateInner {
                session_id,
                state: AtomicU64::new(0),
                model_epoch: AtomicU64::new(0),
                task_id: Mutex::new(None),
            }),
        }
    }

    pub fn session_id(&self) -> SessionId {
        self.inner.session_id
    }

    /// **L1.** Advances the generation and closes the gate in one atomic step. Returns the new generation.
    pub fn close_and_advance(&self) -> Generation {
        let mut current = self.inner.state.load(Ordering::SeqCst);
        loop {
            let next = ((current >> 1) + 1) << 1; // accepting = 0
            match self.inner.state.compare_exchange(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Generation(next >> 1),
                Err(observed) => current = observed,
            }
        }
    }

    /// Closes the gate without touching the generation: a degraded mode, not a change of intent.
    pub fn close(&self) {
        let mut current = self.inner.state.load(Ordering::SeqCst);
        while current & 1 == 1 {
            match self.inner.state.compare_exchange(
                current,
                current & !1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
    }

    /// Opens the gate for the current generation. Only the actor calls this, after an explicit resume.
    pub fn open(&self) {
        self.inner.state.fetch_or(1, Ordering::SeqCst);
    }

    pub fn set_model_epoch(&self, epoch: ModelEpoch) {
        self.inner.model_epoch.store(epoch.0, Ordering::SeqCst);
    }

    pub fn set_task(&self, task_id: Option<TaskId>) {
        *self.inner.task_id.lock().expect("gate task lock") = task_id;
    }

    pub fn generation(&self) -> Generation {
        Generation(self.inner.state.load(Ordering::SeqCst) >> 1)
    }

    pub fn model_epoch(&self) -> ModelEpoch {
        ModelEpoch(self.inner.model_epoch.load(Ordering::SeqCst))
    }

    pub fn is_accepting(&self) -> bool {
        self.inner.state.load(Ordering::SeqCst) & 1 == 1
    }

    pub fn snapshot(&self) -> ControlGateSnapshot {
        let state = self.inner.state.load(Ordering::SeqCst);
        ControlGateSnapshot {
            session_id: self.inner.session_id,
            task_id: *self.inner.task_id.lock().expect("gate task lock"),
            generation: Generation(state >> 1),
            accepting_actions: state & 1 == 1,
            stop_requested: state & 1 == 0,
            model_epoch: self.model_epoch(),
        }
    }

    /// **L2.** The executor's final read, immediately before the first OS call.
    pub fn admits(&self, permit: &DispatchPermit) -> Result<(), GateRefusal> {
        let state = self.inner.state.load(Ordering::SeqCst);
        if state & 1 == 0 {
            return Err(GateRefusal::Closed);
        }
        if state >> 1 != permit.generation.0 {
            return Err(GateRefusal::StaleGeneration);
        }
        if self.inner.model_epoch.load(Ordering::SeqCst) != permit.model_epoch.0 {
            return Err(GateRefusal::StaleModelEpoch);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skydive_protocol::{ActionHash, ActionId, PermitId};

    fn permit(generation: u64) -> DispatchPermit {
        DispatchPermit {
            permit_id: PermitId::new(),
            action_id: ActionId::new(),
            session_id: SessionId::new(),
            task_id: TaskId::new(),
            generation: Generation(generation),
            model_epoch: ModelEpoch(0),
            action_hash: ActionHash([0; 32]),
            issued_mono_ns: 0,
            expires_mono_ns: u64::MAX,
        }
    }

    #[test]
    fn stop_advances_the_generation_and_closes_in_one_step() {
        let gate = ControlGate::new(SessionId::new());
        assert!(!gate.is_accepting());
        gate.open();
        assert!(gate.admits(&permit(0)).is_ok());
        let generation = gate.close_and_advance();
        assert_eq!(generation, Generation(1));
        assert_eq!(gate.snapshot().generation, Generation(1));
        assert!(!gate.is_accepting());
        assert_eq!(gate.admits(&permit(0)), Err(GateRefusal::Closed));
        // even if the gate were opened again for the new generation, the old permit stays dead
        gate.open();
        assert_eq!(gate.admits(&permit(0)), Err(GateRefusal::StaleGeneration));
        assert!(gate.admits(&permit(1)).is_ok());
    }

    #[test]
    fn a_model_epoch_change_kills_permits_of_the_old_epoch() {
        let gate = ControlGate::new(SessionId::new());
        gate.open();
        gate.set_model_epoch(ModelEpoch(2));
        assert_eq!(gate.admits(&permit(0)), Err(GateRefusal::StaleModelEpoch));
    }
}

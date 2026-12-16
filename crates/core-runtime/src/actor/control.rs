//! What the user asks for, through the UI (design §8).
//!
//! Stop is the one command whose latency matters more than anything else in
//! this file, so it does its single atomic store before it does anything else.

use super::{CoreActor, TaskOut, SHUTDOWN_RESTORE_TIMEOUT_MS};
use crate::ingress::{ControlCommand, TimerEvent};
use skydive_action::Transition;
use skydive_protocol::*;

impl CoreActor {
    pub(super) fn on_control(&mut self, command: ControlCommand) {
        match command {
            ControlCommand::StartTask { text } => self.start_task(text),
            ControlCommand::Stop { reason } => self.stop(reason, false),
            ControlCommand::Takeover { signal } => self.stop(signal, true),
            ControlCommand::Resume => self.resume(),
            ControlCommand::ApprovalDecision { approval_id, allow } => {
                self.decide(approval_id, allow);
            }
            ControlCommand::Shutdown => self.begin_shutdown(),
            ControlCommand::ProtocolViolation { role, detail } => {
                self.emit(CoreEvent::ErrorRaised {
                    code: format!("protocol_violation: {role}: {detail}"),
                    severity: Severity::Error,
                });
            }
        }
    }

    fn start_task(&mut self, text: String) {
        if self.task.is_some() {
            self.advance_generation("a new task supersedes the current one");
            self.cancel_undispatched(FailureCode::GenerationStale);
        }
        let now = self.now();
        let task = Task {
            task_id: TaskId::new(),
            session_id: self.session.session_id,
            supersedes_task_id: self.task.as_ref().map(|t| t.task_id),
            generation: self.session.generation,
            source: TaskSource::Text,
            user_intent: text.clone(),
            state: TaskState::Observing,
            created_mono_ns: now,
            updated_mono_ns: now,
            pending_action_count: 0,
            completion: None,
        };
        self.trace_id = TraceId::new();
        self.emit(CoreEvent::TaskCreated {
            task_id: task.task_id,
            user_intent: text.clone(),
        });
        self.outbox_changes.tasks.push(task.clone());
        self.gate.set_task(Some(task.task_id));
        self.task = Some(task.clone());
        self.session.lifecycle = SessionLifecycle::Running;
        self.resume_accepting();
        let _ = self.running.send(true);
        // the model learns about the task, and a keyframe tells it what the screen looks like now
        let _ = self.tasks_out.send(TaskOut {
            task_id: task.task_id,
            supersedes_task_id: task.supersedes_task_id,
            generation: task.generation,
            model_epoch: self.session.model_epoch,
            user_intent: text,
        });
        self.request_capture(CaptureCause::TaskStarted, None);
    }

    /// **L1.** Advances the generation and closes the gate in one atomic step.
    fn advance_generation(&mut self, reason: &str) -> Generation {
        let old = self.session.generation;
        let new = self.gate.close_and_advance();
        self.session.generation = new;
        self.emit(CoreEvent::GenerationAdvanced {
            old: old.0,
            new: new.0,
            reason: reason.to_owned(),
        });
        new
    }

    /// Stops everything that has not reached L2. What is past L2 runs through:
    /// its releases are still owed to the desktop.
    pub(super) fn cancel_undispatched(&mut self, failure: FailureCode) {
        let is_undispatched = |action: &Action| {
            matches!(
                action.state,
                ActionState::Proposed
                    | ActionState::Validated
                    | ActionState::AwaitingApproval
                    | ActionState::Ready
            )
        };
        let ids: Vec<ActionId> = self
            .actions
            .iter()
            .filter(|(_, action)| is_undispatched(action))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            let mut sink = Vec::new();
            if self.transition(id, Transition::Cancel, &mut sink).is_ok() {
                self.fail(id, ActionFailure::new(failure));
                self.push_action(id);
                self.close_ledger_of(id, &mut sink);
            }
            self.commit(sink);
            self.awaiting_pre_frame.remove(&id);
            self.observations.remove(&id);
        }
        self.ready_queue.clear();
        self.awaiting_pre_frame.clear();
        // permits still waiting for their audit record must not be handed out when it arrives
        for pending in self.durable_pending.values_mut() {
            pending.cancelled = true;
        }
        // pending approvals die with their actions; nobody approved anything
        let pending: Vec<Approval> = self
            .approvals
            .values()
            .filter(|approval| approval.decision == ApprovalDecision::Pending)
            .cloned()
            .collect();
        for mut approval in pending {
            approval.decision = ApprovalDecision::Denied;
            approval.decided_mono_ns = Some(self.now());
            approval.decision_source = Some(DecisionSource::Policy);
            self.emit(CoreEvent::ApprovalDecided {
                approval_id: approval.approval_id,
                action_id: approval.action_id,
                allow: false,
            });
            self.approvals
                .insert(approval.approval_id, approval.clone());
            self.outbox_changes.approvals.push(approval);
        }
    }

    /// Makes the session accept proposals again. Storage that cannot take the
    /// audit record of a dispatch keeps the session read-only until it can.
    fn resume_accepting(&mut self) {
        let mode = if self.storage_unavailable {
            DegradedMode::ObserveOnly
        } else {
            DegradedMode::Normal
        };
        self.degrade(mode);
        if mode == DegradedMode::Normal {
            self.gate.open();
        }
    }

    fn stop(&mut self, reason: String, takeover: bool) {
        // L1 first: the sooner the store lands, the sooner the executor's L2 read refuses.
        self.advance_generation(if takeover { "take-over" } else { "stop" });
        if takeover {
            self.emit(CoreEvent::TakeoverDetected { signal: reason });
        } else {
            self.emit(CoreEvent::StopRequested { reason });
        }
        self.cancel_undispatched(FailureCode::GateClosed);
        self.set_task_state(TaskState::PausedByUser);
        self.degrade(DegradedMode::PausedByUser);
        let _ = self.running.send(false);
    }

    fn resume(&mut self) {
        let Some(old) = self.task.clone() else { return };
        // an explicit continue starts a new generation; old coordinates are never reused
        self.advance_generation("resume");
        self.cancel_undispatched(FailureCode::GenerationStale);
        let now = self.now();
        let task = Task {
            task_id: TaskId::new(),
            session_id: old.session_id,
            supersedes_task_id: Some(old.task_id),
            generation: self.session.generation,
            source: TaskSource::Resume,
            user_intent: old.user_intent.clone(),
            state: TaskState::Observing,
            created_mono_ns: now,
            updated_mono_ns: now,
            pending_action_count: 0,
            completion: None,
        };
        self.emit(CoreEvent::TaskCreated {
            task_id: task.task_id,
            user_intent: task.user_intent.clone(),
        });
        self.outbox_changes.tasks.push(task.clone());
        self.gate.set_task(Some(task.task_id));
        let out = TaskOut {
            task_id: task.task_id,
            supersedes_task_id: task.supersedes_task_id,
            generation: task.generation,
            model_epoch: self.session.model_epoch,
            user_intent: task.user_intent.clone(),
        };
        self.task = Some(task);
        self.session.lifecycle = SessionLifecycle::Running;
        self.resume_accepting();
        let _ = self.running.send(true);
        let _ = self.tasks_out.send(out);
        self.request_capture(CaptureCause::ResumeFromInterruption, None);
    }

    fn decide(&mut self, approval_id: ApprovalId, allow: bool) {
        if self
            .approvals
            .get(&approval_id)
            .is_none_or(|approval| approval.decision != ApprovalDecision::Pending)
        {
            return;
        }
        self.record_decision(approval_id, allow, DecisionSource::User);
    }

    fn record_decision(&mut self, approval_id: ApprovalId, allow: bool, source: DecisionSource) {
        let Some(mut approval) = self.approvals.get(&approval_id).cloned() else {
            return;
        };
        let action_id = approval.action_id;
        // the decision only moves an action that is still waiting for it
        if self
            .actions
            .get(&action_id)
            .is_none_or(|action| action.state != ActionState::AwaitingApproval)
        {
            return;
        }
        approval.decision = if allow {
            ApprovalDecision::Allowed
        } else {
            ApprovalDecision::Denied
        };
        approval.decided_mono_ns = Some(self.now());
        approval.decision_source = Some(source);
        self.emit(CoreEvent::ApprovalDecided {
            approval_id,
            action_id,
            allow,
        });
        self.approvals.insert(approval_id, approval.clone());
        self.outbox_changes.approvals.push(approval);
        let mut sink = Vec::new();
        let moved = if allow {
            self.transition(action_id, Transition::MarkReady, &mut sink)
                .is_ok()
        } else {
            self.transition(action_id, Transition::Reject, &mut sink)
                .is_ok()
        };
        let now = self.now();
        if moved {
            if allow {
                // The action's clock starts again with the user's answer: it was
                // waiting for them, not for a permit.
                if let Some(action) = self.actions.get_mut(&action_id) {
                    action.preconditions.expires_at_mono_ns =
                        now.saturating_add(Self::ms(self.config.action_ttl_ms));
                    action.updated_mono_ns = now;
                }
            } else {
                self.fail(action_id, ActionFailure::new(FailureCode::ApprovalDenied));
            }
            self.push_action(action_id);
        }
        self.commit(sink);
        if moved {
            if allow {
                self.ready_queue.push_back(action_id);
                self.set_task_state(TaskState::Planning);
                self.schedule_ms(
                    TimerEvent::ActionExpiry { action_id },
                    self.config.action_ttl_ms,
                );
            } else {
                self.set_task_state(TaskState::Observing);
            }
        }
    }

    fn begin_shutdown(&mut self) {
        if self.shutdown_pending || self.shutdown {
            return;
        }
        self.advance_generation("shutdown");
        self.cancel_undispatched(FailureCode::GateClosed);
        self.session.lifecycle = SessionLifecycle::Stopping;
        self.push_session();
        let _ = self.running.send(false);
        // Every piece of shared input state the agent changed is put back. The
        // executor reports what it restored; what it cannot is left open for the next boot.
        if !self.restore_all() {
            self.shutdown = true;
            return;
        }
        self.shutdown_pending = true;
        self.schedule_ms(TimerEvent::ShutdownTimeout, SHUTDOWN_RESTORE_TIMEOUT_MS);
    }
}

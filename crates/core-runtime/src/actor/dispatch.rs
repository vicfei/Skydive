//! What reaches the desktop: permits, the executor's reports, the observation
//! that follows, and the timers that keep none of it waiting forever
//! (design §7.7, §7.8, §11.3).

use super::{CoreActor, PendingDurable, RestoreTarget};
use crate::gate::GateRefusal;
use crate::ingress::{ExecutorEvent, ExecutorOrder, TimerEvent};
use skydive_action::Transition;
use skydive_desktop::{check_effect, CapturedFrame, EffectCheck};
use skydive_protocol::*;
use skydive_storage::ProjectionChanges;
use skydive_telemetry::{Counter, Metric};
use std::collections::BTreeSet;

impl CoreActor {
    /// Takes the next ready action, if the core has room for one.
    ///
    /// One action is in flight at a time from its permit to the end of its
    /// observation: what an action changed decides where the next one may aim.
    pub(super) fn maybe_dispatch_next(&mut self) {
        if self.in_flight.is_some()
            || !self.gate.is_accepting()
            || self.session.degraded_mode != DegradedMode::Normal
            || self.storage_unavailable
        {
            return;
        }
        while let Some(action_id) = self.ready_queue.front().copied() {
            let Some(action) = self.actions.get(&action_id) else {
                self.ready_queue.pop_front();
                continue;
            };
            if action.state != ActionState::Ready {
                self.ready_queue.pop_front();
                continue;
            }
            if action.context.generation != self.session.generation {
                // nothing of a generation the user has moved past may be dispatched, whatever else says
                self.ready_queue.pop_front();
                let mut sink = Vec::new();
                if self
                    .transition(action_id, Transition::Cancel, &mut sink)
                    .is_ok()
                {
                    self.fail(action_id, ActionFailure::new(FailureCode::GenerationStale));
                    self.push_action(action_id);
                }
                self.commit(sink);
                self.observations.remove(&action_id);
                continue;
            }
            if self.now() >= action.preconditions.expires_at_mono_ns {
                self.ready_queue.pop_front();
                self.expire_action(action_id);
                continue;
            }
            if action.context.basis_source == ActionBasisSource::AdapterInferred {
                // the model never said which frame it reasoned about: look at the screen again first
                if !self.awaiting_pre_frame.contains(&action_id) {
                    self.awaiting_pre_frame.insert(action_id);
                    self.request_capture(CaptureCause::BeforeActionDispatch, Some(action_id));
                }
                return;
            }
            self.ready_queue.pop_front();
            self.begin_dispatch(action_id);
            return;
        }
    }

    /// Creates the permit, opens the ledger entries and moves the action to
    /// `Dispatching`, all in one durable transaction. The permit is handed to
    /// the executor only once storage has acknowledged that transaction.
    pub(super) fn begin_dispatch(&mut self, action_id: ActionId) {
        let now = self.now();
        let Some(action) = self.actions.get(&action_id).cloned() else {
            return;
        };
        // The final checks, before any permit exists (design §7.7): text and
        // keys may only go where they were classified to go. If focus has moved
        // since, the evidence no longer says what this action would hit.
        if let Some(expected) = action.preconditions.expected_focus_id.clone() {
            let focused_now = self
                .latest_frame
                .as_ref()
                .and_then(|meta| meta.window_snapshot.focus_id.clone());
            if focused_now.as_deref() != Some(expected.as_str()) {
                self.refuse_before_permit(action_id, "focus moved since the action was classified");
                return;
            }
        }
        let plan = skydive_desktop::plan(&action.kind);
        let touches: BTreeSet<InputStateKind> = plan
            .iter()
            .flat_map(|sub_op| sub_op.touches.iter().cloned())
            .collect();
        let entries: Vec<InputStateEntry> = touches
            .into_iter()
            .map(|kind| {
                self.ledger_seq += 1;
                InputStateEntry {
                    session_id: self.session.session_id,
                    entry_seq: self.ledger_seq,
                    action_id,
                    kind,
                    previous: None,
                    written_mono_ns: now,
                    restored_mono_ns: None,
                }
            })
            .collect();
        let permit = DispatchPermit {
            permit_id: PermitId::new(),
            action_id,
            session_id: self.session.session_id,
            task_id: action.context.task_id,
            generation: action.context.generation,
            model_epoch: action.context.model_epoch,
            action_hash: action.action_hash,
            issued_mono_ns: now,
            expires_mono_ns: now.saturating_add(Self::ms(self.config.permit_ttl_ms)),
        };

        // Everything not yet persisted goes into the same transaction as the
        // permit, so the record is never ahead of the log.
        let mut sink = std::mem::take(&mut self.outbox);
        let mut changes = std::mem::take(&mut self.outbox_changes);
        let own_from = sink.len();
        let own_actions_from = changes.actions.len();
        let own_opened_from = changes.ledger_opened.len();
        self.emit_into(
            &mut sink,
            CoreEvent::DispatchPermitIssued {
                action_id,
                permit_id: permit.permit_id,
            },
        );
        for entry in &entries {
            self.emit_into(
                &mut sink,
                CoreEvent::InputStateOpened {
                    action_id,
                    entry: entry.kind.clone(),
                },
            );
        }
        if self
            .transition(action_id, Transition::IssuePermit, &mut sink)
            .is_err()
        {
            self.outbox = sink;
            self.outbox_changes = changes;
            return;
        }
        if let Some(observation) = self.observations.get_mut(&action_id) {
            observation.permit_issued_mono_ns = Some(now);
        }
        changes.actions.push(self.actions[&action_id].clone());
        changes.ledger_opened.extend(entries.iter().cloned());
        self.ledger.extend(entries);

        let own_events = sink.split_off(own_from);
        let own_opened = changes.ledger_opened.split_off(own_opened_from);
        let own_actions = changes.actions.split_off(own_actions_from);
        self.write_tag += 1;
        let tag = self.write_tag;
        self.durable_pending.insert(
            tag,
            PendingDurable {
                action_id,
                permit,
                prefix_events: sink,
                prefix_changes: changes,
                own_events,
                own_changes: ProjectionChanges {
                    actions: own_actions,
                    ledger_opened: own_opened,
                    ..Default::default()
                },
                audit_started_mono_ns: now,
                with_storage: false,
                cancelled: false,
            },
        );
        if self.send_durable(tag).is_err() {
            self.arm_storage_retry();
        }
    }

    /// An action that cannot be dispatched as it stands, before a permit exists.
    fn refuse_before_permit(&mut self, action_id: ActionId, detail: &str) {
        let mut sink = Vec::new();
        if self
            .transition(action_id, Transition::Reject, &mut sink)
            .is_ok()
        {
            self.fail(
                action_id,
                ActionFailure::with_detail(FailureCode::PreconditionFailed, detail),
            );
            self.push_action(action_id);
            self.set_task_state(TaskState::Observing);
        }
        self.commit(sink);
        self.observations.remove(&action_id);
    }

    fn expire_action(&mut self, action_id: ActionId) {
        let mut sink = Vec::new();
        if self
            .transition(action_id, Transition::Expire, &mut sink)
            .is_ok()
        {
            self.fail(action_id, ActionFailure::new(FailureCode::Expired));
            self.push_action(action_id);
        }
        self.commit(sink);
        self.observations.remove(&action_id);
    }

    pub(super) fn on_executor(&mut self, event: ExecutorEvent) {
        let now = self.now();
        match event {
            // L2 happened: the first OS call was about to run when this was sent.
            ExecutorEvent::Started {
                action_id,
                at_mono_ns,
                ..
            } => {
                if let Some(action) = self.actions.get_mut(&action_id) {
                    action.dispatch_started_mono_ns = Some(at_mono_ns);
                    action.updated_mono_ns = now;
                }
                self.push_action(action_id);
                self.emit(CoreEvent::DispatchStarted { action_id });
                if let Some(issued) = self
                    .observations
                    .get(&action_id)
                    .and_then(|observation| observation.permit_issued_mono_ns)
                {
                    self.telemetry
                        .record_ns(Metric::PermitToL2, issued, at_mono_ns);
                }
                if let Some(proposed) = self.proposed_at.get(&action_id) {
                    self.telemetry
                        .record_ns(Metric::ProposalToDispatch, *proposed, at_mono_ns);
                }
                if let Some(origin) = self.action_origin.get(&action_id) {
                    self.telemetry
                        .record_ns(Metric::VisualReaction, *origin, at_mono_ns);
                }
            }
            // The final checks refused the permit. Nothing reached the OS.
            ExecutorEvent::Refused {
                action_id,
                refusal,
                detail,
                ..
            } => {
                let code = match refusal {
                    GateRefusal::Closed => FailureCode::GateClosed,
                    GateRefusal::StaleGeneration => FailureCode::GenerationStale,
                    GateRefusal::StaleModelEpoch => FailureCode::ModelEpochStale,
                    GateRefusal::Expired => FailureCode::Expired,
                };
                // A refusal is for an action in `Dispatching`, and the one way out of
                // there without an OS call is Cancel (design §7.6): for an expired
                // permit too, which `Expire` is not a legal step for.
                self.telemetry.bump(Counter::PermitsRefused);
                self.emit(CoreEvent::PermitRefused {
                    action_id,
                    reason: detail.clone(),
                });
                let mut sink = Vec::new();
                if self
                    .transition(action_id, Transition::Cancel, &mut sink)
                    .is_ok()
                {
                    self.fail(action_id, ActionFailure::with_detail(code, detail));
                    self.push_action(action_id);
                    // nothing reached the OS: the entries are settled without a restore
                    self.close_ledger_of(action_id, &mut sink);
                }
                self.commit(sink);
                self.in_flight = None;
                self.observations.remove(&action_id);
                self.set_task_state(TaskState::Observing);
            }
            // L3: the last OS call returned.
            ExecutorEvent::Completed {
                action_id,
                started_mono_ns,
                completed_mono_ns,
                ..
            } => {
                if let Some(action) = self.actions.get_mut(&action_id) {
                    action.dispatch_started_mono_ns = Some(started_mono_ns);
                    action.dispatched_mono_ns = Some(completed_mono_ns);
                    action.updated_mono_ns = now;
                }
                self.push_action(action_id);
                self.emit(CoreEvent::DispatchCompleted { action_id });
                let mut sink = Vec::new();
                if self
                    .transition(action_id, Transition::Complete, &mut sink)
                    .is_ok()
                {
                    self.push_action(action_id);
                    // the action's own release sub-operations ran: the state they described is back
                    self.close_ledger_of(action_id, &mut sink);
                }
                let has_os_effect = self
                    .actions
                    .get(&action_id)
                    .is_some_and(|action| action.kind.has_os_side_effect());
                self.commit(sink);
                if has_os_effect {
                    self.set_task_state(TaskState::WaitingForObservation);
                    self.request_capture(CaptureCause::AfterActionDispatch, Some(action_id));
                    self.schedule_ms(
                        TimerEvent::ObservationTimeout { action_id },
                        self.config.observation_timeout_ms,
                    );
                } else {
                    // nothing to observe: decide right away
                    self.settle_without_observation(action_id);
                }
            }
            ExecutorEvent::Failed {
                action_id, failure, ..
            } => {
                let mut sink = Vec::new();
                if self
                    .transition(action_id, Transition::Fail, &mut sink)
                    .is_ok()
                {
                    self.fail(action_id, failure);
                    self.push_action(action_id);
                }
                self.commit(sink);
                // some sub-operations may have run: whatever they hold is put back
                self.restore_ledger_of(action_id);
                self.in_flight = None;
                self.observations.remove(&action_id);
                self.set_task_state(TaskState::Observing);
            }
            ExecutorEvent::Restored { kinds, at_mono_ns } => {
                // the report answers the oldest outstanding restore order
                let target = self.restore_queue.pop_front();
                let mut settled = Vec::new();
                for entry in &mut self.ledger {
                    if entry.restored_mono_ns.is_some() || !kinds.contains(&entry.kind) {
                        continue;
                    }
                    let covered = match target {
                        Some(RestoreTarget::One(action_id)) => entry.action_id == action_id,
                        Some(RestoreTarget::All) => true,
                        None => false,
                    };
                    if covered {
                        entry.restored_mono_ns = Some(at_mono_ns);
                        settled.push(entry.clone());
                    }
                }
                let mut sink = Vec::new();
                for entry in &settled {
                    self.emit_into(
                        &mut sink,
                        CoreEvent::InputStateRestored {
                            action_id: entry.action_id,
                            entry: entry.kind.clone(),
                        },
                    );
                }
                self.outbox_changes.ledger_restored.extend(settled);
                self.commit(sink);
            }
            ExecutorEvent::Died { .. } => {
                // The executor is gone. The core cannot know what reached the OS; the
                // action stays `Dispatching` and recovery will make it `Unknown`.
                for pending in self.durable_pending.values_mut() {
                    pending.cancelled = true;
                }
                self.degrade(DegradedMode::SafeStopped);
                self.set_task_state(TaskState::PausedByUser);
            }
        }
    }

    /// Orders the executor to put back what one action still holds.
    fn restore_ledger_of(&mut self, action_id: ActionId) {
        let open: Vec<InputStateEntry> = self
            .ledger
            .iter()
            .filter(|entry| entry.action_id == action_id && entry.is_open())
            .cloned()
            .collect();
        if open.is_empty() {
            return;
        }
        let _ = self.executor.send(ExecutorOrder::Restore { entries: open });
        self.restore_queue.push_back(RestoreTarget::One(action_id));
    }

    /// An action that touched nothing: there is no effect to check. It still
    /// walks through observation, so the log shows that it was looked at.
    fn settle_without_observation(&mut self, action_id: ActionId) {
        let done = self
            .actions
            .get(&action_id)
            .and_then(|action| match &action.kind {
                ActionKind::Done { summary } => Some(summary.clone()),
                _ => None,
            });
        // Who says the task is done decides what the evidence is (design §5.7):
        // the policy that takes the model's word, or the user, without whose
        // Allow a done action does not get here under the default policy (§8.4).
        let evidence = match (&done, self.config.accept_model_claimed_success) {
            (Some(summary), true) => Some(SuccessEvidence::ModelClaimed {
                model_epoch: self.session.model_epoch,
                frame_id: self.latest_frame.as_ref().map(|meta| meta.frame_id),
                summary: summary.clone(),
            }),
            (Some(summary), false) => {
                let by_the_user = self
                    .actions
                    .get(&action_id)
                    .and_then(|action| action.approval_id)
                    .and_then(|approval_id| self.approvals.get(&approval_id))
                    .is_some_and(|approval| {
                        approval.decision == ApprovalDecision::Allowed
                            && approval.decision_source == Some(DecisionSource::User)
                    });
                by_the_user.then(|| SuccessEvidence::UserConfirmed {
                    summary: summary.clone(),
                })
            }
            // nothing else that touches nothing is a success
            (None, _) => None,
        };
        let succeeded = evidence.is_some();
        let mut sink = Vec::new();
        let mut recorded = false;
        if self
            .transition(action_id, Transition::RequestObservation, &mut sink)
            .is_ok()
        {
            self.emit_into(
                &mut sink,
                CoreEvent::ObservationCompleted {
                    action_id,
                    frame_id: self.latest_frame.as_ref().map(|meta| meta.frame_id),
                },
            );
            let step = if succeeded {
                Transition::RecordEvidence
            } else {
                Transition::MarkObserved
            };
            recorded = self.transition(action_id, step, &mut sink).is_ok();
        }
        if recorded {
            if let Some(evidence) = evidence {
                if let Some(action) = self.actions.get_mut(&action_id) {
                    action.success_evidence = Some(evidence.clone());
                }
                self.complete_task(evidence, &mut sink);
            }
            self.push_action(action_id);
        }
        self.close_ledger_of(action_id, &mut sink);
        self.commit(sink);
        self.in_flight = None;
        self.observations.remove(&action_id);
        self.set_task_state(TaskState::Observing);
    }

    /// Compares the frames around an action with the effect the model declared
    /// it expected. What was merely seen is `Observed`, never `Succeeded` (design §5.7).
    pub(super) fn complete_observation(&mut self, action_id: ActionId, post: &CapturedFrame) {
        let Some(action) = self.actions.get(&action_id).cloned() else {
            return;
        };
        if !matches!(
            action.state,
            ActionState::Dispatched | ActionState::Observing
        ) {
            return;
        }
        let Some(completed_at) = action.dispatched_mono_ns else {
            return;
        };
        // a frame from before the OS calls returned cannot say anything about the action's effect
        if post.meta.captured_mono_ns < completed_at {
            return;
        }
        let started_at = action.dispatch_started_mono_ns.unwrap_or(completed_at);
        let mut sink = Vec::new();
        if action.state == ActionState::Dispatched {
            let _ = self.transition(action_id, Transition::RequestObservation, &mut sink);
        }
        let expected = self
            .observations
            .remove(&action_id)
            .and_then(|observation| observation.expected);
        let pre = self.frame_before(&action, started_at);
        let outcome = match (&expected, &pre) {
            (Some(effect), Some(pre)) => match check_effect(effect, pre, post) {
                EffectCheck::Holds => Outcome::Succeeded(effect.clone()),
                EffectCheck::DoesNotHold => Outcome::Failed("the expected effect did not hold"),
                EffectCheck::Undecidable => Outcome::Observed,
            },
            // nothing was declared, or there is no "before" to compare with
            _ => Outcome::Observed,
        };
        self.emit_into(
            &mut sink,
            CoreEvent::ObservationCompleted {
                action_id,
                frame_id: Some(post.meta.frame_id),
            },
        );
        match outcome {
            Outcome::Succeeded(effect) => {
                if self
                    .transition(action_id, Transition::RecordEvidence, &mut sink)
                    .is_ok()
                {
                    let evidence = SuccessEvidence::MachineChecked {
                        expected: effect,
                        post_frame_id: post.meta.frame_id,
                    };
                    if let Some(action) = self.actions.get_mut(&action_id) {
                        action.post_frame_id = Some(post.meta.frame_id);
                        action.success_evidence = Some(evidence.clone());
                    }
                    self.push_action(action_id);
                    if matches!(action.kind, ActionKind::Done { .. }) {
                        self.complete_task(evidence, &mut sink);
                    }
                }
            }
            Outcome::Failed(detail) => {
                if self
                    .transition(action_id, Transition::Fail, &mut sink)
                    .is_ok()
                {
                    self.fail(
                        action_id,
                        ActionFailure::with_detail(FailureCode::PreconditionFailed, detail),
                    );
                    self.push_action(action_id);
                }
            }
            Outcome::Observed => {
                if self
                    .transition(action_id, Transition::MarkObserved, &mut sink)
                    .is_ok()
                {
                    self.push_action(action_id);
                }
            }
        }
        // every ledger entry of a settled action is closed
        self.close_ledger_of(action_id, &mut sink);
        self.commit(sink);
        self.in_flight = None;
        self.set_task_state(TaskState::Observing);
    }

    /// The frame the action was bound to, or else the newest one from before its OS calls began.
    fn frame_before(&self, action: &Action, started_at: u64) -> Option<CapturedFrame> {
        if let Some(basis) = action.context.base_frame_id.and_then(|id| {
            self.recent_frames
                .iter()
                .find(|frame| frame.meta.frame_id == id)
        }) {
            return Some(basis.clone());
        }
        // Strictly before the OS calls began. A frame from that instant or later
        // is not a "before": on a paused clock the action's own after-dispatch
        // frame is taken in the same moment, and it already shows the effect.
        self.recent_frames
            .iter()
            .filter(|frame| frame.meta.captured_mono_ns < started_at)
            .max_by_key(|frame| frame.meta.captured_mono_ns)
            .cloned()
    }

    pub(super) fn on_timer(&mut self, timer: TimerEvent) {
        match timer {
            TimerEvent::ActionExpiry { action_id } => {
                // An action waiting for the user's answer is not expired by its own clock:
                // the approval's is the one that runs (design §8.4), and it starts again after the answer.
                let expired = self.actions.get(&action_id).is_some_and(|action| {
                    !action.state.is_terminal()
                        && !matches!(
                            action.state,
                            ActionState::Dispatching | ActionState::AwaitingApproval
                        )
                        && self.now() >= action.preconditions.expires_at_mono_ns
                });
                if expired {
                    self.expire_action(action_id);
                }
            }
            TimerEvent::ApprovalExpiry { approval_id } => self.expire_approval(approval_id),
            TimerEvent::ObservationTimeout { action_id } => self.give_up_observation(action_id),
            TimerEvent::StorageRetry => {
                self.storage_retry_armed = false;
                // the oldest dispatch transaction that has not reached storage yet goes first
                let tags: Vec<u64> = self.durable_pending.keys().copied().collect();
                for tag in tags {
                    if self.send_durable(tag).is_err() {
                        self.arm_storage_retry();
                        break;
                    }
                }
                self.flush();
            }
            TimerEvent::ShutdownTimeout => {}
        }
    }

    /// Nobody answered in time: nothing is approved by waiting.
    fn expire_approval(&mut self, approval_id: ApprovalId) {
        let Some(mut approval) = self.approvals.get(&approval_id).cloned() else {
            return;
        };
        if approval.decision != ApprovalDecision::Pending || self.now() < approval.expires_mono_ns {
            return;
        }
        let action_id = approval.action_id;
        approval.decision = ApprovalDecision::Denied;
        approval.decided_mono_ns = Some(self.now());
        approval.decision_source = Some(DecisionSource::Policy);
        self.emit(CoreEvent::ApprovalDecided {
            approval_id,
            action_id,
            allow: false,
        });
        self.approvals.insert(approval_id, approval.clone());
        self.outbox_changes.approvals.push(approval);
        let mut sink = Vec::new();
        if self
            .transition(action_id, Transition::Expire, &mut sink)
            .is_ok()
        {
            self.fail(action_id, ActionFailure::new(FailureCode::ApprovalExpired));
            self.push_action(action_id);
        }
        self.commit(sink);
        self.set_task_state(TaskState::Observing);
    }

    /// No frame arrived in time. The effect is honestly unknown, never a success.
    fn give_up_observation(&mut self, action_id: ActionId) {
        let waiting = self.actions.get(&action_id).is_some_and(|action| {
            matches!(
                action.state,
                ActionState::Dispatched | ActionState::Observing
            )
        });
        if !waiting {
            return;
        }
        let mut sink = Vec::new();
        if self.actions[&action_id].state == ActionState::Dispatched {
            let _ = self.transition(action_id, Transition::RequestObservation, &mut sink);
        }
        if self
            .transition(action_id, Transition::EffectUndetermined, &mut sink)
            .is_ok()
        {
            self.fail(
                action_id,
                ActionFailure::new(FailureCode::ObservationTimeout),
            );
            self.push_action(action_id);
        }
        self.commit(sink);
        self.in_flight = None;
        self.observations.remove(&action_id);
        self.set_task_state(TaskState::Observing);
    }
}

/// How an observation ended.
enum Outcome {
    Succeeded(ExpectedEffect),
    Failed(&'static str),
    Observed,
}

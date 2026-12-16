//! What the model proposes, and what the core makes of it (design §5.6, §6, §7).
//!
//! The model only ever suggests. Everything here is the core deciding on its
//! own whether a suggestion becomes an action, and what it is allowed to touch.

use super::{CoreActor, PendingObservation, PROBE_BUDGET};
use crate::ingress::{ModelEvent, TimerEvent};
use skydive_action::{
    action_hash, bind_kind, classify, dedupe_key, target_pixel, validate, Transition,
};
use skydive_desktop::CapturedFrame;
use skydive_protocol::*;
use skydive_telemetry::{Counter, Metric};

/// Distinct proposals remembered for duplicate detection.
const DEDUPE_CAP: usize = 4_096;

impl CoreActor {
    pub(super) async fn on_model(&mut self, event: ModelEvent) {
        match event {
            ModelEvent::Capabilities {
                connection,
                capabilities,
            } => self.on_model_capabilities(&connection, capabilities),
            ModelEvent::InvalidProposal {
                proposal_id,
                reason,
                ..
            } => {
                self.telemetry.bump(Counter::ProposalsRejected);
                self.emit(CoreEvent::ProposalRejected {
                    proposal_id,
                    reason,
                });
            }
            ModelEvent::Proposal {
                proposal,
                connection,
                received_mono_ns,
                inferred_frame,
            } => {
                self.on_proposal(proposal, connection, received_mono_ns, inferred_frame)
                    .await;
            }
            ModelEvent::CompletionClaim {
                summary, frame_id, ..
            } => self.on_completion_claim(summary, frame_id),
            ModelEvent::Disconnected {
                connection_id,
                reason,
            } => {
                // a stale connection closing says nothing about the current one
                let is_current = self
                    .model_connection
                    .as_ref()
                    .is_some_and(|current| current.connection_id == connection_id);
                if is_current {
                    self.on_gateway_closed(&reason);
                }
            }
            ModelEvent::ProtocolViolation {
                connection_id,
                detail,
            } => {
                // whoever it was, a model peer that sent what a model may not goes on record
                self.emit(CoreEvent::ErrorRaised {
                    code: format!("protocol_violation: model: {detail}"),
                    severity: Severity::Error,
                });
                let is_current = self
                    .model_connection
                    .as_ref()
                    .is_some_and(|current| current.connection_id == connection_id);
                if is_current {
                    self.on_gateway_closed("protocol violation");
                }
            }
            ModelEvent::GatewayClosed { reason } => self.on_gateway_closed(&reason),
        }
    }

    fn on_model_capabilities(
        &mut self,
        connection: &ConnectionIdentity,
        capabilities: ModelCapabilities,
    ) {
        let is_new = self
            .model_connection
            .as_ref()
            .map(|current| current.connection_id)
            != Some(connection.connection_id);
        if is_new {
            // I11: a new connection is a new epoch. Nothing proposed on the old one stays valid.
            self.advance_model_epoch("model connection accepted");
        }
        // from here on the connection speaks for the epoch the core has just assigned
        let connection = ConnectionIdentity {
            model_epoch: self.session.model_epoch,
            ..connection.clone()
        };
        self.emit(CoreEvent::ModelConnectionAccepted {
            connection_id: connection.connection_id,
            model_epoch: connection.model_epoch,
        });
        // max_model_fps is a ceiling, and the model's own is the lower one (design §5.5)
        let ceiling = match capabilities.max_video_fps {
            Some(capacity) if capacity > 0.0 => self.config.max_model_fps.min(capacity),
            _ => self.config.max_model_fps,
        };
        self.scheduler.set_max_fps(ceiling);
        self.model_connected = true;
        self.model_capabilities = Some(capabilities);
        self.model_connection = Some(connection);
        // the model has not seen the screen in this epoch yet
        self.request_capture(CaptureCause::ModelRequested, None);
    }

    fn advance_model_epoch(&mut self, reason: &str) {
        let old = self.session.model_epoch.0;
        let new = ModelEpoch(old + 1);
        self.session.model_epoch = new;
        self.gate.set_model_epoch(new);
        self.emit(CoreEvent::ModelEpochAdvanced {
            old,
            new: new.0,
            reason: reason.to_owned(),
        });
        // proposals and undispatched actions of the old epoch are invalid
        self.cancel_undispatched(FailureCode::ModelEpochStale);
        // the next model starts its view of the screen over
        self.scheduler.reset();
    }

    fn on_gateway_closed(&mut self, reason: &str) {
        self.model_connected = false;
        self.model_capabilities = None;
        self.model_connection = None;
        self.advance_model_epoch(reason);
        if self.in_flight.is_none() {
            self.set_task_state(TaskState::Observing);
        }
    }

    /// The model says the task is done. That is a claim, and a claim ends an
    /// action only where the policy accepts model-claimed success (design §5.7).
    fn on_completion_claim(&mut self, summary: String, frame_id: Option<FrameId>) {
        let observing = self.in_flight.filter(|action_id| {
            self.actions
                .get(action_id)
                .is_some_and(|action| action.state == ActionState::Observing)
        });
        if !self.config.accept_model_claimed_success || observing.is_none() {
            self.telemetry.bump(Counter::ProposalsRejected);
            self.emit(CoreEvent::ProposalRejected {
                proposal_id: "completion-claim".to_owned(),
                reason: "a model's claim of success is not accepted here".to_owned(),
            });
            return;
        }
        let action_id = observing.unwrap_or_default();
        let mut sink = Vec::new();
        if self
            .transition(action_id, Transition::RecordEvidence, &mut sink)
            .is_ok()
        {
            let evidence = SuccessEvidence::ModelClaimed {
                model_epoch: self.session.model_epoch,
                frame_id,
                summary,
            };
            if let Some(action) = self.actions.get_mut(&action_id) {
                action.success_evidence = Some(evidence.clone());
            }
            self.push_action(action_id);
            self.emit_into(
                &mut sink,
                CoreEvent::ObservationCompleted {
                    action_id,
                    frame_id,
                },
            );
            self.complete_task(evidence, &mut sink);
        }
        self.close_ledger_of(action_id, &mut sink);
        self.commit(sink);
        self.in_flight = None;
        self.observations.remove(&action_id);
        self.set_task_state(TaskState::Observing);
    }

    async fn on_proposal(
        &mut self,
        proposal: ProposedAction,
        connection: ConnectionIdentity,
        received_mono_ns: u64,
        inferred_frame: Option<FrameId>,
    ) {
        let proposal_id = proposal.proposal_id.clone();

        // I11: the epoch is a property of the connection a proposal arrived on.
        // Identity is settled before anything else about the proposal is looked at.
        let on_current_connection = self
            .model_connection
            .as_ref()
            .is_some_and(|current| current.connection_id == connection.connection_id);
        if !on_current_connection {
            self.reject_proposal(
                &proposal_id,
                "the proposal arrived on a connection that is not the current model connection"
                    .to_owned(),
            );
            return;
        }
        if connection.model_epoch != self.session.model_epoch {
            self.reject_proposal(
                &proposal_id,
                format!(
                    "the proposal arrived on model epoch {}, the session is on {}",
                    connection.model_epoch, self.session.model_epoch
                ),
            );
            return;
        }
        if !self.gate.is_accepting() {
            self.reject_proposal(&proposal_id, "the gate is closed".to_owned());
            return;
        }
        let active_task = self
            .task
            .clone()
            .filter(|task| task.generation == self.session.generation && !task.state.is_terminal());
        let Some(task) = active_task else {
            self.reject_proposal(&proposal_id, "there is no active task".to_owned());
            return;
        };
        if let Err(failure) = validate(&proposal, &self.config.limits, &self.config.keys) {
            let detail = failure.detail.unwrap_or_default();
            self.reject_proposal(&proposal_id, format!("schema: {detail}"));
            return;
        }

        // the basis frame, and where the basis came from (design §5.6)
        let (base_frame_id, basis_source, max_age_ms) = match proposal.basis {
            ProposalBasis::DeclaredFrame(frame_id) => (
                Some(frame_id),
                ActionBasisSource::ModelDeclared,
                self.config.max_basis_age_ms,
            ),
            ProposalBasis::NonVisual(_) => (
                None,
                ActionBasisSource::NonVisualCommand,
                self.config.max_basis_age_ms,
            ),
            ProposalBasis::Unspecified => {
                if let Some(frame_id) = inferred_frame {
                    (
                        Some(frame_id),
                        ActionBasisSource::AdapterInferred,
                        self.config.max_inferred_basis_age_ms,
                    )
                } else {
                    self.reject_proposal(
                        &proposal_id,
                        "the proposal names no basis and the gateway could not infer one"
                            .to_owned(),
                    );
                    return;
                }
            }
        };
        let basis_frame = match self.basis_frame(base_frame_id, received_mono_ns, max_age_ms) {
            Ok(frame) => frame,
            Err(reason) => {
                self.reject_proposal(&proposal_id, reason);
                return;
            }
        };
        let Ok(kind) = bind_kind(&proposal.kind, &basis_frame.meta) else {
            self.reject_proposal(
                &proposal_id,
                "the target of the proposal cannot be bound to its frame".to_owned(),
            );
            return;
        };

        // independent risk classification, with semantic evidence when there is any (design §7.5)
        let semantic = {
            let window = &basis_frame.meta.window_snapshot;
            let probe = &self.probe;
            let lookup = async {
                match target_pixel(&kind) {
                    // the action aims somewhere: what is under that point?
                    Some(point) => probe.hit_test(window, point).await,
                    // text and keys go to whatever has focus: what is that?
                    None if kind.has_os_side_effect() => probe.focused_control(window).await,
                    None => None,
                }
            };
            match tokio::time::timeout(PROBE_BUDGET, lookup).await {
                Ok(Some(info)) => Some((info, self.probe.provider_name())),
                _ => None,
            }
        };
        let classification = classify(
            &kind,
            &basis_frame.meta.window_snapshot,
            semantic.as_ref().map(|(info, provider)| (info, *provider)),
            &self.config.risk,
        );
        match classification.risk {
            RiskLevel::Prohibited => {
                self.reject_proposal(
                    &proposal_id,
                    format!("the action is {}", classification.risk),
                );
                return;
            }
            RiskLevel::Unknown => {
                // the core will not guess: the task is blocked and nothing else is
                // accepted until the user has looked at it
                self.reject_proposal(
                    &proposal_id,
                    "the core cannot tell what this action would hit".to_owned(),
                );
                self.set_task_state(TaskState::BlockedBySafety);
                self.degrade(DegradedMode::SafeStopped);
                return;
            }
            _ => {}
        }

        let now = self.now();
        let context = ActionContext {
            session_id: self.session.session_id,
            task_id: task.task_id,
            generation: self.session.generation,
            model_epoch: self.session.model_epoch,
            base_frame_id,
            basis_source,
            screen_config_id: basis_frame.meta.screen_config_id.clone(),
            connection_id: connection.connection_id,
            planner_id: proposal.planner_id.clone(),
        };
        let hash = action_hash(&kind, &context);
        let key = dedupe_key(&context, &kind, &hash);
        if self.dedupe.contains(&key) {
            self.reject_proposal(
                &proposal_id,
                "the same action was proposed again on the same basis".to_owned(),
            );
            return;
        }
        let summary = kind.summary();
        // The model's word that the task is done is a claim. Where the policy
        // does not take it (design §5.7), it is a question to the user (§8.4).
        let confirmation = match (&kind, self.config.accept_model_claimed_success) {
            (ActionKind::Done { summary }, false) => Some(summary.clone()),
            _ => None,
        };
        let ttl_ms = proposal
            .proposed_expiry_ms
            .unwrap_or(self.config.action_ttl_ms)
            .min(self.config.action_ttl_ms);
        let action = Action {
            action_id: ActionId::new(),
            proposal_id: proposal.proposal_id.clone(),
            context: context.clone(),
            preconditions: ActionPreconditions {
                session_id: context.session_id,
                task_id: context.task_id,
                generation: context.generation,
                model_epoch: context.model_epoch,
                base_frame_id,
                basis_source,
                screen_config_id: context.screen_config_id.clone(),
                expected_window_id: basis_frame.meta.window_snapshot.window_id,
                // text and keys were classified against what had focus then; they may only go there
                expected_focus_id: if kind.has_os_side_effect() && target_pixel(&kind).is_none() {
                    basis_frame.meta.window_snapshot.focus_id.clone()
                } else {
                    None
                },
                max_basis_age_ms: Some(max_age_ms),
                not_before_mono_ns: now,
                expires_at_mono_ns: now.saturating_add(Self::ms(ttl_ms)),
            },
            kind,
            risk: classification.risk,
            risk_evidence: classification.evidence,
            side_effect: classification.side_effect,
            state: ActionState::Proposed,
            action_hash: hash.clone(),
            dedupe_key: Some(key.clone()),
            approval_id: None,
            created_mono_ns: now,
            updated_mono_ns: now,
            dispatch_started_mono_ns: None,
            dispatched_mono_ns: None,
            post_frame_id: None,
            success_evidence: None,
            failure: None,
        };
        let action_id = action.action_id;
        if self.dedupe.len() >= DEDUPE_CAP {
            // a duplicate that far back is a new intention, not a stutter
            self.dedupe.clear();
        }
        self.dedupe.insert(key);
        self.proposed_at.insert(action_id, received_mono_ns);
        // from what the model saw to what it said
        self.telemetry.record_ns(
            Metric::ModelDecision,
            basis_frame.meta.captured_mono_ns,
            received_mono_ns,
        );
        if basis_frame.meta.cause == CaptureCause::BenchmarkStimulus {
            self.action_origin
                .insert(action_id, basis_frame.meta.captured_mono_ns);
        }
        self.emit(CoreEvent::ProposalReceived {
            proposal_id: proposal.proposal_id.clone(),
            action_id,
        });
        self.emit(CoreEvent::ActionCreated {
            action: action.clone(),
        });
        self.outbox_changes.actions.push(action.clone());
        self.actions.insert(action_id, action);
        self.observations.insert(
            action_id,
            PendingObservation {
                expected: proposal.expected_effect.clone(),
                permit_issued_mono_ns: None,
            },
        );

        let mut sink = Vec::new();
        if self
            .transition(action_id, Transition::Validate, &mut sink)
            .is_err()
        {
            self.commit(sink);
            return;
        }
        if classification.needs_approval || confirmation.is_some() {
            let summary = confirmation.as_ref().map_or(summary, |claim| {
                format!("The agent says the task is done: {claim}")
            });
            let approval_id = ApprovalId::new();
            let approval = Approval {
                approval_id,
                action_id,
                action_hash: hash,
                session_id: self.session.session_id,
                task_id: task.task_id,
                generation: self.session.generation,
                model_epoch: self.session.model_epoch,
                summary,
                requested_mono_ns: now,
                // A completion confirmation waits for the user: nothing is held while
                // it does, and nothing it refers to is used for anything else.
                expires_mono_ns: if confirmation.is_some() {
                    u64::MAX
                } else {
                    now.saturating_add(Self::ms(self.config.approval_ttl_ms))
                },
                decision: ApprovalDecision::Pending,
                decided_mono_ns: None,
                decision_source: None,
            };
            self.approvals.insert(approval_id, approval.clone());
            self.outbox_changes.approvals.push(approval);
            if let Some(action) = self.actions.get_mut(&action_id) {
                action.approval_id = Some(approval_id);
            }
            self.emit_into(
                &mut sink,
                CoreEvent::ApprovalRequested {
                    approval_id,
                    action_id,
                },
            );
            let _ = self.transition(action_id, Transition::NeedApproval, &mut sink);
            if confirmation.is_none() {
                self.schedule_ms(
                    TimerEvent::ApprovalExpiry { approval_id },
                    self.config.approval_ttl_ms,
                );
            }
            self.push_action(action_id);
            self.commit(sink);
            self.set_task_state(TaskState::WaitingForApproval);
        } else {
            let _ = self.transition(action_id, Transition::MarkReady, &mut sink);
            self.push_action(action_id);
            self.commit(sink);
            self.ready_queue.push_back(action_id);
            self.set_task_state(TaskState::Planning);
        }
        self.schedule_ms(TimerEvent::ActionExpiry { action_id }, ttl_ms);
    }

    /// The frame a proposal rests on, checked for identity, epoch, age and
    /// whether the screen it shows still exists.
    fn basis_frame(
        &self,
        frame_id: Option<FrameId>,
        received_mono_ns: u64,
        max_age_ms: u64,
    ) -> Result<CapturedFrame, String> {
        let Some(frame_id) = frame_id else {
            // A non-visual action still binds to the newest frame, so that the
            // screen configuration is known. There is nothing to be stale about.
            return self
                .recent_frames
                .back()
                .cloned()
                .ok_or_else(|| "there is no frame to bind the action to".to_owned());
        };
        let Some((captured_mono_ns, epoch)) = self.frame_registry.get(&frame_id) else {
            return Err(format!("frame {frame_id} is not known to this session"));
        };
        if *epoch != self.session.model_epoch {
            return Err(format!("frame {frame_id} belongs to an old model epoch"));
        }
        let age_ms = received_mono_ns.saturating_sub(*captured_mono_ns) / 1_000_000;
        if age_ms > max_age_ms {
            return Err(format!(
                "frame {frame_id} is {age_ms} ms old; a basis may be at most {max_age_ms} ms old"
            ));
        }
        let Some(frame) = self
            .recent_frames
            .iter()
            .find(|frame| frame.meta.frame_id == frame_id)
            .cloned()
        else {
            return Err(format!(
                "frame {frame_id} is no longer held to bind the action to"
            ));
        };
        if self
            .latest_frame
            .as_ref()
            .is_some_and(|latest| latest.screen_config_id != frame.meta.screen_config_id)
        {
            return Err("the screen configuration changed after the frame was taken".to_owned());
        }
        Ok(frame)
    }

    /// A proposal that never became an action. The reason is logged, so a
    /// replay can explain a rejection and not only an acceptance (design §10.5).
    fn reject_proposal(&mut self, proposal_id: &str, reason: String) {
        self.telemetry.bump(Counter::ProposalsRejected);
        self.emit(CoreEvent::ProposalRejected {
            proposal_id: proposal_id.to_owned(),
            reason,
        });
    }
}

/**
 * The page's model is held to the same promises as the core it models: no
 * permit, no dispatch; Stop voids what has no permit and turns back a late
 * permit; an action past its last gate read runs through and is recorded; the
 * model's word that the task is done is a question to the user.
 */

import { describe, expect, it } from 'vitest';
import { PHASE_LABEL, SCRIPT, TERMINAL, SimCore, type Snapshot } from './core';

/** Virtual milliseconds, one at a time. */
function run(core: SimCore, ms: number) {
  for (let t = 0; t < ms; t += 1) core.tick(1);
}

function until(core: SimCore, done: (snap: Snapshot) => boolean, limitMs = 20000): Snapshot {
  for (let t = 0; t < limitMs; t += 1) {
    core.tick(1);
    const snap = core.snapshot();
    if (done(snap)) return snap;
  }
  throw new Error('the simulation never got there');
}

const everythingSettled = (snap: Snapshot) => snap.actions.length > 0 && snap.actions.every((action) => TERMINAL.has(action.phase));
const asking = (snap: Snapshot) => snap.approval !== null;
const completed = (snap: Snapshot) => snap.taskPhase === 'completed';
/** Runs the task up to its typing question, and allows it. */
function pastTyping(core: SimCore): Snapshot {
  core.startTask();
  const typing = until(core, asking);
  core.decide(typing.approval!.id, true);
  return until(core, (snap) => snap.actions.length === 4 && asking(snap));
}

/** The event names the Rust core writes (`CoreEvent::type_name`). */
const CORE_VOCABULARY = new Set([
  'session_started',
  'session_stopped',
  'task_created',
  'task_state_changed',
  'generation_advanced',
  'model_epoch_advanced',
  'model_connection_accepted',
  'media_gap_detected',
  'keyframe_dropped',
  'proposal_received',
  'proposal_rejected',
  'action_created',
  'action_state_changed',
  'approval_requested',
  'approval_decided',
  'dispatch_permit_issued',
  'permit_refused',
  'dispatch_started',
  'dispatch_completed',
  'observation_completed',
  'input_state_opened',
  'input_state_restored',
  'stop_requested',
  'takeover_detected',
  'user_speech_started',
  'user_speech_ended',
  'permission_changed',
  'policy_changed',
  'event_log_gap',
  'telemetry_window',
  'error_raised',
]);

/** The edges the action state machine allows among the states the model uses. */
const LEGAL_WALKS = new Set([
  'Proposed → Validated',
  'Validated → AwaitingApproval',
  'Validated → Ready',
  'AwaitingApproval → Ready',
  'AwaitingApproval → Rejected',
  'AwaitingApproval → Cancelled',
  'Ready → Dispatching',
  'Ready → Cancelled',
  'Dispatching → Dispatched',
  'Dispatching → Failed',
  'Dispatched → Observing',
  'Observing → Succeeded',
  'Observing → Observed',
]);

function checkLog(snap: Snapshot) {
  const seqs = snap.events.map((event) => event.seq);
  // newest first, every number used exactly once
  expect(seqs).toEqual(seqs.map((_, index) => seqs[0] - index));
  for (const event of snap.events) {
    expect(CORE_VOCABULARY.has(event.type), event.type).toBe(true);
    if (event.type === 'action_state_changed') {
      const walk = event.detail.slice(event.detail.indexOf('·') + 2);
      expect(LEGAL_WALKS.has(walk), walk).toBe(true);
    }
  }
}

describe('the model of the core', () => {
  it('runs the plan, checks each effect itself, and asks before it ends the task', () => {
    const core = new SimCore();
    core.startTask();
    const waiting = until(core, asking);
    expect(waiting.lampOn).toBe(true);
    expect(waiting.typed).toBe('');
    expect(waiting.approval).toMatchObject({ kind: 'action', risk: 'Medium' });
    core.decide(waiting.approval!.id, true);
    const asked = until(core, (snap) => snap.actions.length === 4 && asking(snap));
    expect(asked.actions.map((action) => action.phase)).toEqual(['succeeded', 'succeeded', 'observed', 'awaiting_approval']);
    expect(asked.typed).toBe('hello');
    expect(asked.actions[0].evidence).toMatch(/^MachineChecked/);
    expect(asked.actions[1].evidence).toMatch(/^MachineChecked/);
    // the model's word that the task is done is put to the user, in the model's words
    expect(asked.approval).toMatchObject({ kind: 'completion', id: asked.actions[3].id });
    expect(asked.approval!.claim).toContain('the lamp is on');
    expect(asked.taskPhase).toBe('waiting_for_approval');

    // it does not go stale, and nothing is touched while it waits
    run(core, 600_000);
    const still = core.snapshot();
    expect(still.actions[3].phase).toBe('awaiting_approval');
    expect(still.actions[3].started).toBe(false);
    expect(still.taskPhase).toBe('waiting_for_approval');

    // the user agrees: that, and only that, is what ends the task
    core.decide(still.approval!.id, true);
    const done = until(core, completed);
    expect(done.actions.map((action) => action.phase)).toEqual(['succeeded', 'succeeded', 'observed', 'succeeded']);
    expect(done.actions[3].evidence).toMatch(/^UserConfirmed/);
    expect(done).toMatchObject({ running: false, gateOpen: false });
    for (const metric of ['model_decision', 'proposal_to_dispatch', 'audit', 'permit_to_l2'] as const) {
      expect(done.latencies[metric].length, metric).toBe(SCRIPT.length);
    }
    // a complete task is neither stopped nor resumed into more work
    core.stop();
    core.resume();
    run(core, 120_000);
    const later = core.snapshot();
    expect(later).toMatchObject({ taskPhase: 'completed', running: false, generation: done.generation });
    expect(later.actions).toHaveLength(4);
    checkLog(later);
  });

  it('never types without an approval, however long it waits', () => {
    const core = new SimCore();
    core.startTask();
    until(core, asking);
    run(core, 120_000);
    const snap = core.snapshot();
    expect(snap.typed).toBe('');
    expect(snap.actions).toHaveLength(2);
    expect(snap.actions[1].phase).toBe('awaiting_approval');
    expect(snap.taskPhase).toBe('waiting_for_approval');
    expect(snap.actions[1].started).toBe(false);
  });

  it('treats a refusal as final and moves on', () => {
    const core = new SimCore();
    core.startTask();
    const waiting = until(core, asking);
    core.decide(waiting.approval!.id, false);
    // refused the typing, the model waits, then says the task is done
    const asked = until(core, (snap) => snap.actions.length === 4 && asking(snap));
    expect(asked.typed).toBe('');
    expect(asked.actions.map((action) => action.phase)).toEqual(['succeeded', 'rejected', 'observed', 'awaiting_approval']);
    expect(asked.actions[1]).toMatchObject({ failure: 'ApprovalDenied', started: false });
    checkLog(asked);
  });

  it('sends the model back when the user says the task is not done', () => {
    const core = new SimCore();
    const asked = pastTyping(core);
    expect(asked.approval!.kind).toBe('completion');
    core.decide(asked.approval!.id, false);

    // the model looks again, and says the same: asked again, as often as the user says no
    const again = until(core, (snap) => snap.actions.length === 5 && asking(snap));
    expect(again.actions[3]).toMatchObject({ phase: 'rejected', failure: 'ApprovalDenied', started: false });
    expect(again.actions[4]).toMatchObject({ phase: 'awaiting_approval', verb: 'Say' });
    expect(again.approval).toMatchObject({ kind: 'completion', id: again.actions[4].id });
    expect(again).toMatchObject({ taskPhase: 'waiting_for_approval', lampOn: true, typed: 'hello' });
    checkLog(again);

    core.decide(again.approval!.id, true);
    const done = until(core, completed);
    expect(done.actions[4].phase).toBe('succeeded');
    checkLog(done);
  });

  it('ends a completion question with Stop, like any other question', () => {
    const core = new SimCore();
    pastTyping(core);
    core.stop();
    const stopped = core.snapshot();
    expect(stopped.approval).toBeNull();
    expect(stopped.actions[3]).toMatchObject({ phase: 'cancelled', failure: 'GateClosed', started: false, interrupted: null });
    expect(stopped).toMatchObject({ taskPhase: 'paused_by_user', running: false, gateOpen: false });
    // the task is not done just because the model said so
    expect(stopped.taskPhase).not.toBe('completed');
    checkLog(stopped);

    // resumed, the model says it again; agreed, the task ends
    core.resume();
    const resumed = until(core, asking);
    expect(resumed.actions).toHaveLength(5);
    expect(resumed.approval).toMatchObject({ kind: 'completion', id: resumed.actions[4].id });
    core.decide(resumed.approval!.id, true);
    const done = until(core, completed);
    expect(done.actions[4]).toMatchObject({ phase: 'succeeded', generation: 2 });
    checkLog(done);
  });

  it('voids an action that has no permit when Stop lands', () => {
    const core = new SimCore();
    core.startTask();
    core.arm('stop', 'ready', 'the test');
    const snap = until(core, everythingSettled);
    expect(snap.actions[0]).toMatchObject({ phase: 'cancelled', failure: 'GateClosed', started: false, interrupted: null });
    expect(snap.lampOn).toBe(false);
    expect(snap).toMatchObject({ generation: 1, gateOpen: false, taskPhase: 'paused_by_user', pausedBy: 'stop' });
    const types = snap.events.map((event) => event.type).reverse();
    // the gate closed first, then the user's reason was recorded, then the action was voided
    const closed = types.indexOf('generation_advanced');
    expect(types[closed + 1]).toBe('stop_requested');
    expect(types[closed + 2]).toBe('action_state_changed');
    expect(types).not.toContain('dispatch_permit_issued');
    checkLog(snap);
  });

  it('turns back a permit when the gate closes before the last read', () => {
    const core = new SimCore();
    core.startTask();
    core.arm('stop', 'dispatching', 'the test');
    const snap = until(core, everythingSettled);
    expect(snap.actions[0]).toMatchObject({ phase: 'failed', failure: 'StaleGeneration', started: false });
    expect(snap.lampOn).toBe(false);
    expect(snap.events.some((event) => event.type === 'permit_refused')).toBe(true);
    expect(snap.events.some((event) => event.type === 'dispatch_started')).toBe(false);
    expect(snap.taskPhase).toBe('paused_by_user');
    checkLog(snap);
  });

  it('lets an action past L2 run through a Stop, and then dispatches nothing', () => {
    const core = new SimCore();
    core.startTask();
    core.arm('stop', 'dispatched', 'the test');
    const snap = until(core, everythingSettled);
    expect(snap.actions[0]).toMatchObject({ phase: 'succeeded', started: true, interrupted: 'stop' });
    expect(snap.actions[0].failure).toBeNull();
    // its releases were owed to the desktop, and they were paid
    expect(snap.lampOn).toBe(true);
    expect(snap).toMatchObject({ gateOpen: false, taskPhase: 'paused_by_user', stepsLeft: SCRIPT.length - 1 });
    run(core, 120_000);
    const later = core.snapshot();
    expect(later.actions).toHaveLength(1);
    expect(later.typed).toBe('');
    expect(PHASE_LABEL[later.actions[0].phase]).toBe('Succeeded');
    checkLog(later);
  });

  it('resumes under a new generation and proposes the step again', () => {
    const core = new SimCore();
    core.startTask();
    core.arm('stop', 'ready', 'the test');
    until(core, everythingSettled);
    core.resume();
    const snap = until(core, asking);
    expect(snap.generation).toBe(2);
    expect(snap.actions.map((action) => action.phase)).toEqual(['cancelled', 'succeeded', 'awaiting_approval']);
    expect(snap.actions[2].generation).toBe(2);
    expect(snap.actions[1].interrupted).toBeNull();
    expect(snap.lampOn).toBe(true);
    expect(snap.pausedBy).toBeNull();
    checkLog(snap);
  });

  it('takes the mouse back as seriously as Stop', () => {
    const core = new SimCore();
    core.startTask();
    core.arm('takeover', 'dispatching', 'the mouse moved');
    const snap = until(core, everythingSettled);
    expect(snap.actions[0]).toMatchObject({ phase: 'failed', failure: 'StaleGeneration', interrupted: null });
    expect(snap.lampOn).toBe(false);
    expect(snap.pausedBy).toBe('takeover');
    expect(snap.events.some((event) => event.type === 'takeover_detected')).toBe(true);
    checkLog(snap);
  });
});

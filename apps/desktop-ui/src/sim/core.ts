/**
 * A model of the core, small enough to read in one sitting.
 *
 * This is a simulation that runs in the browser. It keeps the rules the Rust
 * core keeps: the model only proposes, a permit is issued before anything
 * reaches the desktop, Stop closes the gate and voids what has not been
 * dispatched, and an action that is past its final gate read runs through. The
 * event names are the names the real core writes to its log. The numbers are
 * made up; this is not the core in `crates/`, it is here so the rules can be
 * watched.
 */

export type Phase =
  | 'proposed'
  | 'validated'
  | 'awaiting_approval'
  | 'ready'
  | 'dispatching'
  | 'dispatched'
  | 'observing'
  | 'succeeded'
  | 'observed'
  | 'failed'
  | 'cancelled'
  | 'rejected';

export const PHASE_LABEL: Record<Phase, string> = {
  proposed: 'Proposed',
  validated: 'Validated',
  awaiting_approval: 'AwaitingApproval',
  ready: 'Ready',
  dispatching: 'Dispatching',
  dispatched: 'Dispatched',
  observing: 'Observing',
  succeeded: 'Succeeded',
  observed: 'Observed',
  failed: 'Failed',
  cancelled: 'Cancelled',
  rejected: 'Rejected',
};

export const TERMINAL: ReadonlySet<Phase> = new Set(['succeeded', 'observed', 'failed', 'cancelled', 'rejected']);
/** Nothing in these states has a permit. Stop voids all of it. */
const UNDISPATCHED: ReadonlySet<Phase> = new Set(['proposed', 'validated', 'awaiting_approval', 'ready']);

export type TaskPhase = 'idle' | 'observing' | 'waiting_for_approval' | 'executing' | 'waiting_for_observation' | 'completed' | 'paused_by_user';
export const TASK_LABEL: Record<TaskPhase, string> = {
  idle: 'Idle',
  observing: 'Observing',
  waiting_for_approval: 'WaitingForApproval',
  executing: 'Executing',
  waiting_for_observation: 'WaitingForObservation',
  completed: 'Completed',
  paused_by_user: 'PausedByUser',
};

export type Metric = 'model_decision' | 'proposal_to_dispatch' | 'audit' | 'permit_to_l2';
export const METRICS: { key: Metric; label: string; hint: string }[] = [
  { key: 'model_decision', label: 'Model decision', hint: 'frame → proposal' },
  { key: 'proposal_to_dispatch', label: 'Proposal → L2', hint: 'proposal to dispatch' },
  { key: 'audit', label: 'Audit record', hint: 'permit → durable' },
  { key: 'permit_to_l2', label: 'Permit → L2', hint: 'permit → final read' },
];

export type Tone = 'info' | 'agent' | 'user' | 'ok' | 'warn' | 'ledger';

export interface Box {
  x: number;
  y: number;
  w: number;
  h: number;
}

export interface SimAction {
  id: number;
  label: string;
  /** What it does on the desktop, in a few words. */
  verb: 'Click' | 'Type' | 'Wait' | 'Say';
  phase: Phase;
  generation: number;
  /** Where the action aims, in screen pixels. Null for an action that aims nowhere. */
  box: Box | null;
  risk: 'Low' | 'Medium';
  /** Past L2: the OS calls may have started, and a Stop lets it run through. */
  started: boolean;
  evidence: string | null;
  failure: string | null;
  /** Virtual time, in ms, at which the proposal arrived. */
  proposedAt: number;
  /** Still in flight when the user stopped or took over, and so allowed to run through. */
  interrupted: 'stop' | 'takeover' | null;
}

export interface SimEvent {
  seq: number;
  at: number;
  type: string;
  detail: string;
  tone: Tone;
  actionId?: number;
  /** Bookkeeping that keeps the log honest; shown smaller. */
  minor?: true;
}

export interface Snapshot {
  now: number;
  running: boolean;
  gateOpen: boolean;
  generation: number;
  task: string | null;
  taskPhase: TaskPhase;
  /** What paused the session, for as long as it stays paused. */
  pausedBy: 'stop' | 'takeover' | null;
  actions: SimAction[];
  events: SimEvent[];
  latencies: Record<Metric, number[]>;
  lampOn: boolean;
  typed: string;
  frames: number;
  /** Steps of the plan the model has not got to yet. */
  stepsLeft: number;
  /** A Stop or take-over waiting for an action to reach a phase. */
  queued: { kind: 'stop' | 'takeover'; phase: Phase } | null;
  /** The question the core is putting to the user, if any: about an action, or about whether the task is done. */
  approval: { id: number; label: string; risk: string; kind: 'action' | 'completion'; claim: string } | null;
}

interface Step {
  verb: SimAction['verb'];
  label: string;
  box: Box | null;
  risk: SimAction['risk'];
  /** What the executor holds while the action runs. */
  device: 'pointer' | 'keyboard' | null;
  /** The OS calls, as the log names them. */
  calls: string;
  /** How long the OS calls take. */
  os: number;
  /** How long the core waits for a frame after the calls returned. */
  observation: number;
  effect: (core: SimCore) => void;
  evidence: string;
  /** The model's claim that the task is done. It is put to the user, never assumed. */
  claimsDone?: true;
  /** What the model says was achieved, in its own words. */
  claim?: string;
}

export const SCREEN = { width: 320, height: 216 };

/** The scripted model's whole plan for the task, in order. Boxes are in screen pixels. */
export const SCRIPT: Step[] = [
  {
    verb: 'Click',
    label: 'Click "Toggle lamp"',
    box: { x: 40, y: 72, w: 80, h: 40 },
    risk: 'Low',
    device: 'pointer',
    calls: 'move, press, release',
    os: 14,
    observation: 110,
    effect: (core) => core.flipLamp(),
    evidence: 'MachineChecked · RegionChanged',
  },
  {
    verb: 'Type',
    label: 'Type "hello" into Message',
    box: { x: 200, y: 72, w: 80, h: 40 },
    risk: 'Medium',
    device: 'keyboard',
    calls: 'focus, key down/up ×5',
    os: 22,
    observation: 110,
    effect: (core) => core.typeText('hello'),
    evidence: 'MachineChecked · TextPresent "hello"',
  },
  {
    verb: 'Wait',
    label: 'Wait for the message to settle',
    box: null,
    risk: 'Low',
    device: null,
    calls: 'sleep 300 ms',
    os: 30,
    observation: 30,
    effect: () => undefined,
    evidence: 'Observed · nothing to check',
  },
  {
    verb: 'Say',
    label: 'Say the task is done',
    box: null,
    risk: 'Low',
    device: null,
    calls: 'no input sent',
    os: 0,
    observation: 0,
    effect: () => undefined,
    evidence: 'UserConfirmed · you agreed that the task is done',
    claimsDone: true,
    claim: 'the lamp is on and “hello” is in Message',
  },
];

/** What the model says when it has nothing new: the task is done, as it said before. */
const DONE_AGAIN = SCRIPT[SCRIPT.length - 1];

export const TASK_TEXT = 'Switch the lamp on, then type hello into Message';

/** A number around `base`, within ±20%. The simulation is not a benchmark. */
const jitter = (base: number) => Math.round(base * (0.8 + Math.random() * 0.4));

export class SimCore {
  private now = 0;
  private running = false;
  private gateOpen = false;
  private generation = 0;
  private readonly epoch = 1;
  private task: string | null = null;
  private taskPhase: TaskPhase = 'idle';
  private pausedBy: 'stop' | 'takeover' | null = null;
  private actions: SimAction[] = [];
  private stepOf = new Map<number, Step>();
  private events: SimEvent[] = [];
  private seq = 0;
  private timers: { at: number; order: number; fn: () => void }[] = [];
  private order = 0;
  private latencies: Record<Metric, number[]> = { model_decision: [], proposal_to_dispatch: [], audit: [], permit_to_l2: [] };
  private lampOn = false;
  private typed = '';
  private frames = 0;
  private nextId = 1;
  private permits = 0;
  private cursor = 0;
  private proposing = false;
  private armed: { kind: 'stop' | 'takeover'; phase: Phase; reason: string } | null = null;

  constructor() {
    this.emit('session_started', 'boot 7f3a-01 · event log opened', 'ledger');
    this.emit('model_epoch_advanced', '0 → 1 · the gateway brought a model', 'ledger');
    this.emit('model_connection_accepted', 'conn m-1 · epoch 1 · scripted model', 'ledger');
  }

  /** Moves virtual time forward and runs whatever was due. */
  tick(dtMs: number) {
    this.now += dtMs;
    if (this.running) this.frames = Math.floor(this.now / 100);
    const due: (() => void)[] = [];
    this.timers = this.timers.filter((timer) => {
      if (timer.at <= this.now) {
        due.push(timer.fn);
        return false;
      }
      return true;
    });
    for (const fn of due) fn();
  }

  snapshot(): Snapshot {
    const waiting = this.actions.find((action) => action.phase === 'awaiting_approval');
    return {
      now: this.now,
      running: this.running,
      gateOpen: this.gateOpen,
      generation: this.generation,
      task: this.task,
      taskPhase: this.taskPhase,
      pausedBy: this.pausedBy,
      actions: this.actions.map((action) => ({ ...action, box: action.box ? { ...action.box } : null })),
      events: this.events,
      latencies: this.latencies,
      lampOn: this.lampOn,
      typed: this.typed,
      frames: this.frames,
      stepsLeft: Math.max(0, SCRIPT.length - this.cursor),
      queued: this.armed ? { kind: this.armed.kind, phase: this.armed.phase } : null,
      approval: waiting
        ? {
            id: waiting.id,
            label: waiting.label,
            risk: waiting.risk,
            kind: this.stepOf.get(waiting.id)?.claimsDone ? 'completion' : 'action',
            claim: this.stepOf.get(waiting.id)?.claim ?? '',
          }
        : null,
    };
  }

  startTask(text: string = TASK_TEXT) {
    if (this.task !== null) {
      this.advance('a new task supersedes the current one', 'stop');
      this.cancelUndispatched('Superseded');
    }
    this.task = text;
    this.cursor = 0;
    this.pausedBy = null;
    this.running = true;
    this.gateOpen = true;
    this.emit('task_created', text, 'user');
    this.setTask('observing');
    // the model looks at a keyframe first
    this.later(150, () => this.maybePropose());
  }

  /** Stop. The gate closes and the generation moves on in one step, before anything else. */
  stop(reason = 'the Stop button') {
    if (this.task === null || !this.running) return;
    this.advance('stop', 'stop');
    this.emit('stop_requested', reason, 'user');
    this.cancelUndispatched('GateClosed');
    this.running = false;
    this.pausedBy = 'stop';
    this.setTask('paused_by_user');
  }

  takeover(signal = 'the mouse moved') {
    if (this.task === null || !this.running) return;
    this.advance('take-over', 'takeover');
    this.emit('takeover_detected', signal, 'user');
    this.cancelUndispatched('GateClosed');
    this.running = false;
    this.pausedBy = 'takeover';
    this.setTask('paused_by_user');
  }

  /** Resume is a new generation: nothing proposed before may be reused. A task that is complete stays complete. */
  resume() {
    if (this.task === null || this.running || this.taskPhase === 'completed') return;
    this.advance('resume');
    this.cancelUndispatched('GenerationStale');
    this.pausedBy = null;
    this.running = true;
    this.gateOpen = true;
    this.setTask('observing');
    this.later(150, () => this.maybePropose());
  }

  decide(id: number, allow: boolean) {
    const action = this.actions.find((candidate) => candidate.id === id);
    if (!action || action.phase !== 'awaiting_approval') return;
    this.emit('approval_decided', `ap-1 · a${id} · ${allow ? 'allow' : 'deny'}`, 'user', id);
    if (allow) {
      this.move(action, 'ready');
      this.schedulePermit(action);
      return;
    }
    // a refusal is final: the model moves on to its next step
    action.failure = 'ApprovalDenied';
    this.move(action, 'rejected');
    this.cursor += 1;
    this.setTask('observing');
    this.later(60, () => this.maybePropose());
  }

  /**
   * Queues a Stop (or a take-over) to land the instant an action enters a
   * phase, so a gate can be hit at a chosen moment whatever the playback speed.
   */
  arm(kind: 'stop' | 'takeover', phase: Phase, reason: string) {
    this.armed = { kind, phase, reason };
  }

  flipLamp() {
    this.lampOn = !this.lampOn;
  }

  typeText(text: string) {
    this.typed += text;
  }

  /** L1: the gate closes and the generation moves on, in one step. `by` names the interrupt for actions still in flight. */
  private advance(reason: string, by: 'stop' | 'takeover' | null = null) {
    this.generation += 1;
    this.gateOpen = false;
    this.emit('generation_advanced', `${this.generation - 1} → ${this.generation} · ${reason}`, 'user');
    if (by) {
      for (const action of this.actions) {
        if (!TERMINAL.has(action.phase)) action.interrupted = by;
      }
    }
  }

  private cancelUndispatched(reason: string) {
    for (const action of this.actions) {
      if (UNDISPATCHED.has(action.phase)) {
        action.failure = reason;
        action.interrupted = null; // it never started, so it never ran through anything
        this.move(action, 'cancelled');
      }
    }
  }

  private setTask(to: TaskPhase) {
    const from = this.taskPhase;
    this.taskPhase = to;
    if (from !== to) this.emit('task_state_changed', `${TASK_LABEL[from]} → ${TASK_LABEL[to]}`, 'info');
  }

  /** The scripted model proposes the next thing, once the core has room for it. */
  private maybePropose() {
    // with nothing new to propose and the task still open, it says again that the task is done
    const step = SCRIPT[this.cursor] ?? DONE_AGAIN;
    if (!this.running || !this.gateOpen || this.proposing) return;
    if (this.actions.some((action) => !TERMINAL.has(action.phase))) return;
    this.proposing = true;
    const frameAt = this.now;
    const generation = this.generation;
    this.later(jitter(115), () => {
      this.proposing = false;
      if (!this.gateOpen || generation !== this.generation) return;
      this.create(step, frameAt);
    });
  }

  private create(step: Step, frameAt: number) {
    const action: SimAction = {
      id: this.nextId++,
      label: step.label,
      verb: step.verb,
      phase: 'proposed',
      generation: this.generation,
      box: step.box,
      risk: step.risk,
      started: false,
      evidence: null,
      failure: null,
      proposedAt: this.now,
      interrupted: null,
    };
    this.actions.push(action);
    this.stepOf.set(action.id, step);
    this.record('model_decision', this.now - frameAt);
    this.emit('proposal_received', `a${action.id} · basis: frame ${this.frames} (declared by the model)`, 'agent', action.id);
    this.emit('action_created', `a${action.id} · generation ${action.generation} · epoch ${this.epoch}`, 'info', action.id);
    this.move(action, 'validated');
    if (step.claimsDone) {
      // the model's word that the task is done is a claim: it is put to the user, and it does not go stale
      this.move(action, 'awaiting_approval');
      this.emit('approval_requested', `ap-1 · a${action.id} · the model says the task is done`, 'warn', action.id);
      this.setTask('waiting_for_approval');
      return;
    }
    if (step.risk === 'Medium') {
      this.move(action, 'awaiting_approval');
      this.emit('approval_requested', `ap-1 · a${action.id} · ${step.risk} risk under the current policy`, 'warn', action.id);
      this.setTask('waiting_for_approval');
      return;
    }
    this.move(action, 'ready');
    this.schedulePermit(action);
  }

  /** The permit is issued in one transaction; the executor sees it only once that is durable. */
  private schedulePermit(action: SimAction, step: Step = this.stepOf.get(action.id)!) {
    const begunAt = this.now;
    this.later(jitter(9), () => {
      if (action.phase !== 'ready') return;
      const audit = this.now - begunAt;
      this.record('audit', audit);
      this.permits += 1;
      this.setTask('executing');
      this.emit('dispatch_permit_issued', `a${action.id} · permit p${this.permits} · audit record durable in ${audit} ms`, 'agent', action.id);
      this.move(action, 'dispatching');
      const issuedAt = this.now;
      this.later(jitter(2), () => {
        if (action.phase !== 'dispatching') return;
        // L2: the executor's last read of the gate before it touches anything
        if (!this.gateOpen || action.generation !== this.generation) {
          action.failure = 'StaleGeneration';
          action.interrupted = null;
          this.emit('permit_refused', `a${action.id} · GateRefusal::StaleGeneration · the gate closed after the permit was issued`, 'warn', action.id);
          this.move(action, 'failed');
          return;
        }
        action.started = true;
        this.record('permit_to_l2', this.now - issuedAt);
        this.record('proposal_to_dispatch', this.now - action.proposedAt);
        this.emit('dispatch_started', `a${action.id} · L2 passed · generation ${action.generation} is current`, 'agent', action.id);
        if (step.device) this.emit('input_state_opened', `a${action.id} · ${step.device}`, 'ledger', action.id, true);
        this.later(step.os, () => {
          step.effect(this);
          this.emit('dispatch_completed', `a${action.id} · L3 · ${step.calls}`, 'agent', action.id);
          this.move(action, 'dispatched');
          if (step.device) this.emit('input_state_restored', `a${action.id} · ${step.device}`, 'ledger', action.id, true);
          if (this.running) this.setTask('waiting_for_observation');
          this.later(step.observation, () => {
            this.move(action, 'observing');
            this.emit('observation_completed', `a${action.id} · frame ${this.frames} · ${step.evidence}`, 'ok', action.id);
            action.evidence = step.evidence;
            // only what was merely seen ends as Observed; a checked effect or the user's agreement is a success
            this.move(action, step.evidence.startsWith('Observed') ? 'observed' : 'succeeded');
            // a settled step is behind us whether or not the session was paused meanwhile
            this.cursor += 1;
            if (step.claimsDone && action.phase === 'succeeded') {
              // the user agreed: that, and only that, is what ends the task
              this.running = false;
              this.gateOpen = false;
              this.setTask('completed');
              return;
            }
            if (this.running) {
              this.setTask('observing');
              this.later(60, () => this.maybePropose());
            }
          });
        });
      });
    });
  }

  private move(action: SimAction, to: Phase) {
    const from = action.phase;
    action.phase = to;
    this.emit('action_state_changed', `a${action.id} · ${PHASE_LABEL[from]} → ${PHASE_LABEL[to]}`, 'info', action.id);
    const armed = this.armed;
    if (armed && armed.phase === to) {
      this.armed = null;
      if (armed.kind === 'stop') this.stop(armed.reason);
      else this.takeover(armed.reason);
    }
  }

  private record(metric: Metric, value: number) {
    this.latencies[metric].push(Math.round(value));
    if (this.latencies[metric].length > 24) this.latencies[metric].shift();
  }

  private later(delayMs: number, fn: () => void) {
    this.timers.push({ at: this.now + Math.max(0, delayMs), order: this.order++, fn });
    this.timers.sort((a, b) => a.at - b.at || a.order - b.order);
  }

  private emit(type: string, detail: string, tone: Tone, actionId?: number, minor?: true) {
    this.seq += 1;
    this.events.unshift({ seq: this.seq, at: this.now, type, detail, tone, actionId, minor });
    if (this.events.length > 90) this.events.length = 90;
  }
}

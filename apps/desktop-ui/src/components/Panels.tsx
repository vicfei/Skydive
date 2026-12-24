import {
  METRICS,
  PHASE_LABEL,
  TASK_LABEL,
  type Metric,
  type Phase,
  type SimAction,
  type SimEvent,
  type Snapshot,
} from '../sim/core';

export const SPEEDS: { label: string; value: number }[] = [
  { label: '¼×', value: 0.25 },
  { label: '½×', value: 0.5 },
  { label: '1×', value: 1 },
];

export type Scenario = Phase;

export function TaskCard({ snap }: { snap: Snapshot }) {
  return (
    <section className="panel task">
      <header className="panel-head">
        <span>Task</span>
        <span className={`pill ph-task-${snap.taskPhase}`}>{TASK_LABEL[snap.taskPhase]}</span>
      </header>
      {snap.task ? <p className="task-text">{snap.task}</p> : <p className="task-text dim">No task yet.</p>}
      <footer className="task-foot">
        <span>
          generation <b>{snap.generation}</b>
        </span>
        <span>
          epoch <b>1</b>
        </span>
        <span>
          steps left <b>{snap.stepsLeft}</b>
        </span>
      </footer>
    </section>
  );
}

export function Controls({
  snap,
  onStop,
  onResume,
  onTakeover,
  onRun,
}: {
  snap: Snapshot;
  onStop: () => void;
  onResume: () => void;
  onTakeover: () => void;
  onRun: () => void;
}) {
  return (
    <section className="panel controls">
      <button className="stop" onClick={onStop} disabled={!snap.running} title="Space also stops">
        <span className="stop-glyph" aria-hidden="true" />
        <span className="stop-name">Stop</span>
        <span className="stop-sub">{snap.running ? 'closes the gate in one step' : 'the gate is closed'}</span>
      </button>
      <div className="row">
        <button className="btn ghost" onClick={onTakeover} disabled={!snap.running} title="The same as moving the mouse or typing">
          Take over
        </button>
        <button className="btn go" onClick={onResume} disabled={snap.running || !snap.task || snap.taskPhase === 'completed'}>
          Resume
        </button>
        <button className="btn run" onClick={onRun}>
          {snap.task ? 'Run again' : 'Run the task'}
        </button>
      </div>
    </section>
  );
}

export function ApprovalCard({ snap, onDecide }: { snap: Snapshot; onDecide: (id: number, allow: boolean) => void }) {
  const waiting = snap.approval;
  if (!waiting) return null;
  // Two questions reach the user: may the model do this, and, when the model
  // says the task is done, does the user agree.
  const completion = waiting.kind === 'completion';
  return (
    <section className={`panel approval${completion ? ' completion' : ''}`}>
      <header className="panel-head">
        <span>{completion ? 'Is the task done?' : 'Approval needed'}</span>
        {completion ? <span className="pill yours">your call</span> : <span className="pill risk">{waiting.risk} risk</span>}
      </header>
      {completion ? (
        <>
          <p className="approval-text">
            The model says the task is done: <b>{waiting.claim}</b>.
          </p>
          <p className="approval-sub">A model’s word is a claim. The task ends when you agree, or when you stop it. This question does not go stale.</p>
          <div className="row">
            <button className="btn allow" onClick={() => onDecide(waiting.id, true)}>
              It’s done
            </button>
            <button className="btn deny" onClick={() => onDecide(waiting.id, false)}>
              Not done
            </button>
          </div>
        </>
      ) : (
        <>
          <p className="approval-text">
            The model wants to <b>{waiting.label}</b>.
          </p>
          <p className="approval-sub">Nothing is dispatched without you. If nobody answers, the question expires: nothing is approved by waiting.</p>
          <div className="row">
            <button className="btn allow" onClick={() => onDecide(waiting.id, true)}>
              Allow once
            </button>
            <button className="btn deny" onClick={() => onDecide(waiting.id, false)}>
              Deny
            </button>
          </div>
        </>
      )}
    </section>
  );
}

const SCENARIOS: { at: Scenario; title: string; phase: string }[] = [
  { at: 'ready', title: 'Stop before the permit', phase: 'Ready' },
  { at: 'dispatching', title: 'Stop after the permit', phase: 'Dispatching' },
  { at: 'dispatched', title: 'Stop after L2', phase: 'Dispatched' },
];

export function Scenarios({ onPick }: { onPick: (at: Scenario) => void }) {
  return (
    <section className="panel scenarios">
      <header className="panel-head">
        <span>Hit a gate on purpose</span>
      </header>
      <p className="hint">Each one runs the task again and lands a Stop when an action reaches that phase.</p>
      <div className="scenario-list">
        {SCENARIOS.map((scenario) => (
          <button key={scenario.at} className="scenario" onClick={() => onPick(scenario.at)}>
            <b>{scenario.title}</b>
            <span>{scenario.phase}</span>
          </button>
        ))}
      </div>
    </section>
  );
}

export function ActionList({ actions }: { actions: SimAction[] }) {
  return (
    <section className="panel actions">
      <header className="panel-head">
        <span>Actions</span>
        <span className="dim mono">{actions.length}</span>
      </header>
      {actions.length === 0 ? (
        <p className="hint">Nothing proposed yet.</p>
      ) : (
        <ul className="action-list">
          {[...actions].reverse().map((action) => (
            <li key={action.id} className={`action ph-${action.phase}`}>
              <div className="action-line">
                <span className="aid">a{action.id}</span>
                <span className="alabel">{action.label}</span>
                <span className={`pill ph-${action.phase}`}>{PHASE_LABEL[action.phase]}</span>
              </div>
              <span className="anote">{action.evidence ?? action.failure ?? `generation ${action.generation} · waiting`}</span>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}

/** The tallest sample a metric has shown, so its bars are always in proportion. */
const FLOOR: Record<Metric, number> = { model_decision: 140, proposal_to_dispatch: 180, audit: 12, permit_to_l2: 3 };

export function Kpis({ latencies }: { latencies: Record<Metric, number[]> }) {
  return (
    <div className="kpis">
      {METRICS.map((metric) => {
        const samples = latencies[metric.key];
        const last = samples[samples.length - 1];
        const peak = Math.max(FLOOR[metric.key], ...samples);
        return (
          <div className="kpi" key={metric.key}>
            <span className="kpi-label">{metric.label}</span>
            <span className="kpi-value">
              {last === undefined ? '—' : (
                <>
                  {last}
                  <small>ms</small>
                </>
              )}
            </span>
            <span className="kpi-hint">{metric.hint}</span>
            <div
              className="bars"
              aria-hidden="true"
              title="recent samples, each bar against the tallest so far"
            >
              {samples.map((value, index) => (
                <i key={index} style={{ height: `${(value / peak) * 100}%` }} title={`${value} ms`} />
              ))}
            </div>
          </div>
        );
      })}
    </div>
  );
}

export function EventLog({ events }: { events: SimEvent[] }) {
  return (
    <section className="panel log">
      <header className="panel-head">
        <span>Event log</span>
        <span className="dim mono">seq · seconds · event</span>
      </header>
      <ol className="log-list">
        {events.map((event) => (
          <li key={event.seq} className={`ev tone-${event.tone}${event.minor ? ' minor' : ''}`}>
            <span className="ev-seq">{String(event.seq).padStart(3, '0')}</span>
            <span className="ev-time">{(event.at / 1000).toFixed(2)}</span>
            <span className="ev-type">{event.type}</span>
            <span className="ev-detail">{event.detail}</span>
          </li>
        ))}
      </ol>
    </section>
  );
}

/** Why the last settled action ended the way it did. */
export function verdictOf(action: SimAction | null, snap: Snapshot): { title: string; text: string } | null {
  if (!action) return null;
  const id = `a${action.id}`;
  switch (action.phase) {
    case 'succeeded':
      if (action.interrupted) {
        return {
          title: 'Past the point of no return',
          text: `The OS calls had already begun when you ${action.interrupted === 'stop' ? 'stopped' : 'took over'}, so ${id} ran through, was checked against a frame, and is recorded as Succeeded. The session is paused; nothing else goes out.`,
        };
      }
      // the task-ending kind of success rests on the user's word, not on a frame
      return action.verb === 'Say'
        ? {
            title: 'Done, on your word',
            text: `The model said the task was done and you agreed. That is recorded as ${action.evidence}: a human decision, neither checked against the screen nor merely claimed.`,
          }
        : {
            title: 'Succeeded, with evidence',
            text: `${id} ran, and a later frame showed the effect the model said to expect (${action.evidence}). The core checked that itself; the model's word was not needed.`,
          };
    case 'failed':
      return {
        title: 'Refused at the last read',
        text: `The permit for ${id} was durable, but the executor's final read of the gate (L2) saw generation ${snap.generation} and turned it back. Nothing reached the desktop.`,
      };
    case 'cancelled':
      return {
        title: 'Void before any permit',
        text: `${id} had no permit. The same step that closed the gate and advanced the generation voided it. Nothing reached the desktop.`,
      };
    case 'rejected':
      return action.verb === 'Say'
        ? {
            title: 'Not done, you said',
            text: `You did not agree that the task is done. The model looks at the screen again; if it has nothing new, it says the same, and you are asked again. Or stop the task.`,
          }
        : {
            title: 'Denied, and that is final',
            text: `You refused ${id}. The core records the decision, and the model moves on to its next step.`,
          };
    case 'observed':
      return {
        title: 'Observed, nothing to check',
        text: `${id} touched nothing. It still walked through observation, so the log shows it was looked at.`,
      };
    default:
      return null;
  }
}

export function Verdict({ action, snap }: { action: SimAction | null; snap: Snapshot }) {
  const verdict = verdictOf(action, snap);
  if (!verdict) return null;
  return (
    <section className={`verdict ph-${action?.phase}`}>
      <h3>{verdict.title}</h3>
      <p>{verdict.text}</p>
    </section>
  );
}

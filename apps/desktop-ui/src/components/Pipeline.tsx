import { PHASE_LABEL, type Phase, type SimAction, type Snapshot } from '../sim/core';

export type Stage = 'model' | 'gateway' | 'core' | 'permit' | 'executor' | 'observe' | null;

/** Where in the loop the live action is. */
export function stageOf(phase: Phase | undefined): Stage {
  switch (phase) {
    case 'proposed':
      return 'gateway';
    case 'validated':
    case 'awaiting_approval':
    case 'ready':
      return 'core';
    case 'dispatching':
      return 'permit';
    case 'dispatched':
      return 'executor';
    case 'observing':
      return 'observe';
    default:
      return null;
  }
}

/** One sentence for what the loop is doing right now. */
export function stageText(snap: Snapshot, live: SimAction | null): { tone: 'info' | 'agent' | 'warn' | 'ok' | 'user'; text: string } {
  if (snap.queued) {
    return {
      tone: 'warn',
      text: `${snap.queued.kind === 'stop' ? 'Stop' : 'Take-over'} is queued: it lands the moment an action reaches ${PHASE_LABEL[snap.queued.phase]}.`,
    };
  }
  if (live) {
    switch (live.phase) {
      case 'proposed':
        return { tone: 'agent', text: 'A proposal arrived. It names the frame it was reasoned on.' };
      case 'validated':
        return { tone: 'agent', text: 'The core checks it: connection, epoch, generation, basis, risk.' };
      case 'awaiting_approval':
        return live.verb === 'Say'
          ? { tone: 'warn', text: 'The model says the task is done. The core puts that to you, and waits: it never assumes.' }
          : { tone: 'warn', text: 'Medium risk. The core asks you, and waits. It never assumes.' };
      case 'ready':
        return { tone: 'agent', text: 'Validated. The core is writing the audit record before it issues a permit.' };
      case 'dispatching':
        return { tone: 'agent', text: 'Permit issued and durable. The executor makes its last read of the gate (L2).' };
      case 'dispatched':
        return { tone: 'agent', text: 'Past L2. The OS calls are running; a Stop now lets them finish.' };
      case 'observing':
        return { tone: 'ok', text: 'The calls returned (L3). The core waits for a frame and checks the effect.' };
      default:
        break;
    }
  }
  if (snap.taskPhase === 'completed') {
    return { tone: 'ok', text: 'Complete. You agreed that the task was done, and that is what ended it.' };
  }
  if (snap.task && !snap.running) {
    return { tone: 'user', text: 'Paused. The gate is closed and the generation has moved on; anything still proposed is void.' };
  }
  if (snap.stepsLeft === 0) {
    return { tone: 'info', text: 'The model has nothing new to propose. It looks at the screen, and says again that the task is done.' };
  }
  if (snap.task) {
    return { tone: 'info', text: 'Watching. Frames keep arriving; the model is deciding what to propose next.' };
  }
  return { tone: 'info', text: 'Idle. Give the core a task to start the loop.' };
}

const NODES = [
  { id: 'model', label: 'Model', x: 0, w: 100 },
  { id: 'gateway', label: 'Gateway', x: 145, w: 100 },
  { id: 'core', label: 'Core', x: 290, w: 100, gate: true },
  { id: 'executor', label: 'Executor', x: 435, w: 100 },
  { id: 'desktop', label: 'Desktop', x: 580, w: 100 },
];

const TOKEN_AT: Record<Exclude<Stage, null>, [number, number]> = {
  model: [50, 40],
  gateway: [195, 40],
  core: [340, 40],
  permit: [412, 40],
  executor: [557, 40],
  observe: [485, 108],
};

/** Which nodes are lit while the action is in a stage. */
const ACTIVE: Record<Exclude<Stage, null>, string[]> = {
  model: ['model'],
  gateway: ['gateway'],
  core: ['core'],
  permit: ['core', 'executor'],
  executor: ['executor', 'desktop'],
  observe: ['desktop'],
};

/** The way out. The third link is the one the permit travels. */
const LINKS: [number, number, string][] = [
  [100, 145, 'proposal'],
  [245, 290, 'checked'],
  [390, 435, 'permit'],
  [535, 580, 'input'],
];

export function Pipeline({ snap, live }: { snap: Snapshot; live: SimAction | null }) {
  const stage = stageOf(live?.phase);
  const [cx, cy] = stage ? TOKEN_AT[stage] : [340, 40];
  const held =
    live?.started && live.phase === 'dispatching'
      ? live.verb === 'Click'
        ? 'pointer held'
        : live.verb === 'Type'
          ? 'keyboard held'
          : 'sleeping'
      : 'holds nothing';
  const sub: Record<string, string> = {
    model: 'scripted',
    gateway: `epoch 1`,
    core: `generation ${snap.generation}`,
    executor: held,
    desktop: `lamp ${snap.lampOn ? 'on' : 'off'}`,
  };
  const lit = (id: string) => (stage && ACTIVE[stage].includes(id) ? ' on' : '');
  const permitHot = stage === 'permit' || stage === 'executor';
  const caption = stageText(snap, live);

  return (
    <div className="panel pipeline">
      <svg className="pipeline-svg" viewBox="0 0 680 134" role="img" aria-label="The loop: model, gateway, core, executor, desktop">
        <defs>
          <marker id="arrow" viewBox="0 0 8 8" refX={7} refY={4} markerWidth={6} markerHeight={6} orient="auto">
            <path d="M 0 0 L 8 4 L 0 8 Z" fill="currentColor" />
          </marker>
          <marker id="arrow-ghost" viewBox="0 0 8 8" refX={7} refY={4} markerWidth={6} markerHeight={6} orient="auto">
            <path d="M 0 0 L 8 4 L 0 8 Z" fill="#38e1ff" opacity="0.5" />
          </marker>
        </defs>

        {/* the way out: proposal, permit, input */}
        {LINKS.map(([x1, x2, label], index) => (
          <g key={label} className={index === 2 && permitHot ? 'link hot' : 'link'}>
            <line x1={x1} y1={40} x2={x2 - 2} y2={40} markerEnd="url(#arrow)" />
            <text x={(x1 + x2) / 2} y={31} textAnchor="middle" className="link-label">
              {label}
            </text>
          </g>
        ))}

        {/* the way back: frames and the outcome, never blocked by an action */}
        <path className={`back ${stage === 'observe' ? 'hot' : ''}`} d="M 630 62 V 108 H 340 V 64" markerEnd="url(#arrow-ghost)" />
        <text x={485} y={123} textAnchor="middle" className="link-label back-label">
          frames 10 fps · outcome
        </text>

        {/* the three points the design names */}
        <g className="marks">
          <text x={397} y={76}>
            L1
          </text>
          <text x={427} y={76}>
            L2
          </text>
          <text x={557} y={76} textAnchor="middle">
            L3
          </text>
        </g>

        {NODES.map((node) => (
          <g key={node.id} className={`node ${node.id}${lit(node.id)}`}>
            <rect x={node.x} y={18} width={node.w} height={44} rx={9} />
            <text x={node.x + node.w / 2} y={37} textAnchor="middle" className="node-label">
              {node.label}
            </text>
            <text x={node.x + node.w / 2} y={52} textAnchor="middle" className="node-sub">
              {sub[node.id]}
            </text>
            {node.gate && (
              <g className={`gate ${snap.gateOpen ? 'open' : 'closed'}`}>
                <rect className="bar bar-a" x={371} y={25} width={2.5} height={8} rx={1} />
                <rect className="bar bar-b" x={377} y={25} width={2.5} height={8} rx={1} />
              </g>
            )}
          </g>
        ))}

        <circle className="token" cx={cx} cy={cy} r={5.5} style={{ opacity: stage ? 1 : 0 }} />
      </svg>

      <p className={`stage-text tone-${caption.tone}`}>{caption.text}</p>
    </div>
  );
}

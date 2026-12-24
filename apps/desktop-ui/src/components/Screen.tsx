import { PHASE_LABEL, SCREEN, type Box, type SimAction, type Snapshot } from '../sim/core';
import { SPEEDS } from './Panels';

const W = SCREEN.width;
const H = SCREEN.height;

/** Four corner brackets around a box. */
function corners(box: Box, len = 9): string {
  const x2 = box.x + box.w;
  const y2 = box.y + box.h;
  return [
    `M ${box.x} ${box.y + len} V ${box.y} H ${box.x + len}`,
    `M ${x2 - len} ${box.y} H ${x2} V ${box.y + len}`,
    `M ${x2} ${y2 - len} V ${y2} H ${x2 - len}`,
    `M ${box.x + len} ${y2} H ${box.x} V ${y2 - len}`,
  ].join(' ');
}

/** The tint of a target box: the agent's plan, the executor at work, or how it ended. */
function tintOf(action: SimAction): string {
  if (action.phase === 'succeeded') return 'var(--green)';
  if (action.phase === 'cancelled' || action.phase === 'failed' || action.phase === 'rejected') return 'var(--red)';
  if (action.started) return 'var(--amber)';
  return 'var(--cyan)';
}

function Target({ action, flash }: { action: SimAction; flash?: boolean }) {
  if (!action.box) return null;
  const tint = tintOf(action);
  const above = action.box.y - 6;
  const tag = `a${action.id} · ${action.verb} · ${PHASE_LABEL[action.phase]}`;
  const tagWidth = tag.length * 5.1 + 8;
  // a label near the right edge is right-aligned, so it never leaves the screen
  const tagX = Math.min(action.box.x, SCREEN.width - 14 - tagWidth);
  return (
    <g className={flash ? 'target flash' : 'target'}>
      <rect className="target-fill" x={action.box.x} y={action.box.y} width={action.box.w} height={action.box.h} fill={tint} />
      <path className="target-corners" d={corners(action.box)} stroke={tint} />
      <rect className="target-tag" x={tagX} y={above - 11} width={tagWidth} height={13} rx={3} />
      <text className="target-text" x={tagX + 4} y={above - 1.5} fill={tint}>
        {tag}
      </text>
    </g>
  );
}

export function Screen({
  snap,
  live,
  settled,
  speed,
  onSpeed,
}: {
  snap: Snapshot;
  live: SimAction | null;
  settled: SimAction | null;
  speed: number;
  onSpeed: (value: number) => void;
}) {
  const { lampOn, typed } = snap;
  const caretX = 210 + typed.length * 5.4;
  // a finished task leaves the screen still; only a stopped one is held
  const done = snap.taskPhase === 'completed' && !snap.running;
  const held = !snap.running && snap.task !== null && !done;
  const what = `lamp ${lampOn ? 'on' : 'off'} · message "${typed}"`;
  const status = held ? 'paused' : done ? 'complete' : what;
  return (
    <figure className={`screen ${snap.running ? 'live' : done ? 'done' : 'held'}`}>
      <div className="screen-head">
        <span className="traffic">
          <i />
          <i />
          <i />
        </span>
        <span className="screen-title">demo-app · what the agent sees</span>
        <span className="capture">
          <i />
          {snap.running
            ? `capturing · 10 fps · frame ${snap.frames}`
            : done
              ? 'capture stopped · task complete'
              : snap.task
                ? 'capture paused'
                : 'capture idle'}
        </span>
      </div>

      <div className="screen-body">
        <svg className="screen-svg" viewBox={`0 0 ${W} ${H}`} role="img" aria-label="A virtual desktop with a lamp button and a message field">
          <defs>
            <linearGradient id="scan" x1="0" y1="0" x2="0" y2="1">
              <stop offset="0" stopColor="#38e1ff" stopOpacity="0" />
              <stop offset="1" stopColor="#38e1ff" stopOpacity="0.09" />
            </linearGradient>
            <pattern id="veil-stripes" width="14" height="14" patternUnits="userSpaceOnUse" patternTransform="rotate(45)">
              <rect width="14" height="14" fill="rgba(7, 10, 18, 0.28)" />
              <rect width="7" height="14" fill="rgba(7, 10, 18, 0.5)" />
            </pattern>
            <filter id="lamp-glow" x="-200%" y="-200%" width="500%" height="500%">
              <feGaussianBlur stdDeviation="5" result="blur" />
              <feMerge>
                <feMergeNode in="blur" />
                <feMergeNode in="SourceGraphic" />
              </feMerge>
            </filter>
          </defs>

          <rect width={W} height={H} fill="#0b1020" />

          {/* the application window */}
          <rect x={8} y={8} width={W - 16} height={22} rx={7} fill="#1f2842" />
          <rect x={8} y={19} width={W - 16} height={H - 27} fill="#161d31" />
          <rect x={8} y={8} width={W - 16} height={H - 16} rx={7} fill="none" stroke="#28324e" />
          <circle cx={20} cy={19} r={3} fill="#ff5f57" opacity={0.75} />
          <circle cx={31} cy={19} r={3} fill="#febc2e" opacity={0.75} />
          <circle cx={42} cy={19} r={3} fill="#28c840" opacity={0.75} />
          <text x={W / 2} y={22} textAnchor="middle" className="win-title">
            demo-app
          </text>

          {/* the lamp and its button */}
          <rect x={44} y={74} width={72} height={36} rx={6} fill={lampOn ? '#2a2410' : '#0f1426'} stroke={lampOn ? '#6b5518' : '#2c3757'} />
          <circle cx={60} cy={92} r={7.5} fill={lampOn ? '#ffd166' : '#232c46'} filter={lampOn ? 'url(#lamp-glow)' : undefined} />
          <text x={74} y={95} className="ctl-label">
            Toggle lamp
          </text>

          {/* the message field */}
          <text x={196} y={83} textAnchor="end" className="field-label">
            Message
          </text>
          <rect x={204} y={80} width={72} height={24} rx={4} fill="#0a0e1a" stroke="#2c3757" />
          <text x={210} y={96} className={typed ? 'field-text' : 'field-placeholder'}>
            {typed || 'type here…'}
          </text>
          {snap.running && typed && <rect className="caret" x={caretX} y={87} width={1.5} height={11} fill="#38e1ff" />}

          <text x={W / 2} y={H - 12} textAnchor="middle" className="status-label">
            {status}
          </text>

          {/* paused: the screen dims, but what the agent was aiming at stays legible */}
          {held && <rect x={8} y={8} width={W - 16} height={H - 16} rx={7} fill="url(#veil-stripes)" />}

          {/* where the agent is looking */}
          {live && <Target action={live} />}
          {settled && settled !== live && <Target action={settled} flash />}

          {snap.running && <rect className="scan" x={8} y={-14} width={W - 16} height={14} fill="url(#scan)" />}
        </svg>

        {held && (
          <div className="veil">
            <span className="veil-title">{snap.pausedBy === 'takeover' ? 'You took over' : 'Paused by you'}</span>
            <span className="veil-sub">
              gate closed · generation {snap.generation} · nothing new can be dispatched
            </span>
          </div>
        )}
        {/* complete: a tag over the title bar, so the result stays in view */}
        {done && (
          <div className="veil done" role="status">
            <span className="veil-title">Complete</span>
            <span className="veil-sub">you agreed that the task was done · nothing more will be proposed</span>
          </div>
        )}

        {/* playback: the model keeps its own clock, this only slows the showing of it */}
        <div className="playback" role="group" aria-label="Playback speed">
          <span>playback</span>
          {SPEEDS.map((option) => (
            <button
              key={option.value}
              className={speed === option.value ? 'chip on' : 'chip'}
              aria-pressed={speed === option.value}
              onClick={() => onSpeed(option.value)}
            >
              {option.label}
            </button>
          ))}
        </div>
      </div>
    </figure>
  );
}

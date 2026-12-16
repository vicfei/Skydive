import type { Snapshot } from '../sim/core';

export const REPO = 'https://github.com/vicfei/Skydive';
const DESIGN = `${REPO}/blob/main/docs/architecture/design.md`;

/** A dot that wants to get out, and the gate that decides. */
function Mark() {
  return (
    <svg viewBox="0 0 28 28" width={30} height={30} aria-hidden="true">
      <rect x={0.5} y={0.5} width={27} height={27} rx={8} fill="#0d1220" stroke="#26325a" />
      <path d="M 5.5 14 H 12" stroke="#38e1ff" strokeWidth={2} strokeLinecap="round" />
      <circle cx={6} cy={14} r={2.6} fill="#38e1ff" />
      <rect x={13.5} y={7} width={2.4} height={14} rx={1.2} fill="#ffb020" />
      <rect x={19.5} y={7} width={2.4} height={14} rx={1.2} fill="#ffb020" />
      <path d="M 23 11 L 26.5 14 L 23 17" stroke="#3df0a0" strokeWidth={1.6} fill="none" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

export function TopBar({ snap }: { snap: Snapshot }) {
  return (
    <header className="topbar">
      <a className="brand" href={REPO}>
        <Mark />
        <span className="word">Skydive</span>
        <span className="tag">desktop-agent runtime</span>
      </a>
      <div className="chips">
        <span className={`chip gate ${snap.gateOpen ? 'open' : 'closed'}`}>
          <i />
          gate {snap.gateOpen ? 'open' : 'closed'}
        </span>
        <span className="chip">
          generation <b>{snap.generation}</b>
        </span>
        <span className="chip sim" title="A small model of the core runs in your browser. The Rust core is in the repository.">
          simulated session
        </span>
        <a className="chip link" href={REPO}>
          Source ↗
        </a>
      </div>
    </header>
  );
}

const PROMISES = [
  {
    title: 'The model has no hands',
    text: 'Every click, keystroke and pause starts as a proposed action that names the frame it was reasoned on. The core binds it, classifies its risk, and only then mints a one-shot permit. The executor will not touch the operating system without one.',
  },
  {
    title: 'Stop is one step',
    text: 'Closing the gate and advancing the generation happen together. Anything without a permit is void in the same step. A permit issued a moment too late is turned back by the executor’s final read. Nothing is left half-cancelled.',
  },
  {
    title: 'Past the last gate, it runs through',
    text: 'Once the OS calls may have started, the action is finished, observed, and recorded with evidence. It is never reported as cancelled, because nobody can prove the input did not arrive.',
  },
  {
    title: 'Dispatched is not succeeded',
    text: 'An action is Succeeded only when a later frame shows the effect. “I’m done” from the model is a claim too: the core puts it to you as a question, and the task ends when you agree, or when you stop it. Audio and screen capture never stop for an action, a model, or a slow disk.',
  },
];

export function Explainer() {
  return (
    <section className="explainer">
      <div className="ex-head">
        <h2>What you just watched</h2>
        <p>
          This page runs a small model of the core in your browser, so its rules can be seen. The real one is Rust, and it keeps the same ones: nine gate tests and a few thousand random
          sessions check them on every change.
        </p>
      </div>
      <div className="ex-grid">
        {PROMISES.map((promise, index) => (
          <article className="promise" key={promise.title}>
            <span className="ex-num">0{index + 1}</span>
            <h3>{promise.title}</h3>
            <p>{promise.text}</p>
          </article>
        ))}
      </div>
      <div className="ex-cta">
        <a className="btn primary" href={DESIGN}>
          Read the design
        </a>
        <a className="btn ghost" href={REPO}>
          Source on GitHub
        </a>
        <span className="ex-note">MIT · Linux (X11) first · any model, cloud or local</span>
      </div>
    </section>
  );
}

export function Footer() {
  return (
    <footer className="footer">
      <p>
        <b>Unofficial project.</b> Not affiliated with, endorsed by, or connected to OpenAI. <b>OpenAI Skydive</b> is a product of OpenAI; this is an independent, open-source runtime
        inspired by it.
      </p>
    </footer>
  );
}

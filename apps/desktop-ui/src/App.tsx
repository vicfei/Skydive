import { useCallback, useEffect, useRef, useState } from 'react';
import { TERMINAL, SimCore, type Snapshot } from './sim/core';
import { Screen } from './components/Screen';
import { Pipeline } from './components/Pipeline';
import { ActionList, ApprovalCard, Controls, EventLog, Kpis, Scenarios, TaskCard, Verdict, type Scenario } from './components/Panels';
import { Explainer, Footer, TopBar } from './components/Explainer';

export default function App() {
  const [sim, setSim] = useState(() => new SimCore());
  const [snap, setSnap] = useState<Snapshot>(() => sim.snapshot());
  const [speed, setSpeed] = useState(0.25);
  const speedRef = useRef(speed);
  const stopRef = useRef<() => void>(() => undefined);

  useEffect(() => {
    speedRef.current = speed;
  }, [speed]);

  // The simulation keeps its own clock; this only turns the crank.
  useEffect(() => {
    let raf = 0;
    let last = performance.now();
    let stamp = '';
    const loop = (t: number) => {
      const dt = Math.min(64, t - last);
      last = t;
      sim.tick(dt * speedRef.current);
      const next = sim.snapshot();
      const key = `${next.events[0]?.seq ?? 0}|${next.running ? Math.floor(next.now / 10) : 0}`;
      if (key !== stamp) {
        stamp = key;
        setSnap(next);
      }
      raf = requestAnimationFrame(loop);
    };
    raf = requestAnimationFrame(loop);
    return () => cancelAnimationFrame(raf);
  }, [sim]);

  const act = useCallback(
    (fn: (core: SimCore) => void) => {
      fn(sim);
      setSnap(sim.snapshot());
    },
    [sim],
  );
  const stop = useCallback(() => act((core) => core.stop()), [act]);
  useEffect(() => {
    stopRef.current = stop;
  }, [stop]);

  /** A fresh session. With `at`, a Stop is queued to land the moment an action reaches that phase. */
  const launch = useCallback((at?: Scenario) => {
    const next = new SimCore();
    next.startTask();
    if (at) next.arm('stop', at, `Stop, queued for ${at}`);
    setSim(next);
    setSnap(next.snapshot());
  }, []);

  // The page should be alive the moment it opens.
  useEffect(() => {
    const id = window.setTimeout(() => launch(), 700);
    return () => window.clearTimeout(id);
  }, [launch]);

  // Space or Escape stops, unless the key would go to a control that needs it.
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.code !== 'Space' && event.code !== 'Escape') return;
      const target = event.target as HTMLElement | null;
      if (target && target.closest('button, input, textarea, select, a')) return;
      event.preventDefault();
      stopRef.current();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  const live = snap.actions.find((action) => !TERMINAL.has(action.phase)) ?? null;
  const settled = [...snap.actions].reverse().find((action) => TERMINAL.has(action.phase)) ?? null;

  return (
    <div className="app">
      <TopBar snap={snap} />
      <main className="console">
        <aside className="col left">
          <TaskCard snap={snap} />
          <Controls
            snap={snap}
            onStop={stop}
            onResume={() => act((core) => core.resume())}
            onTakeover={() => act((core) => core.takeover())}
            onRun={() => launch()}
          />
          <ApprovalCard snap={snap} onDecide={(id, allow) => act((core) => core.decide(id, allow))} />
          <Scenarios onPick={(at) => launch(at)} />
          <ActionList actions={snap.actions} />
        </aside>

        <section className="col center">
          <Screen snap={snap} live={live} settled={settled} speed={speed} onSpeed={setSpeed} />
          <Pipeline snap={snap} live={live} />
          <Verdict action={settled} snap={snap} />
        </section>

        <aside className="col right">
          <Kpis latencies={snap.latencies} />
          <EventLog events={snap.events} />
        </aside>
      </main>
      <Explainer />
      <Footer />
    </div>
  );
}

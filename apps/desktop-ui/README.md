# Skydive — the interactive page

A single page that shows what the core promises, by letting you test it. A scripted model proposes actions, the core permits them, a virtual desktop changes, and every event lands in a log beside it. Press Stop whenever you like, take over, refuse an approval, or queue a Stop to land at a chosen gate and see what the core does with it.

> **This is a simulation.** The page runs a small TypeScript model of the core in your browser. It is not the Rust core in `../../crates/`, and its latency numbers are made up. It keeps the core's rules and uses the names the core writes to its log, so that the rules can be watched; the real thing is checked by the gate tests in the repository.

## Run it

You need Node 20 or later.

```sh
npm install
npm run dev       # http://127.0.0.1:5173
npm test          # the model is held to the core's promises
npm run build     # type-checks, then builds to dist/
npm run preview   # serves dist/ at http://127.0.0.1:4173
```

`package-lock.json` names the public npm registry and nothing else, and CI refuses a lockfile that points at a mirror. If your npm is configured to use one, write the lockfile with `npm install --registry=https://registry.npmjs.org/`.

## What you can try

- **Stop.** The gate closes and the generation advances in one step. Anything without a permit is void in that step.
- **Stop after the permit, before L2.** The executor's last read of the gate turns the permit back. Nothing reaches the desktop.
- **Stop after L2.** The OS calls have begun, so the action runs through, is checked against a frame, and is recorded as `Succeeded`.
- **Take over.** Moving the mouse or typing is treated exactly like Stop.
- **Deny an approval.** A medium-risk action never dispatches without you, however long it waits, and a refusal is final.
- **Resume.** A new generation: the model starts from a fresh keyframe and nothing proposed before is reused.

## Layout

| Path | What it is |
|---|---|
| `src/sim/core.ts` | The model: a task, a scripted plan, the action states, the gates, a log with sequence numbers |
| `src/sim/core.test.ts` | The promises, checked against the model |
| `src/components/Screen.tsx` | The virtual desktop and where the agent is aiming |
| `src/components/Pipeline.tsx` | The loop: model, gateway, core, executor, desktop, and the frames coming back |
| `src/components/Panels.tsx` | Task, controls, approval, the event log, the latency panels |
| `src/components/Explainer.tsx` | What was just watched, in four promises |
| `src/styles.css` | The look |

Playback runs at quarter speed by default, so the gates can be seen; the latency panels report the model's own clock, not the playback's.

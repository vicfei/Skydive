<div align="center">

# Skydive

**An open, real-time desktop-agent runtime. The model only proposes actions; a small core decides, dispatches and records every one, so you can always stop it, take over, and replay exactly what happened.**

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![Design: v0.2.5](https://img.shields.io/badge/design-v0.2.5-blue.svg)](docs/architecture/design.md)
[![Status: pre-release](https://img.shields.io/badge/status-pre--release-orange.svg)](#status)
[![First platform: Linux X11](https://img.shields.io/badge/platform-Linux%20X11%20first-2F3437?logo=linux&logoColor=white)](#roadmap)

*Linux (X11) first · any model, cloud or local · Rust core*

</div>

> **Unofficial project.** Not affiliated with, endorsed by, or connected to OpenAI.
> OpenAI announced a ChatGPT feature called Skydive on 2026-12-14. This repository is an independent,
> open-source runtime inspired by it. On this page, **OpenAI Skydive** always means their product.

## Why this exists

OpenAI Skydive showed what a persistent, audio-visual desktop agent feels like: you talk, it watches your screen, and it acts while you are still speaking. It is a closed feature of the ChatGPT macOS app, and within days a wave of open-source "voice + screenshot" clients followed.

This project works on a different layer: the runtime that sits between a model and your desktop.

Most agent loops look like this:

```text
screenshot → upload → reason → act → screenshot
```

That structure makes three things hard. The agent is blind while it acts. Cancelling an action that is already in flight is ill-defined. And nothing keeps an honest record of what ran, what it was based on, and why it was allowed.

## What makes the core different

1. **The model has no hands.** It can only emit a *proposed action*. Only the core can mint a one-shot *dispatch permit*, and the executor will not touch the operating system without one.
2. **Perception never stops.** Audio and screen capture run on dedicated threads and are never blocked by actions, the model, the UI, or disk writes.
3. **Every action carries its evidence.** Session, task, generation, model epoch, the frame it was based on, where that basis came from (declared by the model or inferred by the adapter), its risk class, and its expiry.
4. **Stale intent cannot act.** A new instruction, Stop, or you touching the mouse advances the generation. Undispatched actions from the old generation fail closed. Actions that already reached the OS are reported as such, never as "cancelled".
5. **Dispatched is not succeeded.** An action is `Succeeded` only with recorded evidence. A crash during dispatch leaves it `Unknown` and it is never retried automatically, because nobody can prove whether the OS received the input.
6. **Bounded everywhere, testable without a model.** Every queue has a capacity and an overflow policy. A fake model, a virtual desktop, and a virtual clock replay the whole state machine deterministically.

## How it works

```mermaid
flowchart LR
    Mic[Microphone] --> Audio[Audio capture]
    Screen[Screen] --> Video[Video capture]
    User[Your text / Stop / take-over] --> Control[Control input]

    Audio --> Core[Rust core runtime]
    Video --> Core
    Control --> Core

    UI[Desktop UI] <-->|sessions, approvals, overlay, status| Core
    Core <-->|normalised media, incremental output| Gateway[Model gateway]
    Gateway <-->|vendor or local protocol| Model[Model server]

    Core -->|Dispatch permit| Executor[Desktop executor]
    Executor --> OS[Operating system]
    OS --> Screen

    Core --> Log[(Event log / snapshots)]
    Core --> Metrics[Metrics and replay]
```

One rule never bends: the UI and the model server never call the desktop directly. Everything goes through the core.

## Status

| | |
|---|---|
| Design | **v0.2.5**: architecture, data model, action state machine, storage, threat model, tests and benchmarks |
| Core | **P0 (virtual core) runs end to end**: a scripted model → the core → a virtual desktop, with a SQLite event log, crash recovery and deterministic replay. The eight P0 gate tests and a property-test suite pass in CI. **The core asks before it ends a task**: when the model says the task is done, that is put to the user as a question, and the task ends only when they agree or when they stop it |
| Model side | **A model gateway runs the loop**: every adapter sits behind one trait, and a scripted model drives the core without a test harness. **The core's sockets are in place**: a model and a user in other processes run the same loop over Unix sockets, each role on its own socket and allowed only what its role may send. **One adapter is written for a real model**, behind any OpenAI-compatible chat API; it has been run end to end against a local stand-in, once against a real endpoint on the virtual desktop (DashScope, `qwen3-vl-plus`), and **since 2026-12-25 on the real desktop**: three requests, ~11 s wall clock, the typing seen, the end `UserConfirmed` after the keystrokes were proven to have arrived. The same task with no model in the loop runs in 2.3 s. Local-model adapters are next |
| Interactive page | **Live at https://vicfei.github.io/Skydive/** ([source](apps/desktop-ui)): a small model of the core, so Stop, take-over, the three gates and the question "is the task done?" can be watched and replayed in a browser |
| Runs on a real desktop | **Started 2026-12-17 (P1)**: the X11 backend — screen capture, XTEST pointer and keys, hold-and-restore — passes on Xvfb in CI. **Since 2026-12-23 the whole loop runs on a real desktop session**: a real xterm on a real X server, a click the screen confirms (`MachineChecked`), typing that is seen (`Observed`), an end the user agrees to (`UserConfirmed`), and a crash between press and release whose ledger the next process puts back (`crates/desktop-x11/examples/`). The overlay and the semantic probe are next |
| Install | Nothing to install yet: there is no binary, only the library crates, their tests, and the web page |

We published the design first on purpose. The hard part of a desktop agent you can trust is not the voice. It is the semantics of stopping, taking over, and recovering, and those are cheap to fix on paper and expensive to fix in code. Every promise in the design is tagged with the phase from which it holds (Appendix E), so a goal cannot be mistaken for a capability.

### Watch the core hold its promises

You need a Rust toolchain, `protobuf-compiler` and `libsqlite3-dev`. Then, from a checkout:

```sh
cargo test -p skydive-core --test p0_gates
```

Nine tests run in about half a second on a paused clock. Each one is a promise from the design, kept against a hostile schedule: Stop landing between a proposal and its permit, a proposal from a model epoch that is already gone, a crash with a button held down, storage refusing the audit record. The property suite then throws a few thousand random sessions at the same core and checks what must always hold.

### Watch it in a browser

**Open <https://vicfei.github.io/Skydive/>.** Nothing to install.

The same promises, as something to play with. [`apps/desktop-ui`](apps/desktop-ui) runs a small TypeScript model of the core: a scripted model proposes, the core permits, a virtual desktop changes, and every event lands in a log beside it. Press Stop whenever you like, or queue one to land at a chosen gate and see what the core does with it. And when the model says the task is done, the core asks you whether you agree: say no and the model goes back to the screen, and the task ends only when you say yes, or when you stop it. The page says on its face that it is a simulation, and its model is tested against the same promises (`npm test`). Only a build whose tests pass is published.

[![The interactive page: a proposal waiting for approval, with the loop under the screen and the event log beside it](docs/images/desktop-ui.jpg)](https://vicfei.github.io/Skydive/)

To run it from a checkout instead:

```sh
cd apps/desktop-ui
npm install
npm run dev
```

### Point it at a real model

`crates/model-http` is an adapter for any OpenAI-compatible chat API with vision: each suggestion is one request, carrying the task, what became of the suggestions before it, and the newest frame as a JPEG. The answer is read strictly into one proposal, and the core decides everything else, exactly as with the scripted model.

The same loop runs against a real endpoint from a checkout:

```sh
export SKYDIVE_MODEL_BASE_URL=https://your-endpoint/v1   # or OPENAI_BASE_URL
export SKYDIVE_MODEL_API_KEY=...                         # or OPENAI_API_KEY
export SKYDIVE_MODEL=your-vision-model                   # or OPENAI_MODEL
cargo run -p skydive-model-http --example virtual_task
```

The screen is still the virtual one, so nothing on your desktop is captured or clicked. The model, the HTTP and the core are real. The core asks two kinds of question along the way, may the model type and is the task done; the example answers yes to both, and says so each time.

This has been run end to end against a local stand-in, and once against a real endpoint: DashScope, `qwen3-vl-plus`, on 2026-12-16. Four requests, sixty seconds of wall clock. The click was machine-checked against a post-action frame, the typing went through its approval, and the task ended on the user's agreement to the model's claim of being done. The model's round trip ran 5 to 24 seconds a request, and one proposal was refused for a basis that aged past the limit while its answer was in flight; the model was told, and its next proposal went through. A chat model cannot reference frames, so the gateway infers each proposal's basis and the core re-verifies the target on a fresh keyframe before a permit.

## Roadmap

| Phase | What lands | Gate: what must be true to leave the phase |
|---|---|---|
| **P0 · Virtual core** ✅ | IDs, event envelope, action state machine, scripted model, virtual desktop, SQLite event log, crash recovery, deterministic replay | Eight gate tests pass, among them: Stop before a permit dispatches nothing · a late proposal from an old model epoch is rejected · a crash in dispatch recovers as `Unknown` with no retry · storage failure issues no permit · replay rebuilds the same states. **Met on 2026-12-16; the tests run in CI on every change** |
| **P1 · Real desktop (Linux X11)** 🔧 | **Started 2026-12-17**: the X11 backend (capture, XTEST input, hold-and-restore) passes on Xvfb. **Since 2026-12-23 the loop runs end to end on a real X session**, and the crash-between-press-and-release recovery gate holds there too. Next: the overlay, the semantic probe | Screen capture, real mouse/keyboard backend, overlay, metadata recorder | Probes pass for input-source detection, input-state recovery after a crash, overlay exclusion from capture, and process isolation |
| **P2 · Continuous media + cloud model** 🔧 | **Started 2026-12-16**: audio ring buffer, bounded frame mailbox with keyframe scheduling and a frame-age limit, model gateway with a scripted adapter and one for an OpenAI-compatible chat API, one socket per role for peers in other processes. Next: a run against a real endpoint, local adapters, epoch recovery | Media keeps flowing during actions · slow media never blocks Stop · every queue bounded, frame age observable |
| **P3 · Local model** | Python model server, optional background GUI planner | Same test set comparable with the cloud route |
| **P4+** | Incremental actions and safe preparation · performance and soak testing · macOS and Windows | |

Three feasibility probes (semantic, model capability, X11 desktop) run in parallel with P0. Details are in §21 of the design document.

## How it relates to OpenAI Skydive

Facts about OpenAI Skydive below are taken from OpenAI's public material as of 2026-12-16 ([announcement](https://openai.com/index/meet-skydive), [help page](https://learn.chatgpt.com/docs/features/skydive)).

| | OpenAI Skydive | This project (target) |
|---|---|---|
| Where it runs | ChatGPT desktop app, macOS 26 or later | Linux (X11) first; macOS and Windows later |
| Who can use it | Pro plans outside the EEA, UK and Switzerland; Business Premium seats | Anyone, self-hosted |
| Model | OpenAI's, inside ChatGPT | Any realtime model, cloud or local |
| Developer access | No API or SDK documented | Open protocol, Rust core, pluggable model adapters |
| Stop and take-over | Stop cancels the current action; moving the mouse or typing takes over | The same idea, made auditable: a defined point after which no new dispatch can start, and in-flight actions are never reported as cancelled if they might have run |
| Record of what happened and why | Not covered in public documentation | Every action bound to its basis; full event log; deterministic replay; benchmarks that separate machine-verified success from model-claimed success |

## Design document

- **[Architecture, data model and detailed design, v0.2.5 (English)](docs/architecture/design.md)**, the current source of truth
- [Original design, v0.1.0 (Chinese)](docs/architecture/design.zh-CN.md), archived exactly as reviewed and superseded by the English edition
- [What changed and why](docs/architecture/design.md#appendix-d-changelog), appendix D of the design

## Contributing

- **Design review.** Read the design and open an issue for anything that is contradictory, underspecified, or unsafe. The most valuable findings so far have come from exactly that.
- **Probes.** The three feasibility probes in §21.2 need people with a real Linux desktop and access to realtime models. Each one writes its method and results to a `REPORT.md`.
- **Code.** P0 starts from the repository layout in §3.6 of the design. Issues labelled `good first issue` will follow once the workspace exists.

Watch **Releases** to be notified when the first runnable build lands.

## License

[MIT](LICENSE)

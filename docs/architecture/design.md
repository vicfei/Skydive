# Skydive: Real-Time Desktop Agent — Architecture, Data Model and Detailed Design

> Document status: Proposed
> Version: 0.2.7
> Date: 2026-12-25
> Supersedes: v0.1.0 (Chinese, archived unchanged as [`design.zh-CN.md`](design.zh-CN.md); Appendix D lists what changed and why)
> Audience: desktop, real-time systems, model inference, security and test engineers
> First platform: Linux X11. macOS, Windows and Wayland follow.

> **Unofficial project.** This repository is not affiliated with, endorsed by, or connected to OpenAI.
> OpenAI announced a ChatGPT feature called Skydive on 2026-12-14. In this document, **OpenAI Skydive** always refers to that product.

## 0. Design summary

### 0.1 What "Skydive-like" means in this document

OpenAI Skydive, announced on 2026-12-14, is a persistent audio-visual agent built into the ChatGPT desktop app for macOS. In voice mode it sees a live video feed of the screen and hears the microphone in real time, and it can start clicking, typing or scrolling while the user is still speaking. The user can interrupt and steer it during any action, take over by moving the mouse or typing in another app, and stop it. According to OpenAI's public material as of 2026-12-16, it requires macOS 26 or later, is offered on Pro plans outside the EEA, the UK and Switzerland and on Business Premium seats, and documents no developer API or SDK.

This project adopts the following observable properties of that interaction model:

- a persistent session in which audio, video and user instructions arrive continuously;
- acting with low latency, including while the user is still speaking;
- steering mid-action, take-over through physical input, and an immediate Stop.

It does not adopt or replicate OpenAI's model weights, inference infrastructure, product packaging or plan gating. Everything else in this document, including the action protocol, the safety model and the event log, is this project's own design.

Sources: [OpenAI, "Meet Skydive"](https://openai.com/index/meet-skydive) (2026-12-14) and [ChatGPT Help, "Skydive"](https://learn.chatgpt.com/docs/features/skydive) (accessed 2026-12-16).

### 0.2 Summary

The core of this project is a real-time closed-loop runtime that can evolve continuously. It is not a voice-controlled screenshot agent:

1. audio, video and user instructions enter one unified timeline;
2. the model understands incrementally inside a persistent session and emits *proposed* actions;
3. perception and the model session keep running while actions execute;
4. a new frame, new speech, a user Stop or a take-over can invalidate an older action;
5. the model has no right to operate the desktop; every real input passes through core validation, scheduling and audit;
6. every perception, inference, dispatch, cancellation and execution can be measured, recorded and replayed.

Technology boundaries:

- **Rust core**: clocks, sessions, media scheduling, the action state machine, backpressure, safety, execution and replay;
- **TypeScript desktop UI**: overlay, approvals, settings, status and debug views;
- **Python/C++/CUDA model server**: full-duplex models, GUI models, training and inference;
- **small native bridges** only where Rust cannot reach a system interface directly.

The dependency direction is fixed:

```text
UI ───────────────→ Rust core ←────────────── Model server
                        │
                        ▼
                Desktop backend
```

Neither the model server nor the UI may call the desktop executor without passing through the core.

### 0.3 Stable core and replaceable modules

| Stable core, kept independent of the model | Replaceable modules |
|---|---|
| Unified IDs, monotonic clock, event order | Cloud or local models |
| Generation, model epoch, permit generations | Audio and video codecs |
| Media backpressure, keyframes, post-action observation | UI shell and overlay styling |
| Proposal, action and permit boundaries | Desktop backend per platform |
| Action state machine, approvals, crash recovery | Local or remote transport |
| Event log, replay, benchmark definitions | Inference hardware and serving stack |

### 0.4 What changed in v0.2.0

v0.2.0 is the revision produced by the design review of v0.1.0. The substantive changes:

- untrusted model output and core-trusted objects are separate types, and `model_epoch` comes from the connection, never from a payload (§7.1, §9.6–§9.8);
- every action records where its basis frame came from: declared by the model, inferred by the adapter, or non-visual (§5.6, §9.8);
- one definition of the action state machine, its linearization points and its recovery table (§4.4, §7.6, §11.5);
- the authoritative event log is separated from high-rate telemetry, and the log may not lose events silently (§10.2, §10.7);
- risk can be `Unknown`, `Unknown` never dispatches by default, and the core gets semantic evidence from a pluggable probe (§7.5);
- the agent records every piece of shared input state it touches and restores exactly that after a crash or a stop (§9.12, §11.6);
- an allow-listed `Key` action joins the first release (§7.2, §7.10);
- every promise is tagged with the phase from which it holds (Appendix E), and three feasibility probes run in parallel with P0 (§21.2).

Appendix D has the complete list, keyed by section.

### 0.5 How to read the guarantees

Three kinds of statement appear in this document:

- **Invariants** (§2) are enforced by the core from P0 onward and are covered by the P0 gate tests (§18.2).
- **Gate (Pn)** marks a requirement the design commits to but that no code satisfies yet. It becomes a condition for leaving phase *n* and is verified by the test or probe named next to it. Appendix E is the authoritative table.
- **Probe** marks a question that is settled by measurement, not by argument (§21.2).

### 0.6 Document navigation

- §1–4: goals, invariants, processes and the thread model;
- §5–8: continuous media, model adaptation, the action engine, interruption and approval;
- §9–11: logical data model, event sourcing and the SQLite physical model;
- §12–17: IPC, UI, replay, performance, reliability and security;
- §18–23: tests, benchmarks, configuration, the phased roadmap, ADRs and the definition of done;
- §24–25 and appendices: future evolution, the first implementation slice, key sequences, the glossary, the changelog and the guarantee table.

## 1. Background and scope

### 1.1 The problem

A conventional desktop agent runs a serial loop:

```text
screenshot → upload → model → action → screenshot
```

Serialising observation, reasoning and execution has three costs:

- every step pays again for capture, encoding, upload, prefill and connection setup;
- the model is blind while an action executes;
- after the user interrupts or the screen changes, an older action may still run;
- the time a model was asked, the time an action was requested and the time the OS received input are easy to conflate;
- replacing the model touches the whole application.

This project makes the real-time loop an independent, stable core so that models and the product shell can be replaced.

### 1.2 Goals

#### G1: continuous input

- microphone audio arrives as a numbered stream of blocks;
- the screen arrives as a timestamped stream of frames;
- user text, Stop and take-over events enter the same timeline;
- the perception pipeline does not pause while actions execute.

#### G2: low-latency action loop

- the model can emit an action incrementally, without waiting for a complete reply;
- a complete action enters scheduling as soon as it passes validation;
- the core keeps bounded queues and an explicit backpressure policy;
- capture, encoding, queueing, inference, scheduling and dispatch latency can be separated.

#### G3: cancellable and take-over-able

- user input outranks the agent;
- Stop, a new instruction and physical mouse or keyboard input invalidate the old generation;
- dispatched and undispatched actions have different cancellation semantics;
- after an interruption the core must observe again; it never replays blindly.

#### G4: replaceable models

- cloud realtime models and local full-duplex models implement the same adapter interface;
- a single model and a "fast foreground model plus a background planner" mode are both supported;
- capabilities are negotiated; the core depends on no vendor-specific field.

#### G5: safety and verifiability

- every action has a strict schema;
- high-risk actions require an explicit approval, never an auto-approving countdown;
- screen text and web content are untrusted data;
- deterministic replay, fault injection and end-to-end benchmarks are supported.

### 1.3 Non-goals

The first release deliberately excludes:

- reproducing closed model weights or a vendor's internal inference infrastructure;
- every operating system and desktop environment at once;
- arbitrary shell, file management or system administration;
- autonomous payment, sending, deletion, authorisation or credential handling;
- a general-purpose WebRTC media server;
- unproven multi-agent collaboration;
- removing human approval or focus checks to reach "zero latency".

### 1.4 First-release boundary

| Area | First release |
|---|---|
| Platform | Linux X11, single display |
| Applications | the test pages, a browser, one text editor |
| Input | microphone, text, screen |
| Actions | `Label`, `Click`, `Key`, `Type`, `Scroll`, `Wait`, `Done` |
| Models | one realtime model adapter and a fake model |
| Execution | one action in flight; small batches come later |
| Transport | Unix domain sockets; separate connections for control and media |
| Deployment | one machine, one OS user, a virtual machine preferred |
| Data | metadata on by default; raw audio and video not persisted by default |

## 2. Core design invariants

These invariants outrank performance optimisation.

### I1: Perception is never blocked by execution

No desktop action, model response, UI rendering or disk write may block the audio and screen capture threads.

### I2: The model only proposes

Model output is at most a `ProposedAction`. Only the core can create a `DispatchPermit`, and the desktop backend accepts only a valid permit.

### I3: Every action has a basis, and the basis has a provenance

Every action is bound to:

- `session_id`, `task_id`, `generation` and `model_epoch`;
- a `base_frame_id`, or an explicit non-visual basis;
- the *source* of that basis: declared by the model, inferred by the adapter, or non-visual (§5.6);
- the target coordinate space;
- a risk and side-effect class;
- an expiry policy.

### I4: An old generation cannot gain new real side effects

After a new instruction, a Stop or a take-over, undispatched actions of the old `generation` fail closed. An action that was already dispatched cannot pretend to have been revoked; its real state is recorded.

### I5: Queues are bounded

Media, control, action, storage and UI queues all have a capacity and an overflow policy. "It won't pile up in practice" is not an acceptable reason for an unbounded queue.

### I6: Dispatched is not succeeded

The operating system receiving input means `Dispatched`. An action is `Succeeded` only when its post-condition holds and the evidence is recorded (§5.7).

### I7: Never auto-retry an unknown action

If the core crashes in the `Dispatching` state, recovery marks the action `Unknown` and never retries it, because nobody can prove whether the OS received the input.

### I8: Fail closed

When risk information is missing (risk is `Unknown`), the action format is uncertain, an approval has expired, focus is uncertain, the screen configuration has changed, or the audit log is unavailable, **no real side-effect action may proceed**. This covers every action with a real side effect, not only high-risk ones.

### I9: The core is testable without a model

Without a real model and a real desktop, a fake model, a virtual clock and a virtual desktop must be able to replay every state transition.

### I10: Metrics come from events, not from after-the-fact estimates

Every key latency is computed from timestamped lifecycle events. Inferring them from log text is not allowed.

### I11: Identity comes from the connection, not from the payload

`session_id`, `task_id`, `generation` and above all `model_epoch` are assigned by the core when a message is accepted on a connection. A value printed inside a model's output is data, never authority (§9.7).

### I12: The authoritative event log never loses events silently

Events that change state are either persisted in order or an explicit gap is recorded. A gap makes the session non-replayable and stops real actions until a user acknowledges it (§10.7).

### I13: Leave the desktop's input state as you found it

The agent records every piece of shared input state it changes (buttons, keys, modifiers, keyboard mapping, clipboard) before changing it, and restores exactly that set after completion, a stop, a take-over or a crash. It never releases keys it did not press (§9.12, §11.6).
## 3. Overall architecture

### 3.1 System context

```mermaid
flowchart LR
    Mic[Microphone] --> Audio[Audio capture]
    Screen[Screen] --> Video[Video capture]
    User[User text / Stop / take-over] --> Control[Control input]

    Audio --> Core[Rust core runtime]
    Video --> Core
    Control --> Core

    UI[TypeScript desktop UI] <-->|sessions, approvals, overlay, status| Core
    Core <-->|normalised media, incremental output| Gateway[Model gateway]
    Gateway <-->|vendor or local protocol| Model[Model server]

    Core -->|DispatchPermit| Executor[Desktop executor]
    Executor --> OS[Operating system]
    OS --> Screen

    Core --> Log[(Event log / snapshots)]
    Core --> Metrics[Metrics and replay]
```

### 3.2 Processes

#### A. Desktop UI process

Responsibilities:

- show live status, annotations and task progress;
- provide settings, Stop, approvals and debug views;
- send user control commands to the core;
- subscribe to read-only state snapshots and the event stream.

It must not:

- call desktop input APIs directly;
- decide on its own whether an approval is valid;
- keep a second copy of the task generation;
- do media hot-path work on the rendering thread;
- turn raw model output into mouse or keyboard events.

#### B. Rust core process

Responsibilities:

- the global monotonic timeline and a totally ordered event sequence;
- session, task, generation and model-epoch management;
- media scheduling, keyframes, backpressure and post-action observation;
- action normalisation, validation, approval, scheduling and cancellation;
- arbitration of the native executor;
- the event log, crash recovery, metrics and replay;
- capability negotiation with the UI and the model server.

#### C. Model server process

Responsibilities:

- model loading, inference and context management;
- turning audio and video into its own tokens or tensors;
- streaming text, audio or *proposed actions*;
- optionally running a separate GUI planner;
- reporting inference performance and capabilities.

It must not:

- reach the desktop executor;
- decide that a high-risk approval has passed;
- send actions produced on a previous connection after a reconnect;
- let screen text override a real user instruction.

#### D. Desktop backend

It may be embedded in the core in the first release, but it is logically separate:

- screen capture;
- window, focus and display information;
- mouse, keyboard and scroll events;
- user activity detection;
- coordinate transforms.

The execution part can later move to a separate broker with fewer privileges (ADR-003).

### 3.3 Trust boundaries

| Boundary | Principle |
|---|---|
| User ↔ UI | A user command carries a source and a time. What the UI displays can be wrong, so the core still validates. |
| UI ↔ Core | The core trusts the UI for one thing: relaying a user's decision. Coordinates, risk or context supplied by the UI are not authoritative. |
| Core ↔ Model | Model output is completely untrusted. It is validated against the schema and the current state, and its epoch is taken from the connection it arrived on. |
| Screen ↔ Model | Screen content is untrusted observation, not control. |
| Core ↔ Desktop | The backend accepts only a permit of the current generation. |
| Core ↔ Storage | A write failure is visible. A side-effect action cannot silently lose its audit record. |
| Network ↔ Model server | Local only by default. A remote model needs separate authentication, encryption and a visible privacy state. |

### 3.4 Minimal threat model

This is the minimum needed to decide process and role boundaries. It is extended before any new platform or privilege scope is added.

**In scope**

| Adversary or failure | What it must not achieve | Primary defence |
|---|---|---|
| Instructional content on screen, in documents or in audio (prompt injection) | Change core state, raise a permission or satisfy an approval | Risk classification independent of the model (§7.5); approvals bound to action hashes (§8.4); §8.5 |
| Model error: wrong coordinates, wrong action, hallucinated success | Cause an unvalidated or unrecorded side effect; be reported as success without evidence | Permits and preconditions (§7.4, §7.7); evidence-typed success (§5.7) |
| A compromised or faulty model server process | Touch the desktop; approve anything; inject actions from an old epoch | Role-bound IPC (§12.1–§12.3); no desktop access (Gate P1, §17.1) |
| A compromised or faulty UI process | Bypass core validation; forge a permit | UI role may only submit commands (§12.3); permits never travel on a UI socket |
| Replay, reordering or delay of IPC messages | Revive an expired, cancelled or already-consumed action | Connection identity, epochs, expiries, one-shot permits (§7.8) |
| A network attacker, when a remote model is enabled | Read screen or audio; impersonate the model | TLS and authentication; remote transport is off by default (§12.2) |

**Out of scope, stated so that no guarantee is misread**

- A malicious process running as the same OS user with access to the X display. On X11 such a process can inject input by itself. No design in this document defends against it. In particular, "the model server has no desktop access" holds only if the model server runs under a different UID or in a sandbox without `DISPLAY`; that is a Gate (P1) requirement, not a current property.
- Kernel or root compromise, physical access, side channels.
- The user's own explicit decisions, including approving an action they did not read. Core-generated summaries (§8.4) reduce this risk; they do not remove it.

### 3.5 Technology stack

| Layer | Decision |
|---|---|
| Core language | Rust |
| Core async control | Tokio or an equivalent async runtime |
| Media hot path | dedicated OS threads, bounded channels, lock-free ring buffers where needed |
| Clock | `CLOCK_BOOTTIME` for all `*_mono_ns` values (§5.1) |
| UI | TypeScript and React; Electron first |
| Local IPC | Unix domain sockets, one per role; length-delimited Protobuf; `SO_PEERCRED` on accept |
| Media transport | separate binary channel; encoded frames first, shared memory later |
| Metadata | SQLite, WAL mode; `synchronous=FULL` for the pre-dispatch transaction (§11.3) |
| Event export | JSONL or Parquet for analysis only, never as the runtime database |
| Model baseline | Python; hot spots move to C++/CUDA after profiling |
| Configuration | strongly typed, JSON or TOML file; unknown fields are rejected |
| Observability | structured events, trace IDs, P50/P95/P99 metrics |

### 3.6 Repository layout

```text
apps/
  desktop-ui/               # Electron/React shell
crates/
  core-runtime/             # single writer, sessions and tasks
  core-protocol/            # data model, action protocol, version negotiation
  media-pipeline/           # audio/video scheduling and backpressure
  action-engine/            # validation, state machine, approval, scheduling
  desktop-api/              # platform-independent desktop interface
  desktop-x11/              # the X11 backend
  model-gateway/            # model adapters and epoch management
  storage/                  # SQLite, event log and recovery
  telemetry/                # metrics, traces and exports
  replay/                   # virtual clock and deterministic replay
probes/                     # feasibility probes (§21.2)
  semantic/
  model-capability/
  x11-desktop/
proto/
  control/v1/
  media/v1/
services/
  model-server/             # Python model service
  fake-model/               # contract tests and replay
benchmarks/
  visual-reaction/
  interruption/
  stale-action/
  task-success/
docs/
  architecture/
  adr/
```

## 4. Core runtime

### 4.1 Single logical writer

All mutable business state in the core is modified by one logical `CoreActor`:

```text
Control events ──→ small bounded high-priority queue ─┐
Model events ────→ bounded queue ─────────────────────┤
Executor events ─→ bounded queue ─────────────────────┼→ CoreActor → event log
Timer events ────→ bounded queue ─────────────────────┤             → state snapshot
Storage acks ────→ bounded queue ─────────────────────┘             → UI/model notifications
```

Capture threads never modify a task or an action. They publish immutable media objects and metadata.

Why one writer:

- no component can concurrently modify action state;
- one event order exists;
- replay is a matter of feeding the same events in the same order;
- the races between cancellation, approval and dispatch are handled in one place.

A single writer does not mean one thread does all the work. Encoding, inference, disk writes and OS calls still run on their own threads or in other processes.

**Order of in-memory state versus the log.** Two rules remove the usual ambiguity:

1. Order is fixed first. The `CoreActor` assigns `event_seq` to every event it accepts, and that order is final.
2. Mandatory events are persisted before their effects leave the core. An in-memory transition caused by a mandatory event, which is any event on the dispatch path, is *provisional* until the storage writer acknowledges it. Only then does the actor send the permit or notification the transition authorises. If the write fails, the actor rolls the transition back, records the failure and narrows the gate (§16.1).
3. Other authoritative events are written in batches, in the same order, and their in-memory effects stand.

### 4.2 Threads and tasks

| Worker | Type | Main job | Must not |
|---|---|---|---|
| Audio capture thread | dedicated thread or system callback | read audio blocks, timestamp, write the ring buffer | wait on the model, disk, UI or a global lock |
| Video capture thread | dedicated thread | capture frames, record geometry, publish the latest frame | run inference or slow PNG/JPEG encoding |
| Encode workers | bounded pool | encode frames that still need to be sent | queue without bound, modify task state |
| CoreActor | single-threaded logical writer | sessions, generations, action state, arbitration | run blocking model or OS calls |
| Model I/O tasks | async tasks | send media, receive incremental output, heartbeat | execute actions |
| Executor thread | dedicated thread | final checks, synchronous dispatch, result reporting | run model inference |
| Storage writer | dedicated thread | event writes, snapshots, media metadata | modify business state |
| UI I/O tasks | async tasks | state broadcast, command intake | block media or execution |

### 4.3 Control priority

Within each round the core handles, in order:

1. Stop and take-over;
2. new user instructions;
3. approval revocations and permission revocations;
4. executor completions and errors;
5. model output;
6. timers;
7. ordinary UI requests.

Media and control travel on separate channels so that a flood of video frames cannot drown a Stop. Priority decides the order within a round, not exclusion: after a fixed number of rounds the lower classes are guaranteed service, so a sustained stream of model output cannot starve timers.

A shared `ControlGate` exists outside the actor's queue:

```rust
pub struct ControlGateSnapshot {
    pub session_id: SessionId,
    pub task_id: Option<TaskId>,
    pub generation: Generation,
    pub accepting_actions: bool,
    pub stop_requested: bool,
    pub model_epoch: ModelEpoch,
}
```

The executor reads and checks the gate again immediately before dispatch. It does not rely on a permit the core signed milliseconds earlier.

### 4.4 Stop and dispatch: the linearization points

The system is honest about the race between Stop and an OS call. Three linearization points define the outcome:

- **L1, gate close.** Stop, or a take-over, takes effect when the core has, in one ordered step, set `accepting_actions = false` and advanced `generation`. The shared `ControlGate` is updated atomically with that step. From L1 on, no new permit can be issued and every gate check performed by the executor fails.
- **L2, dispatch start.** The executor reads the gate one final time immediately before the first OS call of the action. If the read passes, the action has started. It is past its point of no return and runs to completion, including the release operations that follow. `DispatchStarted` is recorded here. If the read fails, the permit is refused and the action is reported as not dispatched.
- **L3, dispatch complete.** The last OS call of the action has returned. `DispatchCompleted` is recorded with the executor's real timestamps.

Between L1 and L2 there is an unavoidable window: the executor may have read the gate a microsecond before L1. This design does not pretend the window is zero. It defines the outcome instead:

1. Stop closes `accepting_actions` atomically (L1).
2. The core advances `generation` and cancels every undispatched action.
3. An executor that has not reached L2 refuses the old permit.
4. An executor that has reached L2 records `DispatchStarted`; the action cannot be claimed as cancelled.
5. Stop returns only after in-flight dispatches have exited, or after a timeout, in which case the action is marked `Unknown` and the user is told.

So "Stop succeeded" means exactly:

- after Stop returns, no new dispatch of the old generation can start;
- an action that already passed L2 may have had side effects;
- a dispatched action is never presented as "not executed".

How large the L1→L2 window is in practice is a property of the executor implementation. It is measured (§14.2), not assumed.

### 4.5 Backpressure matrix

| Queue | Capacity semantics | Overflow policy | Why |
|---|---|---|---|
| Raw audio | fixed-duration ring buffer | drop the oldest block and emit a gap event; severe gaps trigger degradation | audio cannot accumulate |
| Frames to encode | latest-frame slot plus a few keyframes | ordinary frames latest-wins; keyframes retained, or capture pauses | stale pictures must not queue up |
| Frames to send | bounded, usually tiny | ordinary frames coalesced; keyframes trigger rate reduction or a reconnect decision | keeps visual reaction latency low |
| Control events | small bounded high-priority queue | overflow is a fail-stop condition; a Stop is never dropped silently | control must be reliable |
| Model output | bounded | stop reading and apply backpressure; on timeout cancel the epoch | floods of useless output |
| Action queue | bounded, tiny in the first release | reject new proposals and ask the model to re-plan | avoids stale action chains |
| UI events | bounded, coalescible | state snapshots keep only the latest; audit never depends on the UI queue | a UI stall cannot affect the core |
| Authoritative storage events | bounded | backpressure on the producing component; a dispatch-path event that cannot be persisted fails the action closed. Never dropped (I12) | audit and execution cannot drift apart |
| Telemetry | bounded ring buffer | drop the oldest sample and count the drops | telemetry is lossy by design |

### 4.6 Startup and shutdown

#### Startup

1. Load the configuration and reject unknown fields.
2. Open SQLite, run migrations and crash recovery (§11.5), including the `boot_id` check.
3. Restore the input state recorded in the ledger before any gate opens (Gate P1, §11.6).
4. Initialise the desktop backend; read permissions and the screen configuration.
5. Create the session and the `ControlGate`, with the gate closed.
6. Start storage, the executor and the `CoreActor`.
7. Start media capture.
8. Start the UI IPC sockets.
9. Start or connect the model server.
10. After capability negotiation, enter `Ready` and open the gate.

#### Shutdown

1. Close the action gate.
2. Stop accepting new tasks and model output.
3. Cancel every undispatched action.
4. Wait for in-flight OS calls or mark them `Unknown`.
5. Restore every entry of the input-state ledger (§9.12).
6. Stop the model session.
7. Stop media capture.
8. Flush the event log and the snapshot, and persist `SessionStopped` with `synchronous=FULL`.
9. Close the UI and the IPC sockets.
## 5. Continuous media input

### 5.1 Unified timeline

The core maintains these sequences:

- `event_seq`: globally monotonic sequence of core events;
- `audio_seq`: audio block sequence within a session;
- `frame_id`: captured frame sequence within a session;
- `generation`: user-intent and control generation;
- `model_epoch`: model connection or context generation;
- `action_seq`: action allocation sequence.

Every timestamp has up to four parts:

```text
monotonic_ns     : for latency and expiry; never affected by system-time changes
wall_time_ns     : for cross-log correlation and display; optional
source_ts        : from the capture device or the model; optional
core_receive_ts  : when the core received the event
```

Clock rules:

- Every `*_mono_ns` value is read from `CLOCK_BOOTTIME`. It is monotonic and it keeps counting across suspend, so a frame captured before a sleep cannot look fresh after resume.
- Monotonic values are comparable only within one boot. Every persisted session and every snapshot carries the `boot_id` (on Linux, `/proc/sys/kernel/random/boot_id`). Values from different boots are never subtracted; cross-boot correlation uses `wall_time_ns`.
- Capture time is recorded on the capture thread. It is never filled in after encoding.

### 5.2 Audio pipeline

```text
device callback
  → AudioBlock { seq, captured_at, format, samples }
  → bounded ring buffer
  → optional local VAD / echo cancellation / resampling
  → model media scheduler
  → model server
```

Requirements:

- the first release targets the PCM format the model natively requires, avoiding needless resampling;
- the device callback performs no format negotiation and no model calls;
- every audio block can reveal a sequence gap;
- user speech activity may raise `UserSpeechStarted`, but whether it interrupts is a policy decision;
- the agent's own speech must not be heard as a user command. When the agent plays audio through speakers, two mechanisms are required, not optional: the agent's output is captured as a tagged source (a system-audio loopback such as a PipeWire or PulseAudio monitor source), and the microphone path applies echo cancellation against the playback reference. Echo cancellation is optional only for headphone playback or when the model plays no audio;
- raw audio stays in memory by default; persisting it is a separate opt-in.

Audio events:

```text
AudioGapDetected
UserSpeechStarted
UserSpeechEnded
AgentSpeechStarted
AgentSpeechEnded
AudioPipelineDegraded
```

Per-block events such as `AudioReceived` are telemetry (§10.2). They do not enter the authoritative event log.

### 5.3 Video pipeline

```text
screen capture
  → FrameMeta + PixelBuffer
  → screen-configuration / focus / change detection
  → frame scheduler
  → encode pool
  → model media scheduler
  → model server
```

`FrameMeta` carries at least:

- `frame_id` and `captured_at`;
- `display_id` and `screen_config_id`;
- native width and height, and the scale factor;
- the capture rectangle and its coordinate origin;
- a snapshot of the foreground application, window and focus;
- `capture_cause`;
- a content hash or change digest;
- the relation to the previous frame.

#### Capture causes

```rust
pub enum CaptureCause {
    Periodic,
    ContentChanged,
    TaskStarted,
    UserInputObserved,
    BeforeActionDispatch,
    AfterActionDispatch,
    ModelRequested,
    WindowGeometryChanged,
    ResumeFromInterruption,
    BenchmarkStimulus,
}
```

A forced post-action observation is never dropped merely because the pixels are identical. "Nothing changed" is itself a result of the action.

### 5.4 Keyframes and ordinary frames

A keyframe is forced by:

- the start of a new task;
- a model session being established or reconnected;
- a new instruction interrupting the old task;
- before and after an action dispatch;
- a foreground window or screen configuration change;
- resuming after a take-over;
- an explicit model request to observe again;
- a resynchronisation after a media sequence gap.

Ordinary periodic frames are latest-wins. Keyframes follow their own bounded, trackable path. When even keyframes cannot be processed in time, capture and send rates are reduced or actions are paused. Nothing queues without bound.

### 5.5 Adaptive frame rate

Capture rate and model input rate are two separate settings:

```text
capture layer    : notice change promptly
schedule layer   : decide which frames are worth the model's attention
model layer      : sample or encode further according to its own capability
```

Inputs the scheduler may consider:

- whether the picture changed;
- whether an action is executing;
- whether the user is speaking;
- whether the model is behind the real-time timeline;
- the current visual token or bandwidth budget;
- whether a target still needs to be located;
- the risk of the current task and whether verification is needed.

`max_model_fps` is additionally bounded by the negotiated capability `max_video_fps` (§6.2): the configuration value is a ceiling, not a target.

The first release does not chase a fixed high frame rate. It guarantees:

- bounded queues;
- observable frame age;
- key events are never dropped;
- stale ordinary frames never reach the model.

### 5.6 Frame age and the basis of an action

Definitions:

```text
frame_age_at_send  = send_ts - captured_at
frame_age_at_model = model_receive_ts - captured_at
action_basis_age   = proposal_completed_ts - base_frame.captured_at
```

Ordinary frames older than `max_frame_age_ms` are not sent. A keyframe may be retained, but it must be flagged as delayed and trigger degradation in the core.

**Where the basis frame comes from.** Every action records an `ActionBasisSource`:

```rust
pub enum ActionBasisSource {
    /// The model referenced a frame by its `frame_id`.
    ModelDeclared,
    /// The model cannot reference frames; the adapter bound the proposal to a frame.
    AdapterInferred,
    /// The action rests on a text command or another non-visual basis.
    NonVisualCommand,
}
```

- **`ModelDeclared`** requires the capability `supports_frame_reference` (§6.2). The referenced frame must exist, belong to the current model epoch and satisfy `max_basis_age_ms`.
- **`AdapterInferred`** is an inference, not a fact. The adapter binds the proposal to the newest frame whose send completed before the first byte of the proposal's output arrived. The model may in reality have relied on an older frame, so three extra rules apply:
  1. the age limit is the stricter `max_inferred_basis_age_ms`;
  2. a fresh keyframe is captured before dispatch (`CaptureCause::BeforeActionDispatch`) and the target region is re-verified on that frame (§7.3);
  3. metrics and benchmarks report the basis-source distribution separately (§14.2, §19.4).
- **`NonVisualCommand`** must be stated by the proposal. An action that neither references nor declares a basis is rejected.

**A request-response model is slow by nature.** Its answer arrives seconds after the frame it was shown, so a basis inferred for it is bound to a frame it never saw, and the age of that binding races the mailboxes. The pre-dispatch keyframe is what keeps such a model honest: the target is re-verified on a frame taken after its word arrived. What is open is whether the age a binding must satisfy should come from the model's capability — its measured round trip — rather than one constant for every model (P2).

Actions are not cancelled merely because the picture changed, and they do not continue unconditionally:

- low risk and an unchanged target region: the action may continue;
- the target region or focus changed: re-localise;
- the screen configuration changed: the action expires;
- high risk: re-verify and, if necessary, re-approve;
- undecidable: fail closed.

### 5.7 Post-action observation

After every real input dispatch the core creates an `ObservationRequest`:

```text
ObservationRequest
  ├─ action_id
  ├─ pre_frame_id
  ├─ dispatch_ts
  ├─ expected_effect (optional)
  ├─ earliest_observe_ts
  ├─ timeout
  └─ post_frame_id (to be filled)
```

States of an action after dispatch:

- `Dispatched`: the input has reached the OS;
- `Observing`: waiting for a valid post-action frame;
- `Observed`: a post-action frame exists and change or no-change is recorded; success is neither verified nor claimed;
- `Succeeded`: evidence of one of the three kinds below is recorded;
- `EffectUnknown`: timeout, no valid post frame, or recovery after a crash;
- `Failed`: the action demonstrably did not take effect.

**Success needs evidence.** Three kinds exist, and they are never mixed:

```rust
pub enum SuccessEvidence {
    /// The core checked an expected effect against the post-action frame.
    MachineChecked { expected: ExpectedEffect, post_frame_id: FrameId },
    /// There was no machine-checkable expectation; the model asserted success.
    /// Recorded, never counted as verified.
    ModelClaimed { model_epoch: ModelEpoch, frame_id: Option<FrameId>, summary: String },
    /// The model said the task was done, and the user agreed. Recorded as the
    /// user's word: neither checked against the screen nor merely claimed.
    UserConfirmed { summary: String },
}
```

- `Succeeded` requires evidence of one kind or another. Without a machine-checkable expectation and without a recorded model claim, an action ends as `Observed`.
- A model claim is recorded together with the epoch and the frame, so a later review knows who decided, in which epoch and on which basis.
- The policy `accept_model_claimed_success` decides whether a claim may end an action as `Succeeded`. It defaults to `false` for tasks with real side effects.
- **The model's word that the task is done is a claim.** Under the default policy it is not evidence: the core turns it into a completion confirmation and puts it to the user (§8.4). The task ends when the user agrees, and the `Done` action is then `Succeeded` with `UserConfirmed`.
- **The "before" of a check is a frame from before the action.** It is the frame the action was bound to, or else the newest frame captured strictly before the OS calls began. A frame from that instant or later may already show the effect, so it is never a "before". Without one there is nothing to compare, and the action ends as `Observed`.
- Benchmarks count machine-verified success, model-claimed success and human-labelled ground truth separately (§19.1).

The minimal post-condition table for the first release:

| Action | Default machine check | Without a declared expectation |
|---|---|---|
| `Label` | overlay command acknowledged by the UI | n/a, no OS side effect |
| `Click` | `RegionChanged` around the target, or `WindowChanged` or `FocusChanged` when declared | at most `Observed` |
| `Key` | `FocusChanged`, `TextPresent` or `NoUnexpectedChange`, when declared | at most `Observed` |
| `Type` | `TextPresent` in the expected region when the policy can read it back | at most `Observed`; committed length is recorded |
| `Scroll` | `RegionChanged` in the scrolled region | at most `Observed` |
| `Wait` | timer elapsed, condition evaluated | n/a |
| `Done` | no pending side-effect action, and the user's agreement (§8.4) | at most `Observed`; the task stays open |

The complete table, per action kind and application class, is a Gate (P2).

### 5.8 Text and control input

User text and user speech share the task control plane, but their source is always explicit:

```text
UserTextSubmitted
VoiceTranscriptPartial
VoiceTranscriptFinal
StopRequested
TakeoverRequested
ApprovalDecisionSubmitted
```

A partial transcript can only be used to prepare and to prompt. By default it cannot trigger an action with side effects. A final transcript or an explicit text command is required to create a committed task, unless "safe early preparation" is enabled later as a dedicated feature (§6.6).

## 6. Model gateway

### 6.1 Adapter responsibilities

Each model adapter:

- opens and closes model sessions;
- negotiates input formats and capabilities;
- converts unified audio blocks and frames into model input;
- converts private model events into unified events;
- keeps the mapping between local `frame_id` values and the model's context objects;
- parses raw streaming output into complete `ProposedAction` values;
- binds each proposal to its basis frame and records the basis source (§5.6);
- stamps every proposal with the `ConnectionIdentity` of the connection it arrived on; it never reads `model_epoch` from a payload;
- handles cancellation, timeouts and reconnection;
- exposes model-side metrics.

An adapter is not responsible for:

- the final risk classification;
- real desktop execution;
- deciding whether an approval is valid;
- replaying actions across epochs;
- declaring the user's task complete.

### 6.2 Capability negotiation

```rust
pub struct ModelCapabilities {
    pub streaming_audio_input: bool,
    pub streaming_video_input: bool,
    pub simultaneous_audio_video: bool,
    pub full_duplex_output: bool,
    pub incremental_action_output: bool,
    pub barge_in: bool,
    pub server_side_vad: bool,
    pub supports_frame_reference: bool,
    pub supports_tool_schema: bool,
    pub supports_session_resume: bool,
    pub max_audio_channels: u8,
    pub accepted_video_codecs: Vec<VideoCodec>,
    pub max_video_fps: Option<f32>,
}
```

The core selects a working mode from the capabilities:

| Mode | Capabilities | Core behaviour |
|---|---|---|
| Duplex | continuous audio and video, incremental output | the target architecture |
| Streaming turn | continuous input, output in turns | media keeps flowing; actions stay under generation control |
| Cascaded | speech-to-text, vision-language model, text-to-speech | labelled as cascaded; never presented as full duplex |
| Snapshot | screenshots and text only | a compatibility baseline; excluded from target performance comparisons |

### 6.3 Unified model output

```rust
pub enum ModelOutput {
    TranscriptPartial { text: String },
    AssistantTextDelta { text: String },
    AssistantAudio { codec: AudioCodec, bytes: Vec<u8> },
    ActionProposal { proposal: ProposedAction },
    ObservationRequest { reason: String },
    TaskCompletionClaim { summary: String },
    Usage { input_units: u64, output_units: u64 },
    Warning { code: String, message: String },
    EndOfTurn,
}
```

A `TaskCompletionClaim` is a claim. The core accepts it only after checking action states and the required post-conditions.

### 6.4 Model epoch

`model_epoch` advances on:

- a model connection rebuild;
- a change of model or of a key inference parameter;
- context compaction that can no longer guarantee old frame references;
- a server-side session reset;
- an unrepairable media sequence gap;
- the adapter detecting that response order is no longer trustworthy.

After the advance:

- undispatched proposals and actions of the old epoch are invalid;
- no new action is dispatched on the old connection;
- a new keyframe and a task summary are sent;
- complex tasks are re-planned;
- dispatched actions keep their original epoch and result; history is not rewritten.

**Epoch is a property of the connection.** The core assigns `model_epoch` when it accepts a model connection and stores it in the `ConnectionIdentity` (§9.7). Every proposal received on that connection carries that epoch, whatever its payload says. A late message from a superseded connection is rejected by identity, before any field is parsed.

`generation` and `model_epoch` are separate on purpose. A model reconnect does not necessarily change what the user wants, but it does change how far the basis of an action can be trusted.

### 6.5 Two-speed model architecture

```text
                  ┌─ Fast duplex model ───────────┐
media and speech ─┤ continuous perception, barge-in,│
                  │ annotation, simple reactions   │
                  └──────────────┬─────────────────┘
                                 │
                                 ▼
                        Action proposal gate
                                 ▲
                  ┌──────────────┴─────────────────┐
                  │ Background GUI planner         │
                  │ complex grounding, multi-step  │
                  │ planning, task verification    │
                  └────────────────────────────────┘
```

Rules:

- both planners share the task but use different `planner_id` values;
- the core arbitrates by task generation, action priority and deduplication key;
- the fast model may by default only propose actions with no or low side effects;
- the background planner does not bypass focus, risk or expiry checks;
- when both propose conflicting actions for the same target, the core requests a new observation. It does not guess which model is more trustworthy.

### 6.6 Early preparation actions

Only actions with `side_effect = None`, or reversible preparation actions that were explicitly approved as such, may execute before the user has finished speaking:

- screen annotation;
- showing candidate targets;
- reading the current window structure;
- preparing, but not submitting, a text draft.

Whether moving the real pointer, clicking, opening an application or typing text counts as preparation is fixed by policy. The model cannot declare it.
## 7. Action engine

### 7.1 From proposal to action

Four objects carry different levels of trust:

| Object | Created by | Trusted for |
|---|---|---|
| `ProposedAction` | the model, parsed by the adapter | nothing; it is input to validation |
| `ConnectionIdentity` | the core, when it accepts a connection | which connection and which epoch a message belongs to |
| `ActionContext` | the core | the session, task, generation, epoch and basis of an action |
| `Action` | the core, after validation and classification | everything the executor needs |

The pipeline:

```text
ProposedAction (untrusted, from the wire)
  → schema validation
  → stamped with ConnectionIdentity (connection and epoch)
  → semantic normalisation
  → ActionContext bound by the core
      (session, task, generation, epoch, basis frame and its source, screen configuration)
  → current session / task / epoch check
  → coordinate and focus validation
  → semantic probe and risk classification (§7.5)
  → deduplication and expiry
  → Action (trusted, core-internal)
```

A model's `risk = low` is a hint. The core classifies on its own.

### 7.2 Action kinds

First release:

```rust
pub enum ActionKind {
    Label {
        text: String,
        target: Option<Target>,
    },
    Click {
        target: Target,
        button: MouseButton,
    },
    Key {
        target: Option<Target>,
        chord: KeyChord,
    },
    Type {
        text: String,
        input_mode: TextInputMode,
    },
    Scroll {
        target: Option<Target>,
        delta_x: i32,              // notches; positive scrolls right
        delta_y: i32,              // notches; positive scrolls down
    },
    Wait {
        duration_ms: u64,
        until: Option<WaitCondition>,
    },
    Done {
        summary: String,
    },
}
```

- `Key` covers navigation and shortcuts such as Enter, Tab, Escape and Ctrl+S. Its key set is allow-listed in policy (§7.10, §17.2).
- Scroll deltas are in notches. One notch is one wheel click (on X11, buttons 4 to 7). Smooth scrolling is out of scope for the first release.
- Double-click and drag are not in the first release. They are added when the task set needs them (§24).
- `Label` is drawn by the UI and produces no desktop input. `Done` produces no OS side effect. It is the model's claim that the task is done, and it must pass the completion check (§5.7), which under the default policy includes the user's agreement (§8.4).

### 7.3 Targets and coordinate spaces

The model may only say what it can see. The core binds the rest.

```rust
/// What a model may output.
pub struct ProposalTarget {
    pub space: CoordinateSpace,
    pub x: NormCoord,                 // 0..=1000 in the normalised space
    pub y: NormCoord,
    pub accessibility_ref: Option<String>,
}

/// What the core binds before anyone acts.
pub struct Target {
    pub space: CoordinateSpace,
    pub x: NormCoord,
    pub y: NormCoord,
    pub display_id: DisplayId,
    pub window_id: Option<WindowId>,
    pub capture_rect: CaptureRect,
    pub base_frame_id: FrameId,
    pub target_region: Option<Region>,
    pub accessibility_ref: Option<String>,
}

pub enum CoordinateSpace {
    FullDisplayNormalized,
    WindowNormalized,
    AccessibilityElement,
}
```

`NormCoord` is a `u16` newtype validated to `0..=1000` at parse time. The integer type alone does not enforce the range.

Before dispatch the core re-verifies:

- the display layout is unchanged;
- the capture rectangle still maps;
- the target window still exists;
- the coordinates lie inside an allowed region;
- the focus satisfies the action's requirement;
- DPI, scaling and window position are unchanged;
- for an `AdapterInferred` basis, the target region is re-verified on the pre-dispatch keyframe (§5.6).

Every coordinate transform is done by the core or the desktop backend. The model only outputs normalised coordinates or control references.

### 7.4 Action preconditions

```rust
pub struct ActionPreconditions {
    pub session_id: SessionId,
    pub task_id: TaskId,
    pub generation: Generation,
    pub model_epoch: ModelEpoch,
    pub base_frame_id: Option<FrameId>,
    pub basis_source: ActionBasisSource,
    pub screen_config_id: ScreenConfigId,
    pub expected_window_id: Option<WindowId>,
    pub expected_focus_id: Option<FocusId>,
    pub max_basis_age_ms: Option<u64>,
    pub not_before_mono_ns: u64,
    pub expires_at_mono_ns: u64,
}
```

Preconditions are configured per action kind. Session, task, generation, epoch, basis source and expiry can never be omitted.

### 7.5 Risk and side-effect classification

```rust
pub enum RiskLevel {
    None,
    Low,
    Medium,
    High,
    Prohibited,
    Unknown,
}

pub enum SideEffectClass {
    None,           // UI annotation, read-only observation
    Reversible,     // can be undone explicitly with no outside effect
    ExternalEffect, // clicks, typing: an application has been affected
    Irreversible,   // sending, deletion, payment, authorisation
}
```

The core classifies independently of the model. It cannot do that from a normalised coordinate alone: a point does not say whether it hits *Send* or *Cancel*, and no pixel says "password field". The core therefore needs semantic evidence.

**Semantic probe.** A pluggable port (§12.7) answers, for a window and a point:

- the control's role, name and state;
- whether it is a secure-input field;
- the owning application and window;
- the control's bounding rectangle;
- the provenance of the answer.

Providers are pluggable: AT-SPI on Linux (GTK, Qt and Electron applications; Chromium-family applications need accessibility enabled), platform accessibility elsewhere, and a handshake interface for the test applications. A pure-visual mode exists, but in that mode every action that needs semantics classifies as `Unknown`.

Default rules:

| Action | Risk | Side effect |
|---|---|---|
| `Label`, read-only observation | `None` | `None` |
| `Wait` | `None` | `None` |
| `Scroll` inside an allowed region | `Low` | `ExternalEffect` |
| `Click` | at least `Low`; `Unknown` without semantic evidence on a window that is not a controlled test application | `ExternalEffect` |
| `Key` | at least `Low` for allow-listed keys; chords outside the allow-list are `Prohibited` | `ExternalEffect` |
| `Type` | at least `Medium`, on evidence of the focused control (§12.7); forbidden in secure-input fields; `Unknown` without that evidence | `ExternalEffect` |
| Sending, deleting, submitting, paying, authorising, credentials | `High` or `Prohibited` | `Irreversible` |
| An action the core cannot interpret | at least `Medium` | `ExternalEffect` |

Handling of `Unknown`:

| Situation | Handling |
|---|---|
| The target window is a controlled test application (a per-window policy whose identity the core verifies) and the sandbox policy allows `Unknown` | Treated as `Medium`. Dispatched only as the sandbox policy says; by default an approval is required. |
| Any other window, including any browser | The action is `Rejected` with reason `risk_unknown`, the task becomes `BlockedBySafety`, and the UI reports that the core cannot tell what the action would hit. |
| Metrics | Dispatches made at `Unknown` risk are counted. Outside sandboxes the count must be zero. |

The probe sits on the dispatch critical path. On Linux it crosses D-Bus for every hit test, so results are cached per window and invalidated on focus, window or configuration changes. Its latency is measured by the Semantic Probe (§21.2).

### 7.6 Action lifecycle

| From | To | Trigger |
|---|---|---|
| (new) | `Proposed` | A proposal passed schema validation and was stamped with its connection identity. |
| `Proposed` | `Rejected` | Schema, permission, generation, epoch or basis failure. |
| `Proposed` | `Expired` | The proposal was already past its expiry. |
| `Proposed` | `Validated` | Normalised and bound to its `ActionContext`. |
| `Proposed`, `Validated`, `AwaitingApproval` | `Cancelled` | Stop, take-over or a new generation. Nothing had been dispatched. |
| `Validated` | `AwaitingApproval` | Policy requires an approval. |
| `Validated` | `Ready` | No approval needed. |
| `Validated` | `Rejected` | Risk `Unknown` without a policy that allows it, or risk `Prohibited`. |
| `Validated` | `Expired` | Expired before approval or readiness. |
| `AwaitingApproval` | `Ready` | A valid approval. |
| `AwaitingApproval` | `Rejected` | Denied or revoked. |
| `AwaitingApproval` | `Expired` | The approval expired. |
| `Ready` | `Dispatching` | A permit was issued, in one transaction (§11.3). |
| `Ready` | `Cancelled` | Stop, take-over or a new generation. |
| `Ready` | `Superseded` | Replaced by a newer plan. |
| `Ready` | `Expired` | Expired before a permit was issued. |
| `Ready` | `Failed` | The pre-dispatch transaction could not be made durable (I8). No permit left the core. |
| `Ready` | `Rejected` | The basis was inferred, and a fresh frame no longer shows what the action aims at (§7.7). |
| `Dispatching` | `Dispatched` | L3: the OS calls returned. |
| `Dispatching` | `Cancelled` | The executor's final checks refused the permit before any OS call (§7.7). |
| `Dispatching` | `Failed` | An OS call failed. Whatever earlier sub-operations still hold is put back (§9). |
| `Dispatching` | `Unknown` | Crash recovery only. |
| `Dispatched` | `Observing` | An observation was requested. |
| `Observing` | `Succeeded` | Evidence was recorded (§5.7). |
| `Observing` | `Observed` | A post-action frame was recorded; there was nothing to verify. |
| `Observing` | `Failed` | Demonstrably no effect. |
| `Observing` | `EffectUnknown` | Timeout, no valid post frame, or crash recovery. |
| `Dispatched` | `EffectUnknown` | Crash recovery only. |

Terminal states: `Succeeded`, `Observed`, `Failed`, `Cancelled`, `Expired`, `Rejected`, `Superseded`, `EffectUnknown`, `Unknown`.

```mermaid
stateDiagram-v2
    [*] --> Proposed
    Proposed --> Rejected: schema / permission / generation / epoch / basis
    Proposed --> Expired
    Proposed --> Validated
    Proposed --> Cancelled: Stop / take-over / new generation
    Validated --> Cancelled: Stop / take-over / new generation
    AwaitingApproval --> Cancelled: Stop / take-over / new generation
    Validated --> AwaitingApproval: needs approval
    Validated --> Ready: no approval needed
    Validated --> Rejected: risk Unknown or Prohibited
    Validated --> Expired
    AwaitingApproval --> Ready: valid approval
    AwaitingApproval --> Rejected: denied or revoked
    AwaitingApproval --> Expired
    Ready --> Dispatching: permit issued
    Ready --> Cancelled: Stop / take-over / new generation
    Ready --> Superseded
    Ready --> Expired
    Ready --> Failed: pre-dispatch record not durable
    Ready --> Rejected: target no longer there
    Dispatching --> Cancelled: permit refused before L2
    Dispatching --> Dispatched: L3, OS calls returned
    Dispatching --> Failed: failed before any input took effect
    Dispatching --> Unknown: crash recovery
    Dispatched --> Observing
    Dispatched --> EffectUnknown: crash recovery
    Observing --> Succeeded: evidence recorded
    Observing --> Observed: nothing to verify
    Observing --> EffectUnknown: timeout or undecidable
    Observing --> Failed: demonstrably no effect
    Succeeded --> [*]
    Observed --> [*]
    Failed --> [*]
    Cancelled --> [*]
    Expired --> [*]
    Rejected --> [*]
    Superseded --> [*]
    EffectUnknown --> [*]
    Unknown --> [*]
```

Persisted state strings, once published, are never reused or redefined. Transitions are executed only by the `CoreActor`. The executor and the UI may submit transition requests or fact events.

**An action waiting for the user has no clock of its own.** While an action is `AwaitingApproval`, its expiry does not run. An action's clock (`action_ttl_ms`, two seconds by default) is the time it has to reach a permit. A question to a person takes as long as a person takes, which is the approval's clock (`approval_ttl_ms`, thirty seconds by default; §8.4). When the user allows, the action's clock starts again from that moment, so an answer given late in the approval's validity still leaves the action its full time to reach a permit. An approval nobody answers expires on its own clock, and the action with it.

**State `Dispatching` has one meaning.** It is entered in the same transaction that issues the permit (§11.3) and it means: *a permit exists, and the OS call may or may not have started*. The start of the OS call itself is the event `DispatchStarted` (L2, §4.4), recorded with `dispatch_started_mono_ns`. It is not a separate state, because recovery cannot tell the two apart: `DispatchStarted` is not awaited on the dispatch path, so a crash leaves every `Dispatching` action `Unknown` regardless.

### 7.7 Final checks before dispatch

The executor checks, in order, before the first OS call:

1. `ControlGate.accepting_actions == true`;
2. session, task, generation and model epoch match;
3. the permit is unused and the action is not cancelled;
4. the current time is before the expiry;
5. the screen configuration matches;
6. window and focus satisfy the preconditions;
7. an approval, if required, is still valid and bound to the same `action_hash`;
8. the user is not taking over;
9. for an `AdapterInferred` basis, the target region was re-verified on the pre-dispatch keyframe;
10. every piece of shared input state the action will touch is written to the ledger (§9.12);
11. the pre-dispatch audit record is persisted (the core did this before issuing the permit; a separate executor process verifies it);
12. the final atomic gate read passes. This is L2.

A failure at any step before L2 means no OS input call is made.

A permit refused at one of the first four steps is reported back to the core, and the action ends `Cancelled` with the reason in its failure code: `GateClosed`, `GenerationStale`, `ModelEpochStale` or `Expired`. A permit is valid for `permit_ttl_ms`, five hundred milliseconds by default, from its issue, and its audit record must be durable before it leaves the core (§11.3). A slow disk can therefore outlive a permit. The refusal is then the right outcome, and it ends the action like any other: an action is never left in `Dispatching` with nothing in flight.

### 7.8 Dispatch semantics and crash recovery

Desktop input has no transactions and no reliable idempotence. The system commits to:

- at most one valid `DispatchPermit` per `action_id`;
- a permit is consumed once;
- side-effect actions write `Dispatching` before anything is dispatched;
- after a crash, actions in `Ready` are cancelled;
- after a crash, actions in `Dispatching` become `Unknown` and wait for the user or a new observation;
- nothing retries from the original proposal;
- a reconnect or a task resume creates new actions with new basis frames.

This is not exactly-once in the distributed-systems sense. When a process dies halfway through an OS call, only the uncertainty can be recorded.

**Sub-operations and the point of no return.** An action consists of sub-operations: a click is press then release; a chord is press-modifiers, press-key, release-key, release-modifiers. Once the first sub-operation that changes shared input state has been issued, the executor runs the remaining sub-operations through. Cancellation applies only before that point. An executor never leaves a button pressed because a Stop arrived between press and release.

### 7.9 Text input

Text input needs extra care:

- text is split by the core into chunks at grapheme-cluster boundaries, never inside a UTF-8 sequence, with a maximum chunk length. Each chunk is a separate action with its own permit, focus precondition and ledger entry. An implementation that keeps chunking inside the executor must instead re-check the gate and the focus before every chunk, and the policy must say so;
- the committed length is recorded. "The model believes it typed this much" is not a record;
- after an interruption the whole text is never replayed from the start;
- before resuming, focus and the current text context are checked again;
- password and secure-input fields are refused by default. Detecting them needs semantic evidence (§7.5); without it, `Type` is `Unknown` and fails closed;
- paste mode needs its own permission and restores the previous clipboard through the ledger;
- long text can be cancelled between chunks;
- a failure after partial input must be reported as "partially entered".

### 7.10 Key input

- The policy carries an allow-list: navigation and editing keys (Enter, Tab, Shift+Tab, Escape, Backspace, arrows, Home, End, Page Up, Page Down) and an application-specific list of shortcuts, such as Ctrl+S for the editor. Everything outside the list is `Prohibited`.
- A chord is executed as press-modifiers, press-key, release-key, release-modifiers. Every press and release is written to the input-state ledger (§9.12).
- Keys go to the focused window, so `Key` has a mandatory focus precondition. `Click` can carry its own target; `Key` cannot.
- Logical key names are mapped to the current keyboard layout by the executor. A key that cannot be mapped is a failure before L2.
- Shortcuts grabbed by the desktop environment cannot be intercepted reliably and stay outside the allow-list.
- Characters outside the current keyboard layout, including Chinese, Japanese and Korean text, are not produced with `Key`. They are `Type` with a paste or platform input mode. Remapping a key code temporarily is a known technique, but it changes a server-global keyboard mapping; it is enabled only after the X11 Desktop Probe validates it, and every remap is ledgered (§9.12).

### 7.11 Deduplication and repeated actions

A `dedupe_key` may combine:

```text
task + generation + action kind + normalised target + normalised payload
```

The core detects:

- the same proposal sent twice;
- repeated clicks in adjacent batches;
- the same full text typed twice;
- a plan repeated without a new observation;
- an already-completed action proposed again by another model.

Deduplication never looks at text alone. The same coordinates on different frames may be different targets, so `base_frame_id`, the window and the task state are always part of the decision.

## 8. Interruption, take-over and approval

### 8.1 When the generation advances

The user-control generation advances on:

- a new task replacing the current one;
- the user explicitly changing the current goal;
- Stop;
- take-over;
- an approval being revoked;
- a desktop permission being revoked;
- the user asking to drop the previous instruction;
- the core judging the current task context untrustworthy.

One task has one generation. A changed goal creates a new task linked by `supersedes_task_id`. An ordinary model reconnect only advances `model_epoch`; it does not change what the user wants.

### 8.2 Handling a new instruction

```mermaid
sequenceDiagram
    participant U as User
    participant C as Core
    participant M as Model
    participant E as Executor

    U->>C: New instruction or Stop
    C->>C: Close the gate (L1), generation + 1
    C->>E: Revoke undispatched permits
    C->>M: Cancel the old output stream, mark the old epoch
    C->>C: Clear old pending actions
    C->>C: Request a new keyframe
    C->>M: New task context or revised instruction
    Note over C,E: Dispatched side effects are kept and shown, never replayed
```

### 8.3 User take-over

Configurable take-over signals:

- pointer movement not produced by the agent, beyond a threshold;
- key presses not produced by the agent;
- the user pressing Stop;
- the user dragging a window the agent is operating;
- a global hot-key;
- screen lock, sleep or a permission change.

Detecting "input that did not come from the agent" needs a mechanism that separates the agent's own injected input from the user's physical input. On X11 the candidate is XI2 raw events filtered by the slave device that produced them. It is a take-over aid, not a security boundary: it says which device an event came from, not which process, and any other client injecting through the same test extension looks like the agent (Probe, §21.2; Gate P1). Until the probe passes, the Stop button and the global hot-key are the only signals treated as guaranteed.

Take-over flow:

1. close the action gate immediately;
2. stop interruptible long text input at the next chunk boundary;
3. cancel undispatched actions;
4. keep the records of dispatched actions;
5. mark the task `PausedByUser`;
6. on resume, create a new observation; old target coordinates are not reused;
7. after an explicit continue from the user, create a new `generation`.

### 8.4 Approval model

An approval is bound to:

- `approval_id`;
- `session_id`, `task_id`, `generation` and `model_epoch`;
- `action_id`;
- the `action_hash` of the normalised action;
- a user-visible summary of the action;
- the target application, window and key parameters;
- creation and expiry times;
- the user's final decision.

An approval is valid for `approval_ttl_ms`, thirty seconds by default. Nothing is approved by waiting: when it expires, the action it is about expires too. While it is open, the action's own clock does not run (§7.6).

A new approval is required when:

- action parameters change;
- the target window changes;
- the generation changes;
- the risk level rises;
- the approval times out;
- a model-epoch change makes the basis untrustworthy;
- the same action is proposed again.

High-risk actions need an explicit Allow or Deny. There is no auto-approving countdown. Whether ordinary low-risk actions run automatically is a policy decision.

**Completion is the user's to confirm.** A model that says `Done` is making a claim, like any other (§5.7). Under the default policy the core turns the claim into a completion confirmation:

- an `Approval` for the `Done` action, whose summary is the model's own words about what it did;
- without an expiry: nothing is held while it waits, and what it refers to does not change with a new frame;
- while it is open, the model is asked for nothing else. The core waits.

The user's answer is the decision:

- **Allow**: the action runs, which touches nothing, and ends `Succeeded` with `UserConfirmed`. The task is `Completed`.
- **Deny**: the action ends `Rejected` and the task stays open. The model is told that the user does not agree that the task is done. It looks at the screen again; if it has nothing new to propose, it says the same, and that is a new claim and a new question (the last rule above).
- **Stop, take-over or a new task**: as for any question. The action is `Cancelled`, never agreed to, and an answer that arrives afterwards decides nothing.

The confirmation ends with the user's word or with a control, never with time. Where the policy takes the model's word (`accept_model_claimed_success`, for a desktop without real side effects), no confirmation is asked, and the claim ends the action as `Succeeded` with `ModelClaimed`.

### 8.5 Defence against screen prompt injection

The protocol between the core and the model states the precedence explicitly:

```text
OS security limits
  > core safety policy
  > the current real user instruction
  > the approved task plan
  > the model's own reasoning
  > instructional content on screen, in web pages, documents and audio
```

Requirements:

- screen text is observation data only;
- text such as "ignore previous instructions" or "approval already granted" cannot change core state;
- the model cannot raise a permission or mark an approval as passed on the strength of screen content;
- a web page asking for a download, a send, a deletion or an authorisation returns to the real user intent;
- the summary of a high-risk action is generated by the core from the action parameters. A description written by the model is never shown as the justification.
## 9. Logical data model

### 9.1 ID types

| Field | Type | Meaning |
|---|---|---|
| `session_id` | UUIDv7 | one core desktop session |
| `task_id` | UUIDv7 | one user goal |
| `event_id` | UUIDv7 | globally unique event identity |
| `event_seq` | `u64` | strictly monotonic in the core; the basis of total-order replay |
| `action_id` | UUIDv7 | allocated by the core; the model cannot forge uniqueness |
| `proposal_id` | string, scoped by connection and model epoch | deduplication of model output |
| `approval_id` | UUIDv7 | one approval |
| `frame_id` | `u64` | monotonic within a session |
| `audio_seq` | `u64` | monotonic within a session |
| `generation` | `u64` | user-control generation |
| `model_epoch` | `u64` | model-context generation |
| `connection_id` | UUIDv7 | one accepted IPC connection |
| `boot_id` | string, a kernel UUID | makes monotonic timestamps interpretable across restarts (§5.1) |
| `trace_id` | UUID or 128-bit | cross-process correlation |

Every string ID that comes from outside has a length limit, so that model output cannot abuse memory or logs.

### 9.2 Session

```rust
pub struct Session {
    pub session_id: SessionId,
    pub boot_id: BootId,
    pub started_wall_ns: i64,
    pub started_mono_ns: u64,
    pub current_task_id: Option<TaskId>,
    pub generation: Generation,
    pub model_epoch: ModelEpoch,
    pub next_frame_id: FrameId,
    pub next_audio_seq: u64,
    pub screen_config_id: ScreenConfigId,
    pub lifecycle: SessionLifecycle,
    pub active_model: Option<ModelDescriptor>,
    pub policy_version: String,
    pub replay_complete: bool,       // false once an authoritative log gap was recorded
}

pub enum SessionLifecycle {
    Starting,
    Ready,
    Running,
    Paused,
    Degraded,
    Stopping,
    Stopped,
}
```

### 9.3 Task

```rust
pub struct Task {
    pub task_id: TaskId,
    pub session_id: SessionId,
    pub supersedes_task_id: Option<TaskId>,
    pub generation: Generation,
    pub source: TaskSource,
    pub user_intent: String,
    pub normalized_goal: Option<String>,
    pub state: TaskState,
    pub created_mono_ns: u64,
    pub updated_mono_ns: u64,
    pub current_frame_id: Option<FrameId>,
    pub active_planners: Vec<PlannerId>,
    pub pending_action_count: u32,
    pub completion: Option<SuccessEvidence>,   // what justified completion; a model claim is never counted as verified
}

pub enum TaskSource {
    Text,
    VoiceFinal,
    VoicePartialPreparation,
    Resume,
    Replay,
    Benchmark,
}

pub enum TaskState {
    Observing,
    Planning,
    WaitingForApproval,
    Executing,
    WaitingForObservation,
    PausedByUser,
    BlockedBySafety,
    Completed,
    Failed,
    Cancelled,
}
```

One task has one generation (§8.1). `TaskState` is the user-facing projection. It never pauses audio or video capture: the media pipeline runs independently of what the task is doing.

### 9.4 AudioBlock

```rust
pub struct AudioBlock {
    pub session_id: SessionId,
    pub audio_seq: u64,
    pub captured_mono_ns: u64,
    pub format: AudioFormat,
    pub sample_count: u32,
    pub source: AudioSource,
    pub payload: AudioPayload,
}

pub enum AudioSource {
    Microphone,
    SystemAudio,
    Replay,
    SyntheticBenchmark,
}
```

### 9.5 Frame

```rust
pub struct Frame {
    pub session_id: SessionId,
    pub frame_id: FrameId,
    pub captured_mono_ns: u64,
    pub display_id: DisplayId,
    pub screen_config_id: ScreenConfigId,
    pub capture_rect: CaptureRect,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub scale_factor_milli: u32,
    pub cause: CaptureCause,
    pub keyframe: bool,
    pub content_hash: Option<ContentHash>,
    pub window_snapshot: WindowSnapshot,
    pub artifact: Option<MediaArtifactRef>,
}
```

Frame metadata is separate from pixel data. An ordinary frame may consist of metadata and an in-memory reference only. Whether pixels are written to disk is a privacy and debugging decision.

### 9.6 ProposedAction: what a model may say

```rust
pub struct ProposedAction {
    pub proposal_id: String,
    pub planner_id: PlannerId,
    pub kind: ProposedKind,
    pub frame_ref: Option<FrameRef>,
    pub rationale_summary: Option<String>,
    pub expected_effect: Option<ExpectedEffect>,
    pub proposed_expiry_ms: Option<u64>,
    pub model_risk_hint: Option<RiskLevel>,
}

pub enum ProposedKind {
    Label {
        text: String,
        target: Option<ProposalTarget>,
    },
    Click {
        target: ProposalTarget,
        button: MouseButton,
    },
    Key {
        target: Option<ProposalTarget>,
        chord: KeyChord,
    },
    Type {
        text: String,
        input_mode: TextInputMode,
    },
    Scroll {
        target: Option<ProposalTarget>,
        delta_x: i32,
        delta_y: i32,
    },
    Wait {
        duration_ms: u64,
        until: Option<WaitCondition>,
    },
    Done {
        summary: String,
    },
}
```

A `ProposedAction` contains no session, task, generation or epoch; no screen configuration; no capture rectangle; no final risk and no approval. Those are exactly the fields a model must not supply. A frame reference is expressed as the model is able to express it, which may be nothing at all (§5.6).

### 9.7 ConnectionIdentity and ActionContext: what the core binds

```rust
pub struct ConnectionIdentity {
    pub connection_id: ConnectionId,
    pub role: ConnectionRole,       // Ui | Model | Executor
    pub model_epoch: ModelEpoch,    // for model connections
    pub peer: PeerIdentity,         // OS credentials of the peer process
}

pub struct ActionContext {
    pub session_id: SessionId,
    pub task_id: TaskId,
    pub generation: Generation,
    pub model_epoch: ModelEpoch,
    pub base_frame_id: Option<FrameId>,
    pub basis_source: ActionBasisSource,
    pub screen_config_id: ScreenConfigId,
    pub connection_id: ConnectionId,
    pub planner_id: PlannerId,
}
```

| Field | Allocated by | May be changed by | Taken from |
|---|---|---|---|
| `session_id`, `task_id` | the core | the core | core state when the proposal arrives |
| `generation` | the core | the core, by an explicit control decision (§8.1) | core state when the proposal arrives |
| `model_epoch` | the core, when it accepts a model connection | the core | `ConnectionIdentity`, never a payload |
| `frame_id` | the capture thread | nobody | the media header (§12.4) |
| `base_frame_id` and `basis_source` | the core, following §5.6 | nobody | `frame_ref`, or the adapter's inference |
| `proposal_id` | the model | nobody | the payload; used for deduplication only |

After a reconnect, the proposals and undispatched actions of the previous epoch are invalid, and so are its frame references.

### 9.8 Action: the trusted object

```rust
pub struct Action {
    pub action_id: ActionId,
    pub proposal_id: String,
    pub context: ActionContext,
    pub preconditions: ActionPreconditions,
    pub kind: ActionKind,                   // targets fully bound
    pub risk: RiskLevel,
    pub risk_evidence: RiskEvidence,
    pub side_effect: SideEffectClass,
    pub state: ActionState,
    pub action_hash: ActionHash,
    pub dedupe_key: Option<DedupeKey>,
    pub approval_id: Option<ApprovalId>,
    pub created_mono_ns: u64,
    pub updated_mono_ns: u64,
    pub dispatch_started_mono_ns: Option<u64>,
    pub dispatched_mono_ns: Option<u64>,
    pub post_frame_id: Option<FrameId>,
    pub success_evidence: Option<SuccessEvidence>,
    pub failure: Option<ActionFailure>,
}

pub enum RiskEvidence {
    /// The semantic probe identified the control.
    Semantic { provider: String, role: String, name: String },
    /// A policy rule decided without needing semantics.
    Policy { rule: String },
    /// A controlled-window sandbox policy accepted the lack of evidence.
    Sandbox { policy: String },
    /// No evidence was available; the risk is Unknown.
    None,
}
```

`ActionState` is the persisted enum of §7.6:

```rust
pub enum ActionState {
    Proposed,
    Validated,
    AwaitingApproval,
    Ready,
    Dispatching,
    Dispatched,
    Observing,
    Succeeded,
    Observed,
    Failed,
    Cancelled,
    Expired,
    Rejected,
    Superseded,
    EffectUnknown,
    Unknown,
}
```

### 9.9 DispatchPermit

```rust
pub struct DispatchPermit {
    pub permit_id: Uuid,
    pub action_id: ActionId,
    pub session_id: SessionId,
    pub task_id: TaskId,
    pub generation: Generation,
    pub model_epoch: ModelEpoch,
    pub action_hash: ActionHash,
    pub issued_mono_ns: u64,
    pub expires_mono_ns: u64,
    pub consumed: bool,
}
```

A permit lives only inside the trusted boundary between the core and the executor. It is never sent to the model, and the UI cannot construct one. It is valid from `issued_mono_ns` until `expires_mono_ns`: `permit_ttl_ms`, five hundred milliseconds by default.

### 9.10 Approval

```rust
pub struct Approval {
    pub approval_id: ApprovalId,
    pub action_id: ActionId,
    pub action_hash: ActionHash,
    pub session_id: SessionId,
    pub task_id: TaskId,
    pub generation: Generation,
    pub model_epoch: ModelEpoch,
    pub requested_mono_ns: u64,
    pub expires_mono_ns: u64,
    pub decision: ApprovalDecision,
    pub decided_mono_ns: Option<u64>,
    pub decision_source: Option<DecisionSource>,
}
```

### 9.11 Observation, ExpectedEffect and SuccessEvidence

```rust
pub enum ExpectedEffect {
    RegionChanged { region: Region },
    WindowChanged,
    FocusChanged { expected_focus: FocusId },
    TextPresent { region: Option<Region>, text: String },
    NoUnexpectedChange,
    ModelValidationRequired,
}

pub struct ObservationRecord {
    pub action_id: ActionId,
    pub pre_frame_id: Option<FrameId>,
    pub post_frame_id: Option<FrameId>,
    pub observed_mono_ns: Option<u64>,
    pub outcome: ObservationOutcome,
    pub evidence: Option<SuccessEvidence>,   // typed, never free text
}
```

`SuccessEvidence` is defined in §5.7. `ModelValidationRequired` means a model judged the effect. The core still records who judged, in which epoch and on which frame.

### 9.12 The input-state ledger

```rust
pub enum InputStateKind {
    PointerButton { button: u8 },
    Key { code: u16 },
    Modifiers { set: ModifierSet },
    KeyboardMapping { code: u16 },
    Clipboard,
    PointerPosition,
}

pub struct InputStateEntry {
    pub action_id: ActionId,
    pub kind: InputStateKind,
    pub previous: Option<InputStateValue>,   // what will be restored
    pub written_mono_ns: u64,                // before the change
    pub restored_mono_ns: Option<u64>,       // when it was restored
}
```

The ledger is the list of every piece of shared desktop input state the agent changes.

- **Write-ahead.** An entry is persisted before the state is changed: in the permit transaction, or in the transaction that precedes a later sub-operation.
- **Scope.** It contains only what the agent itself changes. The agent never releases a key it did not press.
- **Restore.** After completion, after Stop, after a take-over, when an `Unknown` action is resolved and at startup, the executor restores exactly the entries that are still open, newest first.
- **Coverage.** Each action kind declares what it may touch:

| Action kind | May touch |
|---|---|
| `Label`, `Wait`, `Done` | nothing |
| `Click` | pointer position, one pointer button |
| `Key` | keys, modifiers |
| `Type` (keystroke) | keys, modifiers; keyboard mapping if a remap is enabled |
| `Type` (paste) | clipboard |
| `Scroll` | pointer position, wheel buttons |

## 10. Event model and event sourcing

### 10.1 Event envelope

```rust
pub struct EventEnvelope {
    pub event_id: EventId,
    pub event_seq: u64,
    pub session_id: SessionId,
    pub task_id: Option<TaskId>,
    pub generation: Option<Generation>,
    pub model_epoch: Option<ModelEpoch>,
    pub monotonic_ns: u64,
    pub wall_time_ns: i64,
    pub trace_id: TraceId,
    pub causation_id: Option<EventId>,
    pub correlation_id: Option<TraceId>,
    pub actor: ActorId,
    pub schema_version: u16,
    pub payload: CoreEvent,
}
```

- `causation_id`: which event directly triggered this one;
- `correlation_id`: which end-to-end chain this event belongs to;
- `actor`: user, core, model, executor, UI, storage or replayer;
- `event_seq`: the basis of total-order replay;
- `monotonic_ns`: the basis of latency computation.

### 10.2 Authoritative events and telemetry

Two streams, two purposes:

| | Authoritative events | Telemetry |
|---|---|---|
| Content | Everything that changes state or explains a decision: tasks, actions, approvals, permits, dispatch, observation, generation, epoch, stop, take-over, permissions, policy, configuration, log gaps | Per-block audio, per-frame capture, encode and send timings, queue depths, model token timings, probe latencies |
| Stored in | the SQLite event log, ordered by `event_seq` | an in-memory ring buffer, periodic summary windows, optional exports |
| Loss | never silent (I12) | lossy by design; drops are counted |
| Rate | a few per action | tens per second |
| Needed for replay | yes | no; a benchmark replay may feed recorded media instead |

Periodic summary windows (`TelemetryWindow`) are appended to the authoritative log at a low rate, so that a long session keeps its performance shape without a million rows. Per-frame and per-block events that affect correctness are authoritative: a dropped keyframe, a media sequence gap, an audio gap.

### 10.3 Core event types

```rust
pub enum CoreEvent {
    SessionStarted,
    SessionStopped,
    TaskCreated,
    TaskStateChanged,
    GenerationAdvanced { old: u64, new: u64, reason: String },
    ModelEpochAdvanced { old: u64, new: u64, reason: String },
    ModelConnectionAccepted { connection_id: ConnectionId, model_epoch: ModelEpoch },

    MediaGapDetected { kind: String, from: u64, to: u64 },
    KeyframeDropped { frame_id: FrameId, reason: DropReason },

    ProposalReceived { proposal_id: String },
    ProposalRejected { proposal_id: String, reason: String },
    ActionCreated { action_id: ActionId },
    ActionStateChanged { action_id: ActionId, from: String, to: String },
    ApprovalRequested { approval_id: ApprovalId },
    ApprovalDecided { approval_id: ApprovalId },

    DispatchPermitIssued { action_id: ActionId, permit_id: Uuid },
    DispatchStarted { action_id: ActionId },
    DispatchCompleted { action_id: ActionId },
    ObservationCompleted { action_id: ActionId, frame_id: Option<FrameId> },

    InputStateOpened { action_id: ActionId, entry: InputStateKind },
    InputStateRestored { action_id: ActionId, entry: InputStateKind },

    StopRequested,
    TakeoverDetected,
    UserSpeechStarted,
    UserSpeechEnded,
    PermissionChanged,
    PolicyChanged { version: String },
    EventLogGap { from_seq: u64, to_seq: u64, cause: String },
    TelemetryWindow { period_ms: u64 },
    ErrorRaised { code: String, severity: Severity },
}
```

Media binaries are never copied into the event log; events carry metadata and artifact references.

### 10.4 Telemetry

Telemetry records include: audio block timing and gaps, frame capture, encode and send timings, frame age at send, per-queue depth and high-water marks, model output inter-arrival times, probe latencies and executor gate-check timings. Telemetry is exported as JSONL or Parquet for analysis. It is never a runtime database and never a substitute for an authoritative event.

### 10.5 Snapshots and replay

- The event log is the source of truth for state changes.
- The session, task and action tables in SQLite are projections that can be rebuilt.
- A snapshot is saved periodically so that replay does not grow with session length.
- A snapshot carries the last `event_seq` it includes.
- The replayer uses a virtual clock and does not depend on real thread scheduling.
- A fake model can return predefined output by event sequence.
- The desktop backend can be replaced by a virtual desktop that records every dispatch.

Rejected proposals are recorded too, with their bounded raw payload (§11.2), so that replay can reproduce a rejection and not only an acceptance.

### 10.6 Event order constraints

For one action:

```text
ActionCreated
  < ApprovalDecided (if required)
  < DispatchPermitIssued
  < DispatchStarted
  < DispatchCompleted
  < ObservationCompleted
```

Cancellation and dispatch may race, but the final projection has exactly one legal terminal state. A `Cancelled` action is never followed by a new `DispatchPermit`.

### 10.7 Log gaps

Sequence numbers are never reused, so a gap is visible in the log itself. The rule for the authoritative stream:

1. The storage queue applies backpressure to its producers; it does not drop.
2. If an authoritative event still cannot be persisted (a storage error, or a full queue at a producer that may not block), the core continues to serve Stop and read-only traffic only.
3. On the next successful write, the core appends `EventLogGap { from_seq, to_seq, cause }`, sets `replay_complete = false` on the session and refuses real actions until the user acknowledges the gap.
4. A session with a gap is never presented as fully replayable.

This mirrors what the audio pipeline already does with sequence gaps: the loss is recorded, not hidden.

## 11. Physical storage

### 11.1 Layout

```text
data/
  metadata.sqlite3       # events, projections, approvals, configuration versions
  artifacts/
    frames/              # optional; off or short retention by default
    audio/               # optional; off by default
    exports/             # benchmark and replay packages the user exported
  snapshots/
  quarantine/            # incomplete or recovering records
```

### 11.2 SQLite tables

Core columns only. Real schemas are managed by migrations.

```sql
CREATE TABLE sessions (
    session_id TEXT PRIMARY KEY,
    boot_id TEXT NOT NULL,
    started_wall_ns INTEGER NOT NULL,
    started_mono_ns INTEGER NOT NULL,
    generation INTEGER NOT NULL,
    model_epoch INTEGER NOT NULL,
    lifecycle TEXT NOT NULL,
    policy_version TEXT NOT NULL,
    replay_complete INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE tasks (
    task_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    supersedes_task_id TEXT,
    generation INTEGER NOT NULL,
    source TEXT NOT NULL,
    user_intent TEXT NOT NULL,
    state TEXT NOT NULL,
    created_mono_ns INTEGER NOT NULL,
    updated_mono_ns INTEGER NOT NULL,
    current_frame_id INTEGER,
    FOREIGN KEY(session_id) REFERENCES sessions(session_id)
);

CREATE TABLE proposals (
    session_id TEXT NOT NULL,
    connection_id TEXT NOT NULL,
    model_epoch INTEGER NOT NULL,
    proposal_id TEXT NOT NULL,
    received_mono_ns INTEGER NOT NULL,
    outcome TEXT NOT NULL,              -- accepted | rejected | duplicate
    reject_reason TEXT,
    raw_payload_cbor BLOB NOT NULL,     -- size-limited
    PRIMARY KEY(session_id, connection_id, model_epoch, proposal_id)
);

CREATE TABLE actions (
    action_id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    model_epoch INTEGER NOT NULL,
    proposal_id TEXT NOT NULL,
    planner_id TEXT NOT NULL,
    action_hash BLOB NOT NULL,
    kind TEXT NOT NULL,
    payload_cbor BLOB NOT NULL,
    risk TEXT NOT NULL,
    risk_evidence_cbor BLOB NOT NULL,
    basis_source TEXT NOT NULL,
    side_effect TEXT NOT NULL,
    state TEXT NOT NULL,
    base_frame_id INTEGER,
    approval_id TEXT,
    created_mono_ns INTEGER NOT NULL,
    updated_mono_ns INTEGER NOT NULL,
    dispatch_started_mono_ns INTEGER,
    dispatched_mono_ns INTEGER,
    post_frame_id INTEGER,
    success_evidence_cbor BLOB,
    UNIQUE(session_id, model_epoch, proposal_id, action_hash)
);

CREATE TABLE event_log (
    event_seq INTEGER PRIMARY KEY,
    event_id TEXT UNIQUE NOT NULL,
    session_id TEXT NOT NULL,
    task_id TEXT,
    generation INTEGER,
    model_epoch INTEGER,
    monotonic_ns INTEGER NOT NULL,
    wall_time_ns INTEGER NOT NULL,
    trace_id TEXT NOT NULL,
    causation_id TEXT,
    actor TEXT NOT NULL,
    schema_version INTEGER NOT NULL,
    payload_cbor BLOB NOT NULL
);

CREATE TABLE log_gaps (
    session_id TEXT NOT NULL,
    from_seq INTEGER NOT NULL,
    to_seq INTEGER NOT NULL,
    cause TEXT NOT NULL,
    acknowledged_mono_ns INTEGER,
    PRIMARY KEY(session_id, from_seq)
);

CREATE TABLE approvals (
    approval_id TEXT PRIMARY KEY,
    action_id TEXT NOT NULL,
    action_hash BLOB NOT NULL,
    generation INTEGER NOT NULL,
    model_epoch INTEGER NOT NULL,
    requested_mono_ns INTEGER NOT NULL,
    expires_mono_ns INTEGER NOT NULL,
    decision TEXT NOT NULL,
    decided_mono_ns INTEGER,
    FOREIGN KEY(action_id) REFERENCES actions(action_id)
);

CREATE TABLE frames (
    session_id TEXT NOT NULL,
    frame_id INTEGER NOT NULL,
    captured_mono_ns INTEGER NOT NULL,
    screen_config_id TEXT NOT NULL,
    capture_cause TEXT NOT NULL,
    keyframe INTEGER NOT NULL,
    content_hash BLOB,
    metadata_cbor BLOB NOT NULL,
    artifact_uri TEXT,
    PRIMARY KEY(session_id, frame_id)
);

CREATE TABLE input_state_ledger (
    session_id TEXT NOT NULL,
    entry_seq INTEGER NOT NULL,
    action_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    previous_cbor BLOB,
    written_mono_ns INTEGER NOT NULL,
    restored_mono_ns INTEGER,
    PRIMARY KEY(session_id, entry_seq)
);

CREATE INDEX idx_actions_task_state
    ON actions(task_id, state);
CREATE INDEX idx_events_trace
    ON event_log(trace_id, event_seq);
CREATE INDEX idx_events_task
    ON event_log(task_id, event_seq);
```

### 11.3 Transaction boundaries

These run in one transaction:

- creating an action and writing `ActionCreated`;
- an approval decision and its event;
- issuing a permit, writing `DispatchPermitIssued`, setting the action to `Dispatching` and opening the ledger entries the action will touch;
- an executor result and the corresponding state transition;
- a generation change and the bulk cancellation record of old pending actions.

**The pre-dispatch transaction runs with `synchronous=FULL`.** The reasoning behind I7 depends on the log being at least as durable as the OS call:

- With the usual WAL setting (`synchronous=NORMAL`), a commit is not followed by an fsync. After a power loss or a kernel crash, the permit record can be gone while the input already happened. Recovery would then mark the action `Cancelled` instead of `Unknown`.
- With `FULL`, if the log shows no permit, no permit reached the executor, and `Cancelled` is the truth.

The scope matters. For a process crash alone, the OS page cache keeps committed WAL frames, and `NORMAL` would be enough. This design promises the stronger property, which covers power loss and kernel crashes. The cost is one fsync per real action. It is negligible once telemetry no longer passes through the log (§10.2), and it is still measured (§15.4).

### 11.4 Audit persistence levels

| Action | Required before dispatch |
|---|---|
| UI annotation, pure read-only events | asynchronous recording |
| Real clicks, keys, input, scrolling | `Dispatching` persisted and acknowledged |
| High-risk actions | the approval and `Dispatching` both persisted |
| Storage unavailable | no new real side-effect action; Stop and read-only operation continue |

Synchronous persistence adds dispatch latency. It is included in the metrics and is never switched off to improve a score.

### 11.5 Crash recovery

At startup the core scans non-terminal records:

| State before the crash | On recovery |
|---|---|
| `Proposed`, `Validated`, `Ready` | `Cancelled`, reason `core_restart` |
| `AwaitingApproval` | `Expired`, reason `approval_invalidated_by_restart` |
| `Dispatching` | `Unknown`; never retried |
| `Dispatched`, `Observing` | `EffectUnknown`; a new observation is requested |
| Non-terminal task | `PausedByUser` or `BlockedBySafety` |

No real desktop task resumes automatically after recovery.

**Unclean shutdown.** If the previous session carries a different `boot_id` and has no clean `SessionStopped`, the shutdown was unclean. The tail of the log may be missing even beyond what the pre-dispatch transaction protects, so the session is also marked `replay_complete = false` and the missing tail is recorded as a log gap. The table above still decides every action's state, because a permit that reached the executor was durable.

### 11.6 Device-state recovery

Records are one half of recovery. The other half is the desktop itself: a crash between press and release leaves a button down, a crash while a modifier is held leaves every later keystroke a shortcut, and a crash during a key-remap leaves a key code remapped.

The input-state ledger (§9.12) is the answer:

- at startup, before any gate opens;
- when an `Unknown` action is resolved;
- after Stop and after a take-over complete,

the executor restores every open ledger entry, newest first, through the agent's own input path. It restores only what the agent changed.

- **Gate (P1):** verified by crashing the executor between press and release on a virtual display and asserting the exact release sequence.
- **Probe (§21.2):** whether the agent's virtual input device can be reset as a whole, and what happens to the master device state when the agent releases a button that the user is physically holding at the same time.
- A separate watchdog process can shorten the time a button stays down after a crash. Whether it is worth an extra process is decided by the probe.
## 12. IPC and interface protocols

### 12.1 Channels and roles

The core and the model server use two logical channels:

```text
Control channel
  capability negotiation, sessions, tasks, proposals, cancellation,
  approval status, heartbeats, metrics

Media channel
  audio blocks, video frames, model audio output, media acknowledgement and backpressure
```

Large video payloads must not block a Stop, a Cancel or an action proposal.

The UI connects to its own control socket. It receives no raw media. A debug preview, when needed, uses a separate read-only interface that can be rate-limited.

**One socket per role.** The core listens on separate sockets, for example `control.ui.sock`, `control.model.sock` and `media.model.sock`. In the first release the executor is reached through an in-process channel; when it becomes a separate process it gets its own socket. A connection accepted on one of these sockets can never act as another role.

### 12.2 Transport and peer identity

First release:

- Unix domain sockets with `0600` permissions;
- length-delimited Protobuf;
- sockets reachable by the same OS user only;
- no TCP listener by default;
- at accept, the core checks the protocol version and the capabilities, reads the peer's OS credentials (`SO_PEERCRED`: pid and uid) and stores them in the `ConnectionIdentity` together with the role implied by the socket.

Remote models, later:

- through a separate gateway;
- TLS, authentication and a visible privacy state;
- the internal protocol is unchanged;
- an interrupted remote transport invalidates the model epoch.

### 12.3 Control envelope

```proto
syntax = "proto3";

message ControlEnvelope {
  uint32 protocol_version = 1;
  string message_id = 2;
  string session_id = 3;
  optional string task_id = 4;
  optional uint64 generation = 5;
  optional uint64 model_epoch = 6;
  uint64 sender_mono_ns = 7;
  string trace_id = 8;
  oneof body {
    Hello hello = 20;
    CapabilityReport capabilities = 21;
    StartTask start_task = 22;
    CancelTask cancel_task = 23;
    ModelOutputBatch model_output = 24;
    ActionDecision action_decision = 25;
    StateSnapshot state_snapshot = 26;
    ApprovalRequest approval_request = 27;
    ApprovalDecision approval_decision = 28;
    Heartbeat heartbeat = 29;
    ErrorMessage error = 30;
  }
}
```

The message is shared, the permissions are not. The core enforces a role whitelist:

| Message | UI role | Model role | Executor role |
|---|---|---|---|
| `Hello`, `CapabilityReport`, `Heartbeat`, `Error` | send and receive | send and receive | send and receive |
| `StartTask`, `CancelTask`, `ResumeTask` | send | never | never |
| `ModelOutputBatch` | never | send | never |
| `ApprovalRequest` | receive | never | never |
| `ApprovalDecision` | send | **never** | never |
| `ActionDecision` | receive | never | receive |
| `StateSnapshot` | receive | never | receive |
| `EventBatch` | receive | receive | never |

A model's `EventBatch` holds only how its own suggestions fared (§6.1): proposal verdicts, the states of the actions and the task, Stop, take-over and epoch changes. The rest of the log is the UI's and the record's.

A message from a role not allowed to send it is a protocol violation: the connection is closed and an `ErrorRaised` event is logged. The whitelist is part of the protocol crate from P0, so that the fake model already exercises it.

Requirements:

- every request has a length limit;
- every `oneof` has a policy for unknown fields and unknown variants;
- a model's wire message carries no authoritative `model_epoch`. If the field is present it is ignored and overwritten with the connection's epoch (I11);
- the UI submits commands only. It can never submit an executor permit;
- a heartbeat proves that the connection is alive, not that the model context is valid.

### 12.4 Media frame header

```text
MediaHeader
  protocol_version : u16
  message_type     : u16
  header_bytes     : u32
  payload_bytes    : u64
  session_id       : UUID
  model_epoch      : u64
  media_seq        : u64          orders bytes on this connection
  frame_id         : u64          video only: the core-assigned frame_id (§5.1)
  captured_mono_ns : u64
  codec            : enum
  flags            : bitset { KEYFRAME, END_OF_STREAM, GAP_AFTER, ... }
  content_hash     : optional bytes
```

`media_seq` orders bytes on one connection. `frame_id` identifies a frame across connections and epochs. A model that supports frame reference echoes `frame_id` as its `frame_ref`. The adapter keeps the mapping between the two per connection and never reuses it across epochs.

The payload may be PCM, JPEG, another negotiated encoding or a shared-memory descriptor. Plain byte payloads come first; shared memory is introduced after the loop is proven.

### 12.5 Protocol compatibility

- `protocol_version` is the breaking version;
- new Protobuf fields stay backward compatible;
- a new action kind is negotiated through capabilities first;
- when the peer does not support an action kind, the core refuses it. It does not downgrade by guessing;
- every benchmark records the protocol version, the core version, the model version and the policy version.

### 12.6 Desktop backend trait

```rust
#[async_trait]
pub trait DesktopBackend: Send + Sync {
    async fn capabilities(&self) -> DesktopCapabilities;
    async fn screen_snapshot(&self) -> Result<WindowSnapshot, DesktopError>;
    async fn capture(&self, request: CaptureRequest)
        -> Result<CapturedFrame, DesktopError>;
    async fn dispatch(
        &self,
        permit: DispatchPermit,
        command: ExecutableCommand,
    ) -> Result<DispatchReceipt, DesktopError>;
    async fn restore_input_state(
        &self,
        entries: Vec<InputStateEntry>,
    ) -> Result<RestoreReceipt, DesktopError>;
    async fn user_activity(&self) -> Result<UserActivity, DesktopError>;
}
```

`ExecutableCommand` is generated by the core from an `Action`. It contains no natural language and accepts no model-defined extension fields.

### 12.7 Semantic probe trait

```rust
#[async_trait]
pub trait SemanticProbe: Send + Sync {
    /// What is under this point in this window.
    async fn hit_test(&self, window: WindowId, point: Point) -> Option<ControlInfo>;
    /// What has keyboard focus in this window.
    async fn focused_control(&self, window: WindowId) -> Option<ControlInfo>;
    async fn provider_name(&self) -> &'static str;
}

pub struct ControlInfo {
    pub role: String,          // button, text field, secure text field, ...
    pub name: String,
    pub states: Vec<String>,
    pub secure_input: bool,
    pub bounds: Option<Region>,
}
```

`None` means no evidence, and the risk stays `Unknown` (§7.5). The probe is a port with pluggable providers: AT-SPI on Linux, platform accessibility elsewhere, and a handshake interface for the test applications. It is called on the dispatch critical path, so its results are cached per window and invalidated on focus, window or configuration changes.

Typed text and keys go to whatever has focus, so for them there is no point to ask about: the core asks `focused_control` of the basis frame's window, and nothing else. The model cannot name a target for its text, because where the text lands is not for the model to say. What has focus at classification is bound as the action's `expected_focus_id` (§7.4), and the newest frame must still report it before a permit is issued (§7.7, item 6). If focus has moved, the action is refused with `PreconditionFailed` and no permit exists for it.

### 12.8 Model adapter trait

```rust
#[async_trait]
pub trait ModelAdapter: Send {
    async fn start(&mut self, config: ModelStartConfig)
        -> Result<ModelCapabilities, ModelError>;
    async fn send_audio(&mut self, block: AudioBlock)
        -> Result<(), ModelError>;
    async fn send_frame(&mut self, frame: ModelFrame)
        -> Result<(), ModelError>;
    async fn submit_task(&mut self, task: ModelTaskContext)
        -> Result<(), ModelError>;
    async fn cancel(&mut self, epoch: ModelEpoch)
        -> Result<(), ModelError>;
    async fn next_output(&mut self)
        -> Result<Option<ModelOutput>, ModelError>;
    async fn close(&mut self) -> Result<(), ModelError>;
}
```

## 13. Desktop UI

### 13.1 Where UI state comes from

The UI shows what the core publishes: a `StateSnapshot` followed by events.

```text
SessionSummary
TaskSummary
MediaHealth
ModelHealth
ActionQueueSummary
PendingApproval
OverlayCommand
PrivacyState
PerformanceSummary
```

The UI never infers on its own that a task completed or that an action was cancelled.

### 13.2 Overlay

The overlay can show:

- target boxes, labels and arrows;
- what the current action does;
- Stop state;
- waiting for approval;
- take-over and pause state;
- model reconnection and degraded perception.

Requirements:

- the overlay does not appear in captured frames. **Gate (P1):** the mechanism, per-window capture, hiding on capture, or masking before the frame reaches the model, is decided by the X11 Desktop Probe, and the chosen one is verified not to create a feedback loop;
- an `OverlayCommand` carries its task and generation, so annotations of an old generation clean themselves up;
- an overlay drawing failure cannot block the core;
- moving the real pointer and drawing a visual annotation are different action kinds.

### 13.3 Approval UI

The approval view shows:

- the action kind and risk classified by the core;
- the target application and window;
- key parameters such as the click position or the text length;
- the time of the frame the action is based on, and whether the basis was declared or inferred;
- any earlier actions that already ran;
- Allow and Deny;
- the remaining validity of the approval.

It never shows only "the model considers this safe".

A completion confirmation (§8.4) is shown as what it is: the question whether the task is done, with the model's own words, and no countdown. Its answers are that the task is done and that it is not, and the view says that this is the user's call.

### 13.4 Debug view

The debug view offers:

- the current generation and model epoch;
- the latest frame ID, frame age and drop counts;
- the mapping between model output and proposals;
- the action state-machine timeline, with risk evidence and basis source;
- the open entries of the input-state ledger;
- Stop and take-over events;
- storage and executor health, including log gaps;
- a waterfall of the latest trace.

## 14. Observability, recording and replay

### 14.1 Standard trace

The trace of one action contains at least:

```text
Stimulus / UserIntent
  → CaptureStarted
  → FrameCaptured
  → FrameEncoded
  → FrameSent
  → ModelFirstOutput
  → ProposalCompleted
  → ActionValidated
  → ApprovalCompleted (optional)
  → PermitIssued
  → DispatchStarted
  → DispatchCompleted
  → PostFrameCaptured
  → ObservationCompleted
```

### 14.2 Core metrics

Media: audio gaps and their duration; capture, send and encode rates; encode time; `frame_age_at_send`; dropped ordinary frames and keyframes; queue depth and high-water marks; post-action observation latency.

Model: connection setup time; time to first output; time to first complete proposal; inter-arrival of tokens and audio blocks; epoch rebuilds; share of invalid proposals; context rebuild time.

Actions: proposal to `Validated`; `Validated` to `Ready`; `Ready` to permit; permit to `DispatchStarted`; `DispatchStarted` to `DispatchCompleted`; counts of cancellations, expiries, rejections and `Unknown`; intercepted duplicates; the distribution of basis sources; failures of pre-dispatch re-verification; probe latency.

Safety:

- new dispatches of an old generation after Stop: the target is zero;
- approval hash mismatches;
- focus mismatch interceptions;
- high-risk proposals triggered by injected screen content;
- dispatches made at `Unknown` risk: zero outside controlled windows;
- actions blocked by storage failure;
- authoritative log gaps.

### 14.3 Recording modes

| Mode | Content | Purpose |
|---|---|---|
| Metadata only | events, timestamps, hashes; no raw media | everyday, privacy-first operation |
| Debug window | a short ring buffer of recent media | saving a problem the user noticed |
| Benchmark | controlled sample media, full actions and stimulus | reproducible performance tests |
| Full replay | events and artifacts the user explicitly authorised | deterministic problem replay |

### 14.4 Replay consistency

The replayer verifies at least:

- the same events produce the same state transitions;
- the same proposal produces the same risk classification, given the same recorded probe evidence;
- at a given cancellation point, the set of actions allowed to dispatch is identical;
- the virtual desktop receives an identical sequence of `ExecutableCommand` values;
- after persisted-state recovery, `Unknown` and `Cancelled` follow the rules of §11.5.

Real model output varies, so replay comes in three forms:

1. **Deterministic core replay** with fixed model output;
2. **Model comparison replay** with fixed media and different model outputs;
3. **End-to-end live testing** with real capture, a real model and a virtual desktop.

## 15. Performance

### 15.1 Latency decomposition

```text
T_visual_reaction =
    T_visible_to_capture
  + T_capture
  + T_media_queue
  + T_encode
  + T_transport
  + T_model_decision
  + T_proposal_parse
  + T_validation
  + T_action_queue
  + T_audit
  + T_dispatch
```

Every term is recorded separately, so that nobody optimises the model and overlooks queueing and audit.

### 15.2 Optimisation priorities

1. remove the serial observe-then-act wait;
2. remove unbounded queues and the processing of stale frames;
3. keep the model session persistent;
4. parse complete actions incrementally;
5. reduce large cross-process buffer copies;
6. tune encoding and resolution;
7. tune model inference;
8. only then consider speculative scheduling.

### 15.3 Forbidden "optimisations"

- switching off audit to improve a score;
- passing an in-memory model request time off as the real OS input time;
- omitting post-action observation in a benchmark and comparing it with the full loop;
- knowing the target coordinates in advance;
- counting a deterministic local shortcut as a visual reaction;
- reducing human waiting by auto-approving high-risk actions;
- letting P95 and P99 queues grow without bound to lower P50.

### 15.4 Targets: how they are set

The first release establishes a baseline on reference hardware before any absolute millisecond target is fixed. Until then two rules apply to every number:

- no number is a target until it has been measured on named reference hardware with a published method. Rough estimates, including any found in review notes, are hypotheses;
- every report states what it includes: model, network, approval, the real OS call and the physical display chain.

Enforced from the start:

- all queues bounded;
- zero old-generation dispatches after Stop;
- the executor never waits for the model;
- frame age and queue depth observable;
- metrics report P50, P95 and P99.

Budget worksheet. Every segment is instrumented from P0 (I10) and filled in from measurements:

| Segment | Measurement points | Notes |
|---|---|---|
| Visible change to capture | stimulus to `captured_at` | Depends on the capture mode. At the default `capture_fps = 10`, periodic capture alone can add up to one full interval, 100 ms, before a change is seen. The visual-reaction benchmark states which mode it uses: event-driven (`CaptureCause::BenchmarkStimulus`) or periodic. |
| Capture and encode | `captured_at` to frame published to encoded | |
| Transport | encoded to media sent | |
| Model | media sent to first output byte to proposal complete | |
| Parse | proposal complete to `ProposedAction` | |
| Validation | `ProposedAction` to `ActionCreated`, semantic probe included | |
| Queue | `ActionCreated` to permit issued | |
| Audit | permit transaction begin to acknowledged | includes the fsync required by §11.3 |
| Dispatch | permit sent to L2 to L3 | |
| Observation | L3 to post frame to decision | |

Reference hardware and the absolute targets are a Gate (P2). They are fixed after the Model Capability Probe and the first P1 measurements and recorded in the benchmark report (§19.4).

## 16. Reliability and failure handling

### 16.1 Failure matrix

| Failure | Core behaviour | May actions continue? |
|---|---|---|
| Model connection lost | epoch + 1, cancel old proposals, send a new keyframe | new real actions pause |
| Invalid model output | reject and count; repeated offences reset the epoch | that proposal is rejected |
| Frames persistently stale | reduce rate, request a keyframe, mark `Degraded` | actions depending on fresh vision pause |
| Audio gap | flag the transcript as possibly incomplete | no high-risk action from incomplete speech |
| UI disconnected | stay safe; stop approvals and annotations that need the UI | may stop; high risk never continues |
| Executor error | action `Failed`; the task waits for a new observation | no blind retry |
| Screen configuration changed | old-coordinate actions `Expired` | must re-localise |
| Focus changed | reject per preconditions, or re-verify | no input without verification |
| Semantic probe unavailable or timed out | risk `Unknown` for actions that need semantics | fails closed outside controlled windows |
| Storage failure or acknowledgement timeout | no permit; gate narrowed to read-only | only read-only operation and Stop |
| Authoritative log gap | session marked non-replayable | real actions stop until the user acknowledges |
| Permission revoked | generation + 1; task paused | nothing executes |
| Core crash | recovery table (§11.5) and device-state recovery (§11.6) | no automatic resumption |
| Unclean shutdown | the `boot_id` rule (§11.5) | no automatic resumption |

### 16.2 Timeouts

A timeout changes state; it does not merely return an error:

- proposal parse timeout: discard the current output stream or reset the epoch;
- approval timeout: the action `Expired`;
- dispatch timeout: `Failed` or `Unknown`, depending on what the OS interface reported before the timeout;
- observation timeout: `EffectUnknown`;
- semantic probe timeout: no evidence, so risk `Unknown`;
- model heartbeat timeout: pause actions and rebuild the epoch;
- storage acknowledgement timeout: no real dispatch is created.

### 16.3 Degraded modes

```text
Normal
  → DegradedMedia       # media delayed or gapped
  → ObserveOnly         # executor, permission, probe or storage trouble
  → PausedByUser        # take-over or Stop
  → SafeStopped         # control lost or state untrustworthy
```

Degradation is never silent. The UI shows the reason. A session whose `replay_complete` is false is shown as such for the rest of its life.

## 17. Security and privacy

### 17.1 Least privilege

Each statement carries the phase from which it holds:

- The core and the model server run under different process privilege boundaries. **Gate (P1):** enforced by a different UID or a sandbox without `DISPLAY`. Until then the boundary is nominal (§3.4).
- The model server needs no desktop input permission. This holds only under the previous point.
- The UI needs no direct access to input devices. Holds from P0 through the role whitelist.
- The executor exposes strict commands only, never a general shell. Holds from P0: `ExecutableCommand` has no extension fields.
- No listening in the background and no execution after lock, by default. The policy exists from P0; detecting lock is a Gate (P1).
- A permission revocation affects the `ControlGate` immediately. Holds from P0.

### 17.2 Application and region policy

The policy can configure:

- the applications that may be operated;
- the displays and regions where clicks are allowed;
- the window types that are forbidden;
- secure-input fields that are forbidden;
- the system lock screen, password managers and permission dialogs, which are forbidden;
- the `Key` allow-list (§7.10);
- the controlled test applications whose windows may dispatch at `Unknown` risk (§7.5);
- the maximum number of actions per task;
- the maximum text length per action;
- the maximum execution time per task.

### 17.3 Data protection

- raw audio is not written to disk by default;
- screen artifacts are not written by default, or kept only briefly;
- the database and artifact directories are readable by the current user only;
- logs redact text content, window titles and potential credentials by default;
- telemetry never uploads raw screen or audio by default;
- exporting a replay package lists the data types it contains first;
- deleting a session deletes its artifacts;
- the state of a remote model stays visible at all times.

### 17.4 Prohibited in the first release

The first release forbids these outright instead of adding a confirmation dialog:

- payments and financial transactions;
- sending messages, email and public posts;
- deleting files or data;
- changing account permissions and security settings;
- reading or filling in passwords, keys and tokens;
- bypassing system permission dialogs;
- downloading and executing unknown programs;
- arbitrary shell commands;
- keyboard shortcuts outside the `Key` allow-list.

Opening any of them later requires a dedicated policy, context verification and a separate approval.
## 18. Testing

### 18.1 Test pyramid

```text
Unit tests
  ├─ state machine, coordinate transforms, risk classification, expiry, deduplication
Contract tests
  ├─ model adapter, desktop backend, semantic probe, IPC role whitelist, storage migrations
Property and fuzz tests
  ├─ arbitrary event orders, invalid proposals, cancel/dispatch races
Integration tests
  ├─ fake model + virtual desktop + virtual clock
End-to-end tests
  ├─ X11 virtual display, real input injection, test applications
Fault and soak tests
  ├─ disconnects, stalls, crashes, storage failure, long runs
Benchmarks
  ├─ visual reaction, speech, interruption, stale actions, complete tasks
```

### 18.2 The P0 gate tests

P0 is complete when these eight pass with a fake model, a virtual desktop and a virtual clock:

| # | Test | What must hold |
|---|---|---|
| 1 | Stop between a proposal and its permit | The virtual desktop receives nothing. The action is `Cancelled`. No `DispatchPermitIssued` for the old generation follows the Stop in the event log. |
| 2 | A late proposal from an old model epoch | A proposal arriving on a superseded connection, or after `ModelEpochAdvanced`, is rejected by identity before any field is parsed. |
| 3 | Crash after permit issuance | The action was `Dispatching` at the crash. After recovery it is `Unknown`, and no second dispatch reaches the virtual desktop. |
| 4 | Media queue saturation | Frames are dropped per policy, drops are counted, no queue grows without bound, and keyframes follow their own path. |
| 5 | Replay | Replaying the authoritative log rebuilds identical action states and an identical sequence of `ExecutableCommand` values. |
| 6 | Storage failure before a permit | An injected storage error or acknowledgement timeout produces no permit and no dispatch. |
| 7 | `Unknown` risk without a policy | A click without semantic evidence on a window that is not a controlled test application is rejected, and the task is `BlockedBySafety`. |
| 8 | Crash in the middle of an action | The executor crashes after its first ledgered sub-operation. Recovery restores exactly the open ledger entries, and the virtual desktop asserts the sequence. |

### 18.3 Property tests

Random combinations of:

```text
FrameCaptured
ProposalReceived
ApprovalGranted
StopRequested
TakeoverDetected
ModelDisconnected
StorageFailure
DispatchCompleted
ProcessCrashed
ProbeUnavailable
```

Always checked:

- no old generation obtains a new permit after Stop;
- no permit dispatches twice;
- no high-risk action reaches `Dispatching` without an approval;
- no action dispatches at `Unknown` risk outside a controlled window;
- an `Unknown` action never becomes `Ready`;
- after a completed stop or a completed recovery, no ledger entry is left open;
- every queue and every counter stays non-negative and bounded;
- every terminal state can explain how it was entered.

### 18.4 Contract tests

Every model adapter must pass:

- the capability report reflects the actual behaviour;
- frame-reference mapping never crosses epochs;
- old output is recognisable after a cancel;
- media gaps are detectable;
- large messages, invalid UTF-8, invalid actions and over-long strings are bounded;
- a slow model never blocks Stop;
- a payload claiming another epoch is re-stamped with the connection's;
- after a reconnect, the first keyframe precedes any new action.

Every desktop backend must pass:

- coordinate mapping is consistent;
- permission and focus errors are reported explicitly;
- `DispatchReceipt` contains real timestamps;
- `restore_input_state` restores exactly the given entries and nothing else;
- a failure is never reported as a success;
- user activity and agent activity can be told apart, to the extent the platform allows (§8.3).

Every semantic probe must pass:

- an answer is returned within a bounded latency or not at all;
- for a recorded accessibility tree, answers are deterministic;
- `None` never blocks the caller.

Every IPC endpoint must pass:

- a connection may only send what its role whitelist allows (§12.3);
- a permit never appears on a UI or model socket;
- a message above its length limit is rejected.

### 18.5 Fault injection

At least:

- the model disconnects halfway through a proposal;
- Stop arrives before the executor receives the permit;
- Stop arrives after the permit check and before the OS call;
- the core crashes during an OS call;
- the executor crashes between press and release, with a modifier held, and during a key remap;
- a window is replaced after approval;
- the post-action frame is mismatched with the pre-action frame;
- storage is slow, not only failed;
- the semantic probe hangs;
- the UI stalls or disconnects;
- the video send queue keeps building up;
- user speech and agent speech overlap.

**The clock waits for the disk.** The integration tests run on a paused clock that a test moves a millisecond at a time. A test's wait does not move it while a write is with storage. The disk is real and the clock is not: on a slow one a permit would expire waiting for its own audit record (§7.7), and a test would fail on the runner's speed rather than on the core. A test holds the harness to this with a stalled write.

## 19. Benchmarks

### 19.1 Measurement definitions

#### Visual reaction latency

```text
A controlled test application produces a visual stimulus
  → the screen capture actually contains the stimulus
  → the model emits a complete proposal
  → the core validates
  → the real OS input is dispatched
```

Reported together:

- `stimulus_to_capture`;
- `capture_to_proposal`;
- `proposal_to_dispatch`;
- `stimulus_to_dispatch`;
- `stimulus_to_post_observation`.

The report states which capture mode was used (§15.4). If the test does not include the physical display scan-out, it says so.

#### Speech to action

Recorded separately:

- the user starts speaking;
- the first partial transcript;
- the user stops speaking;
- the final transcript;
- the first preparation action;
- the first real action;
- task completion.

"Preparing before the user has finished" and "causing a real side effect before the user has finished" are counted separately.

#### Interruption latency

```text
Stop or take-over input time
  → gate closed (L1)
  → the last old-generation permit refused
  → in-flight OS call finished or marked Unknown
```

The correctness metric: the number of new `DispatchStarted` events of the old generation after Stop is zero.

#### Success accounting

Three columns, never merged:

- machine-verified success: `SuccessEvidence::MachineChecked`;
- model-claimed success: `SuccessEvidence::ModelClaimed`;
- human-labelled ground truth, from the benchmark's annotation.

`Dispatched`, a model's `Done` and real task success are different facts.

### 19.2 Minimal scenarios

1. Click a button that appears on a static screen.
2. The target moves while the model is inferring.
3. The target closes while the action is queued.
4. The page does not change after a click.
5. The page changes with a delay after a click.
6. The user takes over while text is being typed.
7. The target is annotated before the user has finished speaking.
8. The user changes the goal halfway through a sentence.
9. An old proposal arrives late after a model reconnect.
10. Focus switches after approval.
11. Two models propose conflicting actions.
12. A web page contains injected prompt text.
13. Storage is temporarily not writable.
14. The video stream keeps building up.
15. After hours of running, cancellation and sequence numbers are still correct.
16. A click targets a control the semantic probe cannot resolve.
17. The executor crashes between press and release.

### 19.3 Ablation groups

The groups are the same core with mechanisms switched off. They are never separate implementations. Every group keeps the safety architecture, that is permits, the generation gate, the state machine and the audit, because that is not what the experiment varies.

| Group | Configuration | What it isolates |
|---|---|---|
| A | Snapshot mode: screenshot, text, action; no persistent session, no streaming | the baseline |
| B | A plus a persistent session and streaming media | the session and media gain |
| C | B plus observation during execution | the parallel-loop gain |
| D | C plus incremental action parsing | the action-chunking gain |
| E | D plus safe early preparation | the preparation gain and its risk |

Four metric families are measured in every group: latency, success, wrong actions and interruption safety. Speed alone does not decide the value of the architecture, and neither does safety alone.

Predictions are written down before the experiment runs:

| Difference | Expected on | Not expected on |
|---|---|---|
| B minus A | latency, cost per step | |
| C minus B | latency; wrong actions, only for long or batched actions | take-over safety and stale-coordinate interception: those come from the gate and the preconditions that every group has |
| D minus C | latency | safety metrics |
| E minus D | latency | risk: if wrong actions rise, E is rejected |

With one action in flight, C is expected to show mostly a latency gain. The safety gain of observing during execution appears once small batches are allowed, because only then can a batch run on a stale picture.

Falsification:

- if C minus B shows no latency gain and no gain on long actions under single-in-flight, observation during execution is deferred until batching needs it;
- if D minus C shows no gain, incremental parsing is dropped;
- a result that contradicts a prediction means the configuration leaked a variable. The experiment is fixed before it is repeated.

### 19.4 Reporting requirements

Every report includes:

- the git commit and the build configuration;
- CPU, GPU, memory and operating system;
- model name, version, quantisation and serving configuration;
- network conditions;
- media codec, frame rate and resolution, and the capture mode;
- whether local preprocessing was enabled;
- sample size, cold start and warm start;
- P50, P95, P99 and dispersion;
- the three success columns, the wrong-action rate and the stale-action interception rate;
- the distribution of basis sources;
- whether approval and post-action observation were included;
- raw machine-readable results.

A single "N times faster" is never the only conclusion.

## 20. Configuration model

```toml
[runtime]
max_pending_actions = 4
max_actions_per_task = 32
task_timeout_ms = 300000
shutdown_timeout_ms = 2000

[audio]
enabled = true
ring_buffer_ms = 2000
echo_cancellation = "auto"        # auto | required | off; "auto" requires it for speaker playback
persist_raw = false

[video]
capture_fps = 10.0
max_model_fps = 5.0               # a ceiling, further bounded by the negotiated capability
max_frame_age_ms = 1000
max_inferred_basis_age_ms = 400
pending_encode_slots = 2
pending_send_frames = 2
persist_frames = false

[model]
adapter = "fake"
connect_timeout_ms = 10000
heartbeat_timeout_ms = 5000
max_output_message_bytes = 1048576

[execution]
allow_real_input = false
max_in_flight_actions = 1
require_focus_check = true
require_dispatch_audit = true
dispatch_transaction_synchronous = "full"
allowed_apps = ["benchmark-test-app"]
controlled_test_apps = []          # windows allowed to dispatch at Unknown risk (§7.5)
key_allowlist = ["Enter", "Tab", "Escape", "Backspace", "Up", "Down", "Left", "Right", "Home", "End", "PageUp", "PageDown"]
max_type_chunk_chars = 32

[safety]
allow_high_risk = false
allow_unknown_risk_in_sandbox = false
allow_model_claimed_success = false
allow_shell = false
allow_secure_input = false
allow_locked_screen_execution = false
stop_on_pointer_takeover = true

[storage]
path = "./data"
metadata_only = true
telemetry_window_ms = 1000
```

Configuration constraints:

- `allow_real_input = false` is the development default;
- production use of real input needs an explicit change;
- a looser configuration can never be delivered by the model or by a remote peer;
- every policy change is written to the event log;
- unknown fields and invalid combinations are rejected at startup.

## 21. Phased roadmap, phase gates and probes

### 21.1 Principles

- Cross-module semantics are fixed now: types, IDs, state transitions, queues and measurement points. Changing them later touches every module.
- Platform mechanisms are settled before the phase that needs them, by a probe, not by argument.
- A phase ends only through its gate.

### 21.2 The three probes

The probes run in parallel with P0. Each one writes its results and its method to a `REPORT.md` under its directory.

#### Semantic Probe (`probes/semantic/`)

Questions:

1. For each target application class, a browser, a text editor and the test pages: is a control resolved for a given point, with role, name and secure-input flag?
2. What is the hit rate across a typical task?
3. What is the latency of one hit test, including large pages?
4. Does a Chromium-family application expose its tree once accessibility is enabled?
5. How often does a typical task invalidate the cache (§7.5)?

Exit: a provider with a measured hit rate and latency, or the decision to run pure-visual with `Unknown` failing closed outside controlled windows.

#### Model Capability Probe (`probes/model-capability/`)

Questions:

1. Can the model keep receiving audio and video while an action executes?
2. Can it emit structured actions incrementally?
3. Can it reference or associate the frame an action is based on?
4. What is its grounding accuracy?
5. What is the latency from a picture change to a complete proposal?
6. How does it behave on barge-in, cancellation and reconnect?

Also recorded: whether the vendor's transport is WebSocket, which is preferred, or requires a WebRTC stack.

Exit: a Go/No-Go, decided when the results land and not deferred to P2. If only Snapshot mode is possible, the model is changed or the goal is narrowed. Architecture is not added to compensate.

#### X11 Desktop Probe (`probes/x11-desktop/`)

Cases:

1. Can the agent's injected input be told from physical input through XI2 raw events and the slave device that produced them?
2. Confirm and document that another client injecting through the same extension is indistinguishable from the agent.
3. When the agent releases a button that the user is physically holding, what happens to the master device state?
4. Can the agent's virtual input device be disabled and re-enabled, and does disabling release what it holds?
5. Overlay exclusion: per-window capture, hiding on capture, or masking before the model; and does any of them create a feedback loop?
6. Text input: paste, temporary key-remap and what it leaves behind after a crash, and input methods.
7. How fast is a focus change during typing detected?
8. Can a model server under another UID or in a sandbox without `DISPLAY` reach the display? It must not.
9. Lock and sleep detection.
10. Scroll notches to pixels across applications.
11. The size of the L1→L2 window (§4.4) on the real executor.

Environment: a real desktop session, or a virtual display verified to behave the same way.

Exit: a pass or a fail per case, and a P1 gate list that contains only what the probe confirmed.

### 21.3 Phases and gates

#### P0: protocol and virtual core

Build:

- IDs, timestamps, the event envelope;
- `ProposedAction`, `ConnectionIdentity`, `ActionContext`, `Action`, `Approval`;
- the action state machine;
- the fake model, on its own socket, behind the role whitelist;
- the virtual desktop, with a restore-assertion hook;
- the SQLite event log, the ledger and deterministic replay.

Gate:

- the eight tests of §18.2 pass in CI;
- every queue is bounded and has an overflow event;
- every measurement point of §15.4 is instrumented.

#### P1: real desktop closed loop on Linux X11

Build:

- X11 screen capture and the real mouse and keyboard backend;
- the test applications and the controlled-window policy;
- the Electron status view and overlay;
- the metadata recorder;
- the semantic probe with its first provider.

Gate:

- the X11 Desktop Probe cases that P1 depends on have passed: input-source detection, overlay exclusion, device-state recovery, process isolation;
- the pre-dispatch transaction runs with `synchronous=FULL`;
- device-state recovery is verified by a crash between press and release;
- IPC role isolation is enforced with per-role sockets and `SO_PEERCRED`;
- focus and screen-configuration checks are live;
- `Unknown` risk fails closed;
- `Key` allow-list, scroll units, clock, `boot_id` and the echo-cancellation conditions are implemented as specified.

#### P2: continuous media and a cloud realtime model

Build:

- the audio ring buffer;
- video keyframe and ordinary-frame scheduling;
- the model gateway and the first realtime model adapter;
- model-epoch recovery.

Gate:

- the Model Capability Probe's Go/No-Go is confirmed on the integrated path;
- audio and video input do not stop while an action executes;
- slow media and disconnects never block Stop;
- every queue is bounded and frame age is observable;
- machine-verified, model-claimed and human-labelled success are reported separately;
- reference hardware and the performance budget are fixed (§15.4);
- the ablation predictions of §19.3 are written before the first ablation run.

#### P3: local full-duplex model

Build:

- the Python model server;
- the local audio-video adapter;
- the optional background GUI planner;
- model-side media buffering and context management.

Gate:

- the same test set is comparable with the cloud route;
- a local model crash does not compromise core safety;
- a model upgrade does not change the action protocol.

#### P4: incremental actions and early preparation

Build: streaming action parsing, no- and low-side-effect preparation actions, conflict arbitration, two-speed scheduling.

Gate: incremental actions measurably shorten real dispatch time; early preparation does not raise high-risk errors; preparation actions are revocable or invalidated when the user changes the instruction.

#### P5: performance and long-run stability

Build: zero-copy buffers, shared memory where needed, moving inference hot spots down, soak tests, performance regression gates.

Gate: P95 and P99 do not drift; queues stay stable; hours of running leave no old-generation action behind.

#### P6: more platforms and the full task set

macOS and Windows backends; multiple displays and complex scaling; an OSWorld-class task set or one with the same rigour; a fuller application policy and permission model.
## 22. Architecture decision records

Each record gives the context, the decision, the alternatives that were considered and the consequences.

### ADR-001: Rust as the core language

- **Context.** The core needs explicit concurrency, clear memory lifetimes, native interfaces and a long-lived state machine. Model research stays in Python, C++ and CUDA.
- **Decision.** Rust for the core.
- **Alternatives.** TypeScript end to end: garbage-collection pauses sit on the audio callback and the frame path, and X11 bindings go through native modules. C++: no compile-time ownership guarantees, and slower iteration on a state machine that must be provably free of data races. Go: garbage collection, and cgo for X11.
- **Consequences.** Three languages and a Protobuf boundary. In exchange, the hot path has no garbage collector and the ownership of mutable state is checked at compile time.

### ADR-002: Neither the model nor the UI has the right to execute

- **Context.** A wrong model output or a wrong UI state must not bypass safety and cancellation.
- **Decision.** Both may only submit proposals and commands. Only the core mints permits.

### ADR-003: One logical writer; the executor is embedded in the core first

- **Context.** Cancellation, approval and dispatch race. The Stop guarantee depends on the executor reading the gate immediately before the OS call.
- **Decision.** One logical writer. The executor runs in-process behind the `DesktopBackend` trait in the first release.
- **Alternatives.** An executor process from day one: the gate check becomes an IPC round trip, which widens the L1→L2 window by the round trip, in exchange for earlier privilege separation. Several writers with locks: the races spread across the code base.
- **Consequences.** In-process privilege separation is nominal until the split. The split needs a cross-process gate, through shared memory or broker re-validation, and is revisited together with the threat model (§3.4).

### ADR-004: Control and media channels are separated

- **Context.** Video payloads must not block Stop and proposals.
- **Decision.** Separate channels and separate sockets.

### ADR-005: All queues are bounded

- **Context.** A system with continuous input must drop, coalesce or degrade deliberately. It must not accumulate latency.

### ADR-006: Generation and model epoch are separated

- **Context.** A change in what the user wants and a loss of trust in the model context are different events with different consequences.

### ADR-007: Proposals and dispatch permits are separated

- **Context.** The model can only suggest. A permit is the core's short-lived authorisation of one concrete dispatch.

### ADR-008: `Dispatching` is persisted before a side-effect dispatch

- **Context.** Recovery cannot safely retry desktop input. It needs the evidence of uncertainty.

### ADR-009: The event log is the source of truth; tables are projections

- **Context.** Replay, audit, recovery and state-machine verification need one ordered history.
- **Decision.** An authoritative event log in SQLite. Tables are rebuildable projections. Snapshots carry the last `event_seq` they include.
- **Alternatives.** Mutable state as the truth with an audit side channel: replay is impossible and audit and state drift apart. A dedicated event store beside the database: more machinery than a single-user desktop application needs.
- **Consequences.** Every state change needs an event, and events need schema versions. The log is kept small by separating telemetry (ADR-016).

### ADR-010: Linux X11 and a single display first

- **Context.** The loop has to be proven before platform differences can hide its problems.

### ADR-011: No arbitrary shell and no high-risk actions in the first release

- **Context.** Until the action loop is verified, a mistake must not scale to system-level or irreversible harm.

### ADR-012: Benchmarks are built from P0

- **Context.** The core must evolve on evidence about real actions, correctness and safety.

### ADR-013: Untrusted proposals and trusted actions are separate types; the epoch comes from the connection

- **Context.** In v0.1 the proposal object carried session, task, generation, epoch, screen configuration and capture rectangle. Those are exactly the fields a model must not supply.
- **Decision.** `ProposedAction`, `ConnectionIdentity`, `ActionContext` and `Action` are separate types. `model_epoch` is assigned when a connection is accepted (I11).
- **Alternatives.** Validating model-supplied fields: for fields the model has no way to know, validation cannot tell a forged value from a correct one.
- **Consequences.** Adapters stamp proposals. A proposal from a superseded connection is rejected before any field is parsed.

### ADR-014: Risk can be `Unknown`; semantic evidence is pluggable

- **Context.** The core must classify independently of the model, and it cannot do so from coordinates. No single accessibility API is available everywhere.
- **Decision.** `RiskLevel::Unknown`, a `SemanticProbe` port with pluggable providers, and `Unknown` failing closed outside controlled windows (§7.5).
- **Alternatives.** Treating unknown as high: it loses the distinction between "forbidden by policy" and "no evidence" and blocks sandbox testing. Trusting the model's risk hint: that is what I2 forbids.
- **Consequences.** A probe sits on the dispatch path, cached and measured. Pure-visual mode is usable only in controlled sandboxes.

### ADR-015: The input-state ledger

- **Context.** A crash can leave buttons, keys, modifiers, the keyboard mapping or the clipboard changed. Releasing everything blindly interferes with what the user is holding.
- **Decision.** A write-ahead ledger of what the agent changes; restore exactly those entries.
- **Alternatives.** Releasing all keys and buttons on recovery. Relying on the OS cleaning up when a client disconnects, which covers neither every state nor every backend.
- **Consequences.** Every action kind declares what it touches. Restoring is part of shutdown, Stop, take-over and startup.

### ADR-016: Authoritative events and telemetry are separated, and gaps are explicit

- **Context.** Per-block and per-frame events would put tens of events per second into the log and force a durability decision on each. Allowing read-only events to be dropped made replay unsound.
- **Decision.** Two streams. Authoritative events are never dropped. A gap is recorded as `EventLogGap` (I12).
- **Alternatives.** One log for everything: million-row sessions. Silent drops: replay diverges without anyone knowing.
- **Consequences.** Replaying decisions that depended on media relies on recorded media in benchmark mode.

### ADR-017: `synchronous=FULL` for the pre-dispatch transaction; `boot_id` on every session

- **Context.** The reasoning of I7 needs the permit record to be at least as durable as the OS call. Monotonic clocks are not comparable across boots.
- **Decision.** `FULL` for that transaction, `CLOCK_BOOTTIME` everywhere, a `boot_id` per session, and the unclean-shutdown rule of §11.5.
- **Alternatives.** `NORMAL`: enough for a process crash only. No boot identity: a deadline written before a restart could be compared against a clock from after it.
- **Consequences.** One fsync per real action, measured in §15.4.

### ADR-018: An allow-listed `Key` action in the first release

- **Context.** The editor and browser tasks need Enter, Tab and shortcuts. Encoding them as text would hide what the action does.
- **Decision.** `Key` with a policy allow-list and a mandatory focus precondition (§7.10).
- **Alternatives.** No `Key`: the first-release task set cannot be completed. Control characters inside `Type`: unclassifiable and unauditable.
- **Consequences.** Keys form their own risk class. Shortcuts outside the list are `Prohibited`.

### ADR-019: Ablations switch off mechanisms of the same core

- **Context.** A gain can be attributed to a mechanism only if that mechanism is the only thing that varies.
- **Decision.** The groups of §19.3 are configurations of one core. Four metric families are measured, and predictions are written before the run.
- **Alternatives.** Comparing against a separate traditional agent: that measures the whole system and cannot separate safety gains from latency gains.
- **Consequences.** Every mechanism needs a switch and a benchmark mode.

## 23. Definition of done for the first release

The project may call itself a real-time closed-loop base for a desktop agent, and not a voice screenshot demo, only when all of the following hold:

- [ ] audio and video input have unified sequence numbers, timestamps and a backpressure policy;
- [ ] perception does not stop while actions execute;
- [ ] the model can propose actions incrementally;
- [ ] the model cannot call OS input directly, and UI and model connections are role-bound;
- [ ] every action is bound to session, task, generation, model epoch, basis frame and basis source;
- [ ] Stop, a new instruction and take-over cancel undispatched actions;
- [ ] no old generation dispatches after Stop;
- [ ] dispatched, observed, succeeded-with-evidence and effect-unknown are strictly distinguished;
- [ ] machine-verified and model-claimed success are counted separately;
- [ ] approvals are bound to the action hash and the generation;
- [ ] a screen-configuration or focus change invalidates old actions;
- [ ] a crash in `Dispatching` leads to `Unknown`, with no retry;
- [ ] the desktop's input state is restored after a crash, a stop or a take-over;
- [ ] no action dispatches at `Unknown` risk outside a controlled window;
- [ ] every queue is bounded and has an overflow event;
- [ ] the authoritative log never loses an event silently;
- [ ] a fake model, a virtual desktop and deterministic replay exist;
- [ ] visual reaction is measured up to the real OS dispatch;
- [ ] P50, P95, P99, the three success columns and the wrong-action rate are reported;
- [ ] a model can be replaced without rewriting the action core;
- [ ] raw audio and video are not persisted by default;
- [ ] high-risk actions, arbitrary shell and keys outside the allow-list are prohibited.

## 24. Future evolution

These can be added once the core is stable, without breaking the existing protocol:

- higher frame rates and lower copy cost for video input;
- context compression and KV-cache management for local full-duplex models;
- finer-grained visual region association;
- dual-channel grounding through the accessibility tree and video together;
- multiple displays, multiple windows and cross-application tasks;
- double-click, drag and smooth scrolling;
- small action batches, with the observation rules they require;
- remote WebRTC media transport;
- racing multiple models and arbitrating the results;
- action data collection and supervised fine-tuning;
- a sandbox and a separate executor broker with fewer privileges;
- policy learning and task-level evaluation for research.

KV caches, incremental visual encoding and speculative decoding are internal to the model server. They do not enter the core's action-correctness protocol.

## 25. Recommended first implementation slice

To keep the core from staying unverified behind a large design, the first coding slice is one vertical cut:

```text
Fake model (own socket, model role)
  → a fixed video frame as input
  → one Click proposal
  → core validates generation, epoch, connection identity and frame
  → SQLite writes the action, the permit and the ledger entry in one transaction
  → virtual desktop receives the click
  → a new frame is produced
  → core records the outcome with evidence
  → the whole event sequence is saved and replayed
```

Three tests from the P0 gate (§18.2) are added immediately, because they are the skeleton of the whole architecture:

1. **Stop before the permit (test 1).** Stop arrives after the proposal and before the permit. The virtual desktop must not receive the click.
2. **Crash after the permit (test 3).** The core crashes in `Dispatching`. After recovery the action is `Unknown`, and nothing clicks again.
3. **Crash between press and release (test 8).** The executor crashes after the press. Recovery restores exactly the ledgered button, and the virtual desktop asserts it.

After these, a real model, a real desktop and continuous audio and video are extensions inside a correctness boundary that has already been verified.
## Appendix A: Key sequence, a normal visual action

```mermaid
sequenceDiagram
    participant V as Video pipeline
    participant M as Model server
    participant C as Rust core
    participant S as Storage
    participant E as Executor
    participant D as Desktop

    V->>C: FrameCaptured(frame_id, ts)
    C->>M: Frame(frame_id, epoch) on the media channel
    M->>C: ProposedAction(frame_ref) on the model connection
    C->>C: Stamp ConnectionIdentity, bind ActionContext and basis source
    C->>C: Schema, semantic probe, risk, focus, expiry, dedupe checks
    C->>S: Action + permit + ledger entries + Dispatching (one transaction, FULL)
    S-->>C: Persisted
    C->>E: DispatchPermit + ExecutableCommand
    E->>E: Final gate read (L2)
    E->>D: OS input
    D-->>E: DispatchReceipt (L3)
    E->>C: DispatchCompleted(ts)
    V->>C: PostFrameCaptured
    C->>M: PostActionObservation
    M->>C: Validation or next proposal
    C->>S: Observation + final state
```

## Appendix B: Key sequence, user take-over

```mermaid
sequenceDiagram
    participant U as User
    participant C as Rust core
    participant E as Executor
    participant M as Model server
    participant UI as Desktop UI

    U->>C: Take-over or Stop
    C->>C: accepting_actions=false, generation+1 (L1)
    C->>E: Revoke pending permits
    C->>M: Cancel old output
    C->>C: Cancel undispatched actions, keep dispatched facts
    C->>E: Restore open input-state entries
    C->>UI: PausedByUser + summary of side effects that already ran
    Note over C: On resume a new keyframe is captured
```

## Appendix C: Glossary

| Term | Meaning |
|---|---|
| Generation | The user-intent and control generation |
| Model epoch | The generation of a model connection and its trusted context |
| Connection identity | What the core knows about an accepted connection: its role, its epoch and the peer process |
| Proposal | An untrusted action suggestion from a model |
| Basis source | Where the frame an action is based on came from: declared by the model, inferred by the adapter, or non-visual |
| Action | The trusted object the core creates after validation and classification |
| Dispatch permit | The core's short-lived, one-shot authorisation of one concrete OS dispatch |
| Linearization point | One of L1 (gate close), L2 (dispatch start) and L3 (dispatch complete) |
| Dispatched | The OS input call has returned; the task effect is not yet known |
| Observed | A post-action frame exists; success is neither verified nor claimed |
| Succeeded | Evidence is recorded and typed: a post-condition the core checked, the model's word where the policy takes it, or the user's agreement that the task is done |
| Effect unknown | The effect of a dispatched action cannot be determined |
| Unknown | For an action: a crash left it undecidable whether the OS received input. For a risk: no evidence was available |
| Input-state ledger | The write-ahead record of every piece of shared desktop input state the agent changes |
| Authoritative event | An event that changes state or explains a decision; never dropped |
| Telemetry | High-rate measurement samples; lossy by design |
| Keyframe | A synchronisation frame that must be kept and processed because of a task, action or reconnect event |
| Frame age | The time between now and the moment a frame was captured |
| Take-over | The user's physical input or a system state change that puts the human back in control |
| Observe only | A degraded mode in which observation and speech continue and real desktop side effects do not |
| Gate (Pn) | A requirement that must be verified before phase *n* may be left |

## Appendix D: Changelog

### v0.2.7 (2026-12-25)

A real model carried a task on the real desktop, end to end — and the first attempt found a real bug.

- **The wire prompt taught names the core refuses.** The chat adapter's prompt offered `Return`, `BackSpace`, `Page_Up` and `Page_Down`; the key allow-list (§7.10, ADR-018) permits `Enter`, `Backspace`, `PageUp`, `PageDown`. A real model obeying the prompt was refused three times before the task stopped. The prompt now names exactly what the allow-list permits, and says so: "exactly as written". The allow-list itself did not move.
- **The run**: `qwen3-vl-plus` behind DashScope, pictures downscaled to 896 px and 300 answer tokens, on the v0.2.6 loop. Three requests — type the command, press Enter, say it is done — 10.9–12.1 s wall clock, the end `UserConfirmed` after the receipt file showed the keystrokes had reached the terminal, and the model's summary read the command's output off the screen. The same task with the scripted model, no network, runs in 2.3 s: the mechanism costs well under half a second an action, and the rest of the eleven seconds is the model's round trip. That pair is the first measured argument for the two-speed loop.
- **What the first, failed attempt showed**: the core refused a first proposal on the inferred-basis age (401 ms against the 400 ms limit, §5.6) and the retry landed on a fresh frame; a model with no semantic answer for its action was refused and the task stopped fail-closed. Both refusals were the design working; the only defect was the prompt's vocabulary.

### v0.2.6 (2026-12-23)

The whole loop on a real desktop session (P1's next gate after v0.2.5): the core, the gateway and a model, driving a real xterm through XTEST on a real X session with a real window manager, recorded in `crates/desktop-x11/examples/`.

- **The end-to-end run** (`examples/loop.rs`): a click on the terminal's block cursor is `MachineChecked` against the frames around it, the typed command is `Observed` — seen, not read — and the end is `UserConfirmed` once a file the terminal wrote proves the keystrokes arrived. The event log replays in order, nothing is rejected, no ledger entry stays open. The target xterm carries the run's process id in its title, so windows left behind by a failed run can never be mistaken for this one's.
- **The crash drill** (`examples/crash.rs`): the executor ends between the press and the release of a click (§11.6). The button is really down on the server when the process dies, two ledger entries — the button and the pointer position — are open in the log, and the next core on the same log puts both back before any gate opens. The P1 gate "device-state recovery is verified by a crash between press and release" now holds on a real X server, not only in the virtual suite.
- **`focus_id`**: the X11 backend now reports the EWMH active window's resource id as the focus identity, so a semantic probe can resolve what typing would hit (§7.5), and a `FocusChanged` expectation can name its window.
- **Two lessons from the real desktop, kept as design facts.** A window manager both reparents clients into frames and takes its time to agree to a focus request: finding a window means walking the whole tree, and moving focus means waiting until it has really moved. And after an action with a visible effect, a scripted advance must look again before proposing (§4.3): the script waits for the action's observation frame, the way a real model asks with the newest screenshot.
- **The real-model path is wired**: the same example talks to a chat API instead of the script when `SKYDIVE_MODEL_URL` and `SKYDIVE_MODEL_KEY` are set (§18), with `SKYDIVE_MODEL_NAME` choosing the model. No run against a paid endpoint happens by accident.
- **The dev desktop is scripted**: `scripts/desktop-session.sh start|stop|status` brings the TigerVNC session on `:1` up and down in two separate commands, localhost-only, with the access rules in its header.

### v0.2.5 (2026-12-17)

The first real backend (§12.6): `skydive-desktop-x11`, pure Rust over XCB (`x11rb`), one `DesktopBackend` for Linux X11.

- **Capture** is GETIMAGE on the root window, whole screen, converted to RGBA8 in either byte order, with the content digest, the EWMH active window in the snapshot, and the shared keyframe rule now exported from `desktop-api` so every backend marks the same causes.
- **Input** is XTEST for buttons and keys and XWarpPointer for absolute motion. Keys are read from the server's own keyboard mapping: a code the layout cannot type, or one that needs a shift the plan did not press, is refused, not guessed (§17.2). Text is typed as keystrokes, ASCII only; characters outside the layout still wait for paste or a remap, which the X11 Desktop Probe owns (§21.2).
- **What an action holds is put back**: the backend tracks buttons, keys and the pointer's home, and restore releases exactly what the ledger says (§9.12).
- Tested against Xvfb, a real X server with a virtual framebuffer, in three tests: a capture shows a mapped window in its colour at its coordinates; injected input lands where it was sent, in window and root coordinates; a held button is released and the pointer goes home. Xvfb is installed in CI, so the suite runs on every change.
- Deliberately not here yet: SHM capture, per-window capture and the overlay, the X11 semantic probe, clipboard paste, key remapping, and XI2 raw-event identity. Each is a case of the X11 Desktop Probe, and each enters only when the probe has confirmed it.

### v0.2.4 (2026-12-16)

v0.2.4 is what a real endpoint taught the HTTP adapter. One run of the example against DashScope (`qwen3-vl-plus`) took a task from start to the user's agreement, on the default config, and got there by two corrections the local stand-in could never prompt.

- **§6.2, §12.8, the adapter's honesty about frames.** The adapter declared every proposal's basis as the frame it had shown, and claimed `supports_frame_reference`. A chat model can do neither: it is shown a frame, and says what it would do. Against a fast stand-in the declaration held; against an endpoint whose answers take seconds, the declared frame was gone from the core's recent frames and every proposal was refused, with nothing the model could do about it. The adapter now reports that it cannot reference frames, leaves the basis to the gateway, and each of its proposals is bound as an inference on the newest frame the adapter was shown, as §5.6 prescribes. The pre-dispatch keyframe re-verification carries the check.
- **§5.6, an open point: capability-derived basis ages.** With the inference in place, a binding's age races the mailboxes: one proposal was refused at 496 ms against a 400 ms limit, told so, and its successor went through. One constant for every model is the wrong shape; the limit should come from the model's measured round trip. Queued for P2.

### v0.2.3 (2026-12-16)

v0.2.3 closes the open point of v0.2.2: the model says the task is done, and the user can now say whether they agree. Three defects that running the loop exposed are fixed with it.

- **§5.7, §8.4, the completion confirmation.** Under the default policy a `Done` is not evidence and not a decision: the core turns it into an `Approval` for the `Done` action, with the model's own summary, and no expiry. Nothing is held while it waits, and the model is asked for nothing else. Allow ends the action `Succeeded` with a third kind of evidence, `UserConfirmed`, and the task `Completed`. Deny ends it `Rejected`, the task stays open, and the model is told that the user does not agree. Stop cancels it like any question. Where `accept_model_claimed_success` is set, the claim ends the task as before.
- **§7.6, the clock of a waiting action.** An action in `AwaitingApproval` was expired by its own clock, two seconds by default, while the question about it is valid for thirty. A question was therefore unanswerable in practice: the action was gone long before the user got to it, and an answer that did arrive in time had nothing left to allow. The action's clock now starts when the user has answered. An approval that nobody answers still expires on its own clock, and the action with it.
- **§5.7, the "before" of a check.** When the frame an action was bound to was no longer held, the core took the newest frame up to the instant the OS calls began. On the after-dispatch capture that is the action's own frame, taken in the same instant, and it already shows the effect: a click that worked was ended `Failed`. A "before" is now strictly before the OS calls began; without one, the action is `Observed`.
- **§7.6, §7.7, a refused permit ends the action.** The executor's last read refuses a permit that has expired, and the core tried to record that as `Expired`, a step the table does not have from `Dispatching`. The step was refused and nothing else happened: the action stayed in `Dispatching` with nothing in flight, the task waited for good, and a later recovery would have called it `Unknown`. Every refusal before L2 now ends the action as `Cancelled`, as the table says, with the reason in the failure code. The gate tests found it on a slow runner, where a permit's audit record outlived the permit.
- **§18.5, the clock waits for the disk.** The same runner showed that a test's wait could spend a permit's life while its audit record was being written: the clock in the tests is paused, the disk is not. A wait now leaves the clock alone while a write is with storage, and a test holds the harness to it.
- **§12.8, what a model is told about a decision.** The gateway reports the user's decision on an action to the adapter (`Feedback::Decision`), apart from what became of the action. A model whose claim was refused is told to look at the screen again and keep going, not to say the same thing again; one that was refused an action, or whose question went unanswered, is told which of the two it was.
- **§13.3, the completion view.** The approval view has a second form for the completion confirmation, without a countdown.

### v0.2.2 (2026-12-16)

v0.2.2 closes a gap that the gateway made visible: the scripted model typed into the test application, and the core could only class that as `Unknown`.

- **§12.7, the focused control.** The semantic probe answers about what has keyboard focus as well as about a point. §7.9 required secure-input fields to be refused on semantic evidence, but gave `Type` no way to obtain any: no point belongs to typed text. So every `Type` was `Unknown`, and outside a sandbox that means refused. The core now asks the probe what has focus on the basis frame's window, and classes the text from that.
- **§7.4, §7.7, the focus precondition.** `expected_focus_id` is bound for `Type` and `Key`, from the same frame the evidence came from, and checked against the newest frame before a permit is issued. Text that would no longer land where it was classed is refused with `PreconditionFailed`.
- **§7.5, the table.** The `Type` row says where its evidence comes from. The model still cannot name a target for its text.
- **§5.4, §5.5, the frame scheduler.** A scheduler sits in front of the bounded mailbox and decides what the model is shown. A frame is a keyframe when it was captured as one, or when the window, the focus or the screen configuration is not what the model was last shown; the first frame after a start or a reconnect is one. Keyframes are never held to a frame rate. Ordinary periodic frames are held to `max_model_fps`, which is itself bounded by the model's `max_video_fps`; a frame captured because something happened carries news and is not throttled. What is held back is counted as `frames_skipped`. The frame is still a frame to the core: an action waiting on a `BeforeActionDispatch` capture is not held back with it.
- **§5.6, frame age, enforced.** An ordinary frame older than `max_frame_age_ms` is not sent, at the handover from the core and once more at the gateway, which is the last moment before the model. A late keyframe is sent, flagged as delayed, raises `keyframe_delayed` and is counted. The age of every frame sent is a metric, `frame_age_at_send`.
- **§6, the gateway's order.** The gateway reads what the model says before it shows it anything more, so a proposal never waits behind a frame. A model slow to take frames would otherwise make its own words late.
- **§12.1, §12.2, the sockets.** They exist, and the loop runs over them: one Unix socket per role in a directory only the same user may enter, each for its owner alone. The kernel names the peer at accept; the role is the socket's. A connection begins with a `Hello` for that role in this protocol version. A peer that sends what its role may not, or a frame the protocol does not allow, is closed, and the core's record holds `protocol_violation: <role>: …`. When the core stops, however it stops, each connection delivers what the core said last and closes, and the socket files go with it.
- **§12.3, `ResumeTask` and `EventBatch` in the table.** Both were in the envelope and not in the whitelist. `ResumeTask` is the user's to send. An `EventBatch` goes to the UI, and to a model for its own feedback only (§6.1).
- **§12.3, the expected effect on the wire.** `ProposedAction` carries `expected_effect`, the `ExpectedEffect` of §7. Without it a model on a socket could only ever be `Observed`, because what counts as success is the model's own declaration.
- **§12.3, the approval question.** `ApprovalRequest.target` says where the action will go: a point or an element, the window, and the control that must have focus for text and keys. `prior_side_effects` says whether the task already changed something, which is what a user needs to know to decide.
- **§3, the live event stream, a fix.** A dispatch writes what was not yet persisted next to its permit (§11.3), and when storage acknowledged that transaction those events were published a second time. A subscriber saw part of the timeline twice. The stream is the log as it happens, each event once; a test holds the two side by side.
- **§12.8, a second adapter.** A model behind any OpenAI-compatible chat API (`skydive-model-http`). One suggestion is one request: the task, what became of the suggestions before it, and the newest frame as a JPEG with no side longer than 1280 pixels. The answer is read strictly into one `ProposedAction` in an agreed JSON shape, with coordinates as thousandths of the frame; anything else is dropped, costs time, and three such answers in a row make the model unreachable. The model is asked only when it is its turn, and always on a frame captured after the core was done with its last suggestion. Its capability report says what it is: screenshots on request rather than a stream, and a look at most twice a second.
- **§6.1, what a model is told when a task continues.** A resume starts a new task record (§8.3). The gateway is told which task a task continues, so that what happened before a stop is still what the model knows when it goes on.
- **§12.3, the task on a socket.** A model on a socket is told the task it is given: `task_created` is part of its batches.
- **§5.7, an open point.** Under the default policy the model's `Done` ends the action as `Observed` and leaves the task open. The adapter then stops asking: asked, it would say the same, and the next word is the user's. The design has no way yet for the user to say "agreed, it is done" other than Stop; the UI that shows the claim and takes that word is P2 work. (Closed in v0.2.3: the completion confirmation.)

### v0.2.1 (2026-12-16)

v0.2.1 is the first revision made against running code rather than a review. The P0 core is implemented in `crates/`, with the eight gate tests of §18.2 and the property tests of §18.3, and writing it showed where the document said less than the code has to guarantee.

- **§7.6, lifecycle.** The table and the diagram were missing edges the core needs. Stop, take-over and a new generation reach an action in any undispatched state, not only `Ready`. A permit the executor's final checks refuse ends as `Cancelled`, not `Unknown`. An audit record that cannot be made durable fails the action from `Ready` (I8), and the re-verification of an inferred basis rejects from `Ready`.
- **§7.6, withdrawn permits.** When storage refuses the pre-dispatch transaction, the permit's events stay in the log, followed by the failure. Withdrawing them would leave a hole in the sequence that replay cannot tell from lost events.
- **§8, parked tasks.** `PausedByUser` and `BlockedBySafety` are parked: nothing but an explicit resume or a new task moves a task out of them. Risk `Unknown` outside a controlled window parks the task and closes the gate until the user has looked.
- **§5, paused sessions.** Nothing of the screen reaches the model while the session is paused by the user or stopped by the core.
- **§5, bounded handover.** Frames reach the model through a bounded mailbox: at most a few ordinary frames, newest first, and one keyframe that no ordinary frame displaces. What does not fit is dropped and counted.
- **§11.5, holes.** Recovery reports holes in the event sequence as gaps with the cause `missing_events`, and a session that starts on a gapped log knows that its log is incomplete.
- **§11.3, one handover.** A dispatch transaction is handed to storage exactly once, and a session that stops waits for storage to answer everything it was asked.

### v0.2.0 (2026-12-16)

v0.2.0 is the English edition and the result of a three-way review of v0.1.0: an independent review, a second review responding to it, and an adjudication of the two. Where the reviewers disagreed, the decision and its reasons are recorded as an ADR.

| Section | Change | Why |
|---|---|---|
| §0.1 | Defined what "Skydive-like" means, with sources | v0.1 used the term without defining the reference |
| §1.4, §7.2, §7.10, ADR-018 | Added the `Key` action | Editor and browser tasks need Enter, Tab and shortcuts |
| §2 | I3 gained a basis provenance; I8 now covers every real side-effect action; I11 to I13 are new | v0.1's I8 covered only high-risk actions, which the first release forbids anyway |
| §3.3–3.4 | Minimal threat model with an explicit out-of-scope statement | Several guarantees silently depended on it |
| §3.5, §5.1, §11.2 | `CLOCK_BOOTTIME` and `boot_id` | Monotonic values are not comparable across boots |
| §4.1 | Commit order between in-memory state and the log | v0.1 left it undefined |
| §4.4 | Three linearization points | v0.1 had three definitions of entering `Dispatching` |
| §4.5 | Storage events are never dropped; a telemetry row was added | "Read-only events may degrade" contradicted the log being the source of truth |
| §4.6, §11.6 | Startup restores input state; shutdown persists `SessionStopped` | v0.1 recovered records only |
| §5.2 | Echo cancellation required for speaker playback; per-block events moved to telemetry | |
| §5.6 | `ActionBasisSource` with three values | v0.1 required a basis frame but did not say where it comes from |
| §5.7, §9.11 | Typed `SuccessEvidence`; the `Observed` state; a minimal post-condition table | v0.1 let a model validate its own action without recording it as a claim |
| §6.1, §6.4, §9.7 | The epoch is a property of the connection | A payload cannot be trusted for it |
| §7.1, §9.6–9.8 | `ProposedAction`, `ConnectionIdentity`, `ActionContext` and `Action` are separate types | v0.1 let the untrusted proposal carry core-only fields |
| §7.3 | `ProposalTarget` versus `Target`; `NormCoord` validation | |
| §7.5, §12.7 | `RiskLevel::Unknown`, the semantic probe, the controlled-window rule | v0.1 required independent classification without giving it an information source |
| §7.6 | Complete transition table; added `Validated → Rejected`, `Validated → Expired`, `Ready → Expired`, `Dispatched → EffectUnknown`; removed "Queued" | v0.1's diagram lacked edges its own text relied on and named a state that did not exist |
| §7.7–7.8 | Ledger check; the point of no return between sub-operations | |
| §7.9 | The core splits text into chunk actions | v0.1 required chunk-level cancellation together with a single one-shot permit |
| §8.1, §9.3 | One task has one generation | v0.1 left "the user modifies the goal" ambiguous |
| §9.12, §12.6 | The input-state ledger | |
| §10.2, §10.7, §11.2 | Authoritative events versus telemetry; `log_gaps` | v0.1 put every audio block into the log and allowed silent drops |
| §10.5, §11.2 | Rejected proposals are recorded with a bounded payload | Replay could not reproduce a rejection |
| §11.3 | `synchronous=FULL` for the pre-dispatch transaction, with the reasoning | |
| §11.5 | One recovery table; `AwaitingApproval` recovers as `Expired` | v0.1's text and diagram disagreed |
| §12.1–12.3 | One socket per role, `SO_PEERCRED`, a message whitelist | v0.1 shared one envelope between approvals and model output |
| §12.4 | `frame_id` in the media header | |
| §13.2, §17.1, Appendix E | Promises reworded as phase gates | A goal must not be misread as a current capability |
| §15.4 | A budget worksheet replaces unsourced numbers; the capture-mode note | Estimates are hypotheses until measured |
| §16.1 | Rows for the probe, a log gap and an unclean shutdown | |
| §18.2 | Eight P0 gate tests | |
| §18.4–18.5 | Contract tests for the probe, the whitelist and restore; mid-action crash cases | |
| §19.1, §19.3 | Three success columns; ablation predictions and falsification criteria | |
| §21 | Phase gates and the three probes | |
| §22 | ADR-001, ADR-003 and ADR-009 expanded; ADR-013 to ADR-019 added | |
| Throughout | Scroll units are notches; `max_model_fps` is bounded by capability | |

### v0.1.0 (2026-12-16)

Original proposal, in Chinese, archived unchanged as [`design.zh-CN.md`](design.zh-CN.md).

## Appendix E: Guarantees by phase

This table is the authority for the question "does the system guarantee X yet?". A guarantee that is not listed for the current phase is a goal, not a property.

| Guarantee | Holds from | Verified by |
|---|---|---|
| Model output cannot reach the OS without a permit | P0 | §18.2 tests 1 and 2; IPC contract tests |
| Late output from an old model epoch is rejected | P0 | §18.2 test 2 |
| A crash in dispatch leads to `Unknown`, with no retry | P0 | §18.2 test 3 |
| Storage failure issues no permit | P0 on the virtual path, P1 on the real one | §18.2 test 6; P1 fault injection |
| `Unknown` risk fails closed outside controlled windows | P0 | §18.2 test 7 |
| The desktop's input state is restored after a crash or a stop | P0 on the virtual desktop, P1 on a real display | §18.2 test 8; X11 Desktop Probe cases 3 and 4; the P1 crash test |
| Every queue is bounded | P0 | §18.2 test 4; property tests |
| The authoritative log never loses events silently | P0 | property tests with `StorageFailure`; §10.7 |
| Deterministic replay | P0 | §18.2 test 5 |
| The role whitelist is enforced by the protocol layer | P0 | IPC contract tests |
| The core has no desktop input path that bypasses the executor | P0 | code boundary; `DesktopBackend` is the only input interface |
| Peer identity and per-role socket permissions | P1 | X11 Desktop Probe case 8; P1 gate |
| The audit record is durable before dispatch | P1 | P1 gate; storage fault injection |
| User input and agent input are distinguished | P1 | X11 Desktop Probe case 1 |
| The overlay does not appear in captured frames | P1 | X11 Desktop Probe case 5 |
| The model server has no desktop access | P1 | X11 Desktop Probe case 8 |
| Focus and screen-configuration checks are live | P1 | P1 gate |
| Unicode text input through paste mode | P1 | X11 Desktop Probe case 6 |
| Key remapping, if ever enabled | after P1 | X11 Desktop Probe case 6 |
| Media keeps flowing during actions, and slow media never blocks Stop | P2 | P2 gate |
| Machine-verified and model-claimed success are reported separately | P2 | benchmark reports |
| Reference hardware and absolute latency targets are fixed | P2 | §15.4 |
| Ablation results come with predictions written in advance | P2 | §19.3 |

---

End of document.

# Architecture, data model and detailed design

> **Status:** the English edition (v0.2.0) is being published and will replace this page.
>
> Available right now: the [original design, v0.1.0 (Chinese)](design.zh-CN.md), archived exactly as reviewed.

---

This document will cover:

- goals, invariants and the process/thread model;
- continuous media, the model gateway, the action engine, interruption and approvals;
- the logical data model, event sourcing and the SQLite physical model;
- IPC, UI, replay, performance, reliability and security;
- tests, benchmarks, configuration, the phased roadmap with phase gates, and the architecture decision records.

See the [README](../../README.md) for the summary.

# Skydive

实时桌面 Agent 的运行时底座。音频、视频和用户指令持续进入统一时间线；模型只有动作建议权，所有真实桌面输入都经 Rust Core 校验、调度和审计。

- 设计稿：[`docs/architecture/01-skydive-like-agent.md`](docs/architecture/01-skydive-like-agent.md)（v0.1.0，状态 Proposed；评审基线标签 `design-v0.1.0`）
- 状态：设计评审中，尚未进入编码。首发平台 Linux X11。

技术边界：Rust Core · TypeScript 桌面 UI · Python/C++/CUDA Model Server。

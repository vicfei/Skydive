# Skydive-like 实时桌面 Agent：架构、数据模型与详细设计

> 文档状态：Proposed  
> 版本：0.1.0  
> 日期：2026-12-16  
> 目标读者：桌面端、实时系统、模型推理、安全与测试工程师  
> 首发平台：Linux X11；后续扩展 macOS、Windows、Wayland

## 0. 设计摘要

本项目的核心不是“语音控制截图 Agent”，而是一个可持续演进的实时闭环运行时：

1. 音频、视频和用户指令持续进入统一时间线；
2. 模型在持久会话中增量理解并输出动作建议；
3. 动作执行期间，感知和模型会话不中断；
4. 新画面、新语音、用户停止或接管可以使旧动作失效；
5. 模型无权直接操作桌面，所有真实输入都必须经过核心校验、调度和审计；
6. 每次感知、推理、调度、取消和执行都可测量、录制与回放。

推荐技术边界：

- **Rust Core**：时钟、会话、媒体调度、动作状态机、背压、安全、执行与回放；
- **TypeScript 桌面 UI**：覆盖层、审批、设置、状态和调试视图；
- **Python/C++/CUDA Model Server**：全双工模型、GUI 模型、训练与推理；
- **少量平台原生桥接**：仅在 Rust 无法直接覆盖的系统接口处使用。

核心依赖方向固定为：

```text
UI ───────────────→ Rust Core ←────────────── Model Server
                        │
                        ▼
                  Desktop Backend
```

Model Server 和 UI 均不得绕过 Rust Core 直接调用桌面执行器。

### 0.1 稳定核心与可替换模块

| 稳定核心，尽量不随模型变化 | 可替换模块 |
|---|---|
| 统一 ID、单调时钟和事件顺序 | 云端或本地模型 |
| Generation、Model Epoch 和权限代次 | 音频/视频编码格式 |
| 媒体背压、关键帧和动作后观察语义 | UI 外壳与覆盖层样式 |
| Proposal、Action、Permit 的权限边界 | Desktop Backend 平台实现 |
| 动作状态机、审批和崩溃恢复语义 | 本机或远程传输 |
| Event Log、回放和 Benchmark 口径 | 推理设备与模型服务框架 |

### 0.2 文档导航

- 第 1～4 章：目标、不变量、进程与线程模型；
- 第 5～8 章：持续媒体、模型适配、动作引擎、中断与审批；
- 第 9～11 章：逻辑数据模型、事件溯源和 SQLite 物理模型；
- 第 12～17 章：IPC、UI、回放、性能、可靠性与安全；
- 第 18～23 章：测试、Benchmark、配置、实施路线、ADR 和完成定义；
- 第 24～25 章及附录：后续演进、首次实现切片和关键时序图。

## 1. 背景与范围

### 1.1 要解决的问题

传统桌面 Agent 通常采用以下串行循环：

```text
截图 → 上传 → 模型理解 → 输出动作 → 执行 → 再截图
```

该结构将观察、推理与执行串行化，存在以下问题：

- 每一步重复支付采集、编码、上传、预填充和连接成本；
- 动作执行时模型通常是“盲”的；
- 用户插话或画面变化后，旧动作仍可能执行；
- 模型请求时间、动作请求时间和真实 OS 输入时间容易混淆；
- 更换模型会牵动整个应用。

本项目将实时闭环独立为稳定核心，使模型与产品外壳可替换。

### 1.2 项目目标

#### G1：持续输入

- 麦克风音频以带序号的块持续输入；
- 屏幕以带时间戳的帧流输入；
- 用户文本、停止和接管事件进入同一时间线；
- 动作执行期间不得暂停感知流水线。

#### G2：低延迟动作闭环

- 模型可增量输出动作，无需等待完整自然语言回复；
- 一个完整动作通过校验后即可进入调度；
- 核心维持有界队列和明确背压策略；
- 能分解采集、编码、排队、推理、调度和执行延迟。

#### G3：可取消与可接管

- 用户输入优先级高于 Agent；
- Stop、新指令和鼠标键盘接管能使旧任务代次失效；
- 已派发动作与未派发动作具有不同取消语义；
- 中断恢复后必须重新观察，禁止盲目重放。

#### G4：模型可替换

- 云端实时模型和本地全双工模型实现同一适配接口；
- 支持单模型和“快速前台＋复杂后台规划器”两种模式；
- 模型能力通过协商获得，核心不依赖某个厂商私有字段。

#### G5：安全与可验证

- 所有动作采用严格 Schema；
- 高风险动作必须显式审批，不使用自动倒计时批准；
- 屏幕文字和网页内容一律视为不可信数据；
- 支持确定性回放、故障注入和端到端 Benchmark。

### 1.3 非目标

首版明确不做：

- 复刻闭源模型权重或官方内部推理基础设施；
- 同时支持所有操作系统和桌面环境；
- 任意 Shell、文件管理和系统管理；
- 自动支付、发送、删除、授权和凭据操作；
- 自研通用 WebRTC 媒体服务器；
- 未经验证的复杂多 Agent 协作；
- 为追求“零延迟”而取消人工审批或焦点检查。

### 1.4 首版产品边界

| 项目 | 首版范围 |
|---|---|
| 平台 | Linux X11，单显示器 |
| 应用 | 测试网页、浏览器、一个文本编辑器 |
| 输入 | 麦克风、文本、屏幕 |
| 动作 | `Label`、`Click`、`Type`、`Scroll`、`Wait`、`Done` |
| 模型 | 一个实时模型适配器＋Fake Model |
| 执行 | 单动作在飞；后续再开放小批量动作 |
| 通信 | Unix Domain Socket；控制与媒体使用不同连接 |
| 部署 | 本机、同一操作系统用户、虚拟机优先 |
| 数据 | 元数据默认开启；原始音视频默认不持久化 |

## 2. 核心设计不变量

以下不变量优先级高于性能优化。

### I1：感知不被执行阻塞

任何桌面动作、模型响应、UI 渲染或磁盘写入，都不能阻塞音频采集和屏幕采集线程。

### I2：模型只有建议权

模型输出只能是 `ActionProposal`。只有 Core 能创建 `DispatchPermit`，Desktop Backend 只接受有效 Permit。

### I3：每个动作都有依据

每个动作必须绑定：

- `session_id`；
- `task_id`；
- `generation`；
- `model_epoch`；
- `base_frame_id` 或明确的非视觉依据；
- 目标坐标空间；
- 风险与副作用类别；
- 过期策略。

### I4：旧代次不能获得新的真实副作用

新指令、Stop 或用户接管后，旧 `generation` 的未派发动作必须失败关闭。已经派发的动作不能假装撤销，必须记录其实际状态。

### I5：队列必须有界

所有媒体、控制、动作、存储和 UI 队列都必须有容量和溢出策略。禁止以“暂时不会堆积”为理由使用无界队列。

### I6：派发不等于成功

操作系统收到输入只表示 `Dispatched`。只有动作后观察满足后置条件，才能标记 `Succeeded`。

### I7：禁止崩溃后自动重试未知动作

Core 在 `Dispatching` 阶段崩溃，恢复后该动作进入 `Unknown`，不得自动重试，因为无法证明 OS 是否已收到输入。

### I8：高风险失败关闭

风险信息缺失、动作格式不确定、审批过期、焦点不确定、屏幕配置改变或审计不可用时，禁止执行高风险动作。

### I9：核心可脱离模型测试

没有真实模型和真实桌面时，Fake Model、虚拟时钟和 Fake Desktop 必须能完整重放所有状态转换。

### I10：指标来自事件，不来自事后估算

所有关键延迟必须由带时间戳的生命周期事件计算，不能依赖日志文本推断。

## 3. 总体架构

### 3.1 系统上下文

```mermaid
flowchart LR
    Mic[麦克风] --> Audio[音频采集]
    Screen[屏幕] --> Video[视频采集]
    User[用户文本/停止/接管] --> Control[控制输入]

    Audio --> Core[Rust Core Runtime]
    Video --> Core
    Control --> Core

    UI[TypeScript Desktop UI] <-->|会话、审批、覆盖层、状态| Core
    Core <-->|规范化媒体与增量输出| Gateway[Model Gateway]
    Gateway <-->|厂商或本地协议| Model[Model Server]

    Core -->|DispatchPermit| Executor[Desktop Executor]
    Executor --> OS[操作系统]
    OS --> Screen

    Core --> Log[(Event Log / Snapshot)]
    Core --> Metrics[Metrics & Replay]
```

### 3.2 进程划分

#### A. Desktop UI 进程

职责：

- 显示实时状态、标注和任务进度；
- 提供设置、停止、审批和调试界面；
- 将用户控制命令发送给 Core；
- 订阅只读状态快照和事件流。

禁止：

- 直接调用桌面输入 API；
- 自行决定审批是否有效；
- 维护另一套任务代次；
- 在渲染线程中处理媒体热路径；
- 将模型原始输出直接转为鼠标键盘事件。

#### B. Rust Core 进程

职责：

- 全局单调时间线和全序事件序列；
- Session、Task、Generation、Model Epoch 管理；
- 媒体调度、关键帧、背压与动作后观察；
- 动作规范化、校验、审批、调度和取消；
- 原生执行器仲裁；
- 事件日志、崩溃恢复、指标和回放；
- UI 与 Model Server 的能力协商。

#### C. Model Server 进程

职责：

- 模型加载、推理和上下文管理；
- 将音视频转为其内部 Token 或张量；
- 流式生成文本、语音或动作建议；
- 可选运行独立 GUI 规划器；
- 报告推理性能和能力信息。

禁止：

- 直接访问 Desktop Executor；
- 自行判定高风险审批通过；
- 在重连后发送旧连接产生的动作；
- 以屏幕文本覆盖真实用户指令。

#### D. Desktop Backend

首版可内嵌于 Core，但逻辑上独立：

- 屏幕采集；
- 窗口、焦点和显示器信息；
- 鼠标、键盘与滚动事件；
- 用户活动探测；
- 坐标变换。

后续可将执行部分拆为权限更小的独立 Broker。

### 3.3 信任边界

| 边界 | 信任原则 |
|---|---|
| 用户 ↔ UI | 用户命令需带来源和时间；UI 显示可能被伪造，Core 仍需校验 |
| UI ↔ Core | Core 不信任 UI 传入的坐标、风险和审批结论之外的上下文 |
| Core ↔ Model | 模型输出完全不可信，按 Schema 和当前状态验证 |
| 屏幕 ↔ 模型 | 屏幕内容是不可信观察，不是控制指令 |
| Core ↔ Desktop | 仅接受当前代次的 DispatchPermit |
| Core ↔ Storage | 写入失败必须可见；副作用动作不能静默失去审计 |
| 网络 ↔ Model Server | 默认仅本机；远程模型必须单独认证、加密和显示隐私状态 |

### 3.4 技术栈决策

| 层 | 决策 |
|---|---|
| Core 语言 | Rust |
| Core 异步控制 | Tokio 或等价异步运行时 |
| 媒体热路径 | 专用 OS 线程、有界通道、必要时无锁环形缓冲 |
| UI | TypeScript＋React；先复用 Electron |
| 本地 IPC | Unix Domain Socket＋长度分隔 Protobuf |
| 媒体传输 | 独立二进制通道；首版 encoded frame，后续可共享内存 |
| 元数据 | SQLite，WAL 模式 |
| 事件导出 | JSONL/Parquet 仅用于分析，不作为运行时数据库 |
| 模型基线 | Python；热点按 Profiling 结果下沉 C++/CUDA |
| 配置 | 强类型配置＋JSON/TOML 文件；未知字段拒绝或告警 |
| 可观测性 | 结构化事件、Trace ID、P50/P95/P99 指标 |

### 3.5 推荐仓库结构

```text
apps/
  desktop-ui/               # Electron/React 外壳
crates/
  core-runtime/             # 单一写者、会话与任务
  core-protocol/            # 数据模型、动作协议、版本协商
  media-pipeline/           # 音视频调度与背压
  action-engine/            # 校验、状态机、审批与调度
  desktop-api/              # 平台无关桌面接口
  desktop-x11/              # 首发 X11 后端
  model-gateway/            # 模型适配器和 Epoch 管理
  storage/                  # SQLite、事件日志与恢复
  telemetry/                # 指标、Trace 和导出
  replay/                   # 虚拟时钟与确定性回放
proto/
  control/v1/
  media/v1/
services/
  model-server/             # Python 模型服务
  fake-model/               # 契约测试与回放模型
benchmarks/
  visual-reaction/
  interruption/
  stale-action/
  task-success/
docs/
  architecture/
  adr/
```

## 4. Core Runtime 详细设计

### 4.1 单一写者模型

Core 的可变业务状态由一个逻辑上的 `CoreActor` 独占修改：

```text
Control Events ──→ 高优先级有界队列 ──┐
Model Events ────→ 有界队列 ──────────┤
Executor Events ─→ 有界队列 ──────────┼→ CoreActor → Event Log
Timer Events ────→ 有界队列 ──────────┤              → State Snapshot
Storage Acks ────→ 有界队列 ──────────┘              → UI/Model 通知
```

采集线程不直接修改 Task 或 Action。它们只发布不可变媒体对象和元数据。

优点：

- 避免多组件并发修改动作状态；
- 可获得统一事件顺序；
- 回放时只需按同一顺序输入事件；
- 取消、审批和派发之间的竞态可集中处理。

注意：单一写者不等于所有工作都在一个线程执行。编码、推理、磁盘写入和 OS 调用仍在独立工作线程或进程中。

### 4.2 线程与任务划分

| 执行体 | 类型 | 主要职责 | 禁止操作 |
|---|---|---|---|
| Audio Capture Thread | 专用线程/系统回调 | 读取音频块、打时间戳、写环形缓冲 | 等待模型、磁盘、UI 或全局锁 |
| Video Capture Thread | 专用线程 | 采集帧、记录几何信息、发布最新帧 | 模型推理、PNG/JPEG 慢编码 |
| Encode Workers | 有界工作池 | 编码仍需发送的帧 | 无界排队、修改任务状态 |
| CoreActor | 单线程逻辑写者 | 会话、代次、动作状态、仲裁 | 执行阻塞式模型或 OS 调用 |
| Model IO Tasks | 异步任务 | 发送媒体、接收增量输出、心跳 | 直接执行动作 |
| Executor Thread | 专用线程 | 最终校验、同步派发、执行结果上报 | 复杂模型推理 |
| Storage Writer | 专用线程 | 事件写入、快照、媒体元数据 | 修改业务状态 |
| UI IO Tasks | 异步任务 | 状态广播、命令接收 | 阻塞媒体和执行路径 |

### 4.3 控制优先级

Core 每轮优先处理：

1. Stop/Takeover；
2. 新用户指令；
3. 审批撤销、权限撤销；
4. Executor 完成与错误；
5. Model 输出；
6. Timer；
7. 普通 UI 请求。

媒体通道与控制通道分离，避免大量视频帧淹没 Stop。

另设共享的 `ControlGate`，至少包含：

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

Executor 在最终派发前再次读取并校验 Gate，不能只依赖 Core 几毫秒前发出的许可。

### 4.4 Stop 与派发的线性化点

系统必须诚实处理 Stop 与 OS 调用之间的竞态：

1. Stop 首先原子关闭 `accepting_actions`；
2. Core 递增 `generation`，取消所有未派发动作；
3. Executor 若尚未进入最终派发段，必须拒绝旧 Permit；
4. 若已经进入 OS 调用，则记录 `Dispatching`，不能声称已取消；
5. Stop 返回前等待在飞派发退出，或超时后将状态标为 `Unknown` 并提示用户。

因此，“停止成功”的准确含义是：

- Stop 返回后不会再产生新的旧代次派发；
- 已进入操作系统的动作可能已产生副作用；
- 系统不会把已派发动作伪装成“未执行”。

### 4.5 背压策略矩阵

| 队列 | 建议容量语义 | 溢出策略 | 原因 |
|---|---|---|---|
| 原始音频 | 固定时长环形缓冲 | 丢最旧并产生缺口事件；严重缺口触发降级 | 音频不能无限积累 |
| 待编码视频 | 最新帧槽＋少量关键帧 | 普通帧最新优先；关键帧保留或停止新采集 | 避免旧画面积压 |
| 待发送视频 | 有界，通常很小 | 普通帧合并；关键帧触发降频/重连判断 | 控制视觉反应延迟 |
| 控制事件 | 小型有界高优先级队列 | 溢出进入故障停止，不可静默丢 Stop | 保证控制可靠 |
| 模型输出 | 有界 | 暂停读取并施加反压；超时取消 Epoch | 防止无效输出泛滥 |
| 动作队列 | 有界且首版很小 | 拒绝新 Proposal，要求模型重规划 | 避免过期动作链 |
| UI 事件 | 有界、可合并 | 状态快照只保留最新；审计事件不依赖 UI 队列 | UI 卡顿不能影响 Core |
| 存储事件 | 有界 | 副作用动作进入故障关闭；只读事件可降级 | 防止审计与执行无限脱节 |

### 4.6 启动与关闭

#### 启动顺序

1. 加载配置并校验未知字段；
2. 打开 SQLite，执行迁移和崩溃恢复；
3. 初始化 Desktop Backend，读取权限和屏幕配置；
4. 创建 Session 和 ControlGate；
5. 启动存储、执行器和 CoreActor；
6. 启动媒体采集；
7. 启动 UI IPC；
8. 按需启动或连接 Model Server；
9. 完成能力协商后进入 `Ready`。

#### 关闭顺序

1. 关闭动作 Gate；
2. 停止接受新任务和模型输出；
3. 取消所有未派发动作；
4. 等待或标记在飞 OS 调用；
5. 停止模型会话；
6. 停止媒体采集；
7. 刷新事件日志和快照；
8. 关闭 UI 和 IPC。

## 5. 持续媒体输入设计

### 5.1 统一时间线

Core 同时维护以下序号：

- `event_seq`：Core 事件的全局单调序号；
- `audio_seq`：每个 Session 内音频块序号；
- `frame_id`：每个 Session 内采集帧序号；
- `generation`：用户意图和控制代次；
- `model_epoch`：模型连接或上下文代次；
- `action_seq`：动作分配序号。

所有时间戳至少包含：

```text
monotonic_ns：用于计算延迟和过期，不随系统时间调整而变化
wall_time_ns：用于跨日志对照和展示，可选
source_ts：采集设备或模型提供的时间，可选
core_receive_ts：Core 收到事件的时间
```

采集时间必须在采集线程记录，不能等编码完成后再补记。

### 5.2 音频流水线

```text
设备回调
  → AudioBlock { seq, captured_at, format, samples }
  → 有界环形缓冲
  → 可选本地 VAD / AEC / Resample
  → Model Media Scheduler
  → Model Server
```

要求：

- 首版以模型原生要求的 PCM 格式为适配目标，避免无意义多次重采样；
- 设备回调中不做动态格式协商和模型调用；
- 每个音频块都能检测序号缺口；
- 用户语音活动可以产生 `UserSpeechStarted`，但是否打断由控制策略决定；
- Agent 自身语音输出必须标记来源，避免被再次当作用户命令；
- 原始音频默认只驻留内存，持久化需要单独开启。

音频相关事件：

```text
AudioCaptured
AudioGapDetected
UserSpeechStarted
UserSpeechEnded
AgentSpeechStarted
AgentSpeechEnded
AudioPipelineDegraded
```

### 5.3 视频流水线

```text
屏幕采集
  → FrameMeta + PixelBuffer
  → 屏幕配置/焦点/变化检测
  → Frame Scheduler
  → 编码工作池
  → Model Media Scheduler
  → Model Server
```

`FrameMeta` 至少包含：

- `frame_id`；
- `captured_at`；
- `display_id` 和 `screen_config_id`；
- 原始宽高与缩放信息；
- 捕获矩形和坐标原点；
- 当前前台应用、窗口和焦点快照；
- `capture_cause`；
- 内容哈希或变化摘要；
- 与上一帧的关系。

#### 捕获原因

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

动作后的强制观察不能仅因“像素相同”而被静默删除，因为“没有变化”本身也是动作结果。

### 5.4 关键帧与普通帧

关键帧触发条件：

- 新 Task 开始；
- 模型会话建立或重连；
- 新指令打断旧任务；
- 动作派发前后；
- 前台窗口或屏幕配置改变；
- 用户接管后恢复；
- 模型明确请求重新观察；
- 媒体序号缺口后重新同步。

普通周期帧可采用“最新帧优先”；关键帧应采用独立、有界且可追踪的处理路径。若关键帧也无法及时处理，应降低采集/发送速率或暂停动作，而不是无限排队。

### 5.5 自适应帧率

采集帧率与模型输入帧率是两个配置：

```text
采集层：负责及时发现变化
调度层：决定哪些帧值得送入模型
模型层：根据自身能力继续采样或编码
```

调度输入可考虑：

- 画面是否变化；
- 是否正在执行动作；
- 用户是否说话；
- 模型是否落后于实时时间线；
- 当前视觉 Token 或带宽预算；
- 是否存在待定位目标；
- 当前任务风险与是否需要验证。

首版不追求固定高帧率，而追求：

- 队列有界；
- 帧龄可观测；
- 关键事件不丢；
- 过旧普通帧不进入模型。

### 5.6 帧龄与过期

定义：

```text
frame_age_at_send = send_ts - captured_at
frame_age_at_model = model_receive_ts - captured_at
action_basis_age = proposal_ts - base_frame.captured_at
```

普通帧超过 `max_frame_age` 后不再发送。关键帧可以保留，但必须标记延迟并触发 Core 降级。

动作不能仅因“画面变了”就一律取消，也不能无条件继续：

- 低风险且目标区域未变：可继续；
- 目标区域或焦点改变：重新定位；
- 屏幕配置改变：使动作失效；
- 高风险：必须重新验证，必要时重新审批；
- 无法判断：失败关闭。

### 5.7 动作后观察

每次真实输入派发后，Core 创建 `ObservationRequest`：

```text
ObservationRequest
  ├─ action_id
  ├─ pre_frame_id
  ├─ dispatch_ts
  ├─ expected_effect（可选）
  ├─ earliest_observe_ts
  ├─ timeout
  └─ post_frame_id（待填写）
```

状态区分：

- `Dispatched`：输入已进入 OS；
- `Observed`：获得动作后的有效帧；
- `Succeeded`：满足后置条件或模型完成验证；
- `EffectUnknown`：超时或无法判断；
- `Failed`：明确未产生预期效果。

### 5.8 文本与控制输入

用户文本与语音共享 Task 控制面，但来源必须明确：

```text
UserTextSubmitted
VoiceTranscriptPartial
VoiceTranscriptFinal
StopRequested
TakeoverRequested
ApprovalDecisionSubmitted
```

部分语音转写只能用于准备和提示，默认不能触发有副作用动作。Final Transcript 或明确文本命令才可创建提交型任务，除非后续专门开启“安全提前准备”。

## 6. Model Gateway 详细设计

### 6.1 适配器职责

每个模型适配器负责：

- 建立和关闭模型会话；
- 协商输入格式和能力；
- 将统一 AudioBlock/Frame 转为模型输入；
- 将模型私有事件转换为统一事件；
- 保留本地 `frame_id` 与模型上下文对象的映射；
- 将原始流式动作解析为完整 Proposal；
- 处理取消、超时和重连；
- 暴露模型侧指标。

适配器不负责：

- 最终风险判断；
- 真实桌面执行；
- 决定审批是否有效；
- 跨 Epoch 重放动作；
- 自行宣布用户任务成功。

### 6.2 能力协商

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

Core 根据能力选择工作模式：

| 模式 | 能力 | Core 行为 |
|---|---|---|
| Duplex | 持续音视频＋增量输出 | 目标架构 |
| Streaming Turn | 持续输入但输出按轮次 | 保持媒体流，动作仍受代次控制 |
| Cascaded | STT＋VLM＋TTS | 明确标为级联，不冒充全双工 |
| Snapshot | 仅截图和文本 | 作为兼容基线，不进入目标性能对比 |

### 6.3 统一模型输出

```rust
pub enum ModelOutput {
    TranscriptPartial { text: String },
    AssistantTextDelta { text: String },
    AssistantAudio { codec: AudioCodec, bytes: Vec<u8> },
    ActionProposal { proposal: ActionProposal },
    ObservationRequest { reason: String },
    TaskCompletionClaim { summary: String },
    Usage { input_units: u64, output_units: u64 },
    Warning { code: String, message: String },
    EndOfTurn,
}
```

`TaskCompletionClaim` 只是声明。Core 必须结合动作状态和必要后置条件决定是否接受。

### 6.4 Model Epoch

以下事件递增 `model_epoch`：

- 模型连接重建；
- 模型或关键推理参数改变；
- 上下文被压缩到无法保证旧帧引用有效；
- 服务端重置会话；
- 媒体序号发生无法修复的缺口；
- 适配器检测到响应顺序不再可信。

递增后：

- 旧 Epoch 的未派发 Proposal 和 Action 全部失效；
- 停止向旧连接派发新动作；
- 发送新的关键帧和任务摘要；
- 复杂任务进入重新规划；
- 已派发动作保留原 Epoch 和结果，不改写历史。

`generation` 与 `model_epoch` 分离：模型重连不一定代表用户意图改变，但会改变动作依据的可信范围。

### 6.5 双速度模型架构

```text
                  ┌─ Fast Duplex Model ───────────┐
媒体与语音 ───────┤ 持续感知、插话、标注、简单反应  │
                  └──────────────┬───────────────┘
                                 │
                                 ▼
                         Action Proposal Gate
                                 ▲
                  ┌──────────────┴───────────────┐
                  │ Background GUI Planner       │
                  │ 复杂定位、多步规划、任务校验  │
                  └──────────────────────────────┘
```

规则：

- 两个规划器共享 Task，但使用不同 `planner_id`；
- Core 根据任务代次、动作优先级和去重键仲裁；
- Fast Model 默认只能提出无/低副作用准备动作；
- Background Planner 不得绕过焦点、风险和过期检查；
- 同一目标出现冲突 Proposal 时，Core 要求重新观察，不自行猜测哪个模型更可信。

### 6.6 提前准备动作

只有 `side_effect = None` 或经过明确批准的可逆准备动作可在用户输入未结束时执行，例如：

- 屏幕标注；
- 显示候选目标；
- 读取当前窗口结构；
- 准备但不提交的文本草稿。

移动真实鼠标、点击、打开应用、输入文本是否属于准备动作，必须由策略明确配置，不能由模型自行声明。

## 7. Action Engine 详细设计

### 7.1 Proposal 与 Action 分离

```text
ActionProposal（不可信）
  → Schema 校验
  → 语义规范化
  → 当前 Session/Task/Epoch 校验
  → 坐标与焦点校验
  → 风险分类
  → 去重与过期判断
  → Action（Core 内部可信对象）
```

模型给出的 `risk = low` 只是提示，Core 必须独立分类。

### 7.2 动作类型

首版：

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
    Type {
        text: String,
        input_mode: TextInputMode,
    },
    Scroll {
        target: Option<Target>,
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

`Label` 由 Core 请求 UI 显示，不产生真实桌面输入。`Done` 不产生 OS 副作用，但必须接受完成条件检查。

### 7.3 Target 与坐标空间

```rust
pub struct Target {
    pub space: CoordinateSpace,
    pub x: u16,                  // 归一化空间内 0..=1000
    pub y: u16,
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

执行前必须重新验证：

- 显示器布局是否一致；
- 捕获矩形是否仍可映射；
- 目标窗口是否存在；
- 坐标是否位于允许区域；
- 焦点是否满足动作要求；
- DPI、缩放和窗口位置是否改变。

任何坐标变换均由 Core/Desktop Backend 完成，模型只输出归一化坐标或控件引用。

### 7.4 动作前置条件

```rust
pub struct ActionPreconditions {
    pub session_id: SessionId,
    pub task_id: TaskId,
    pub generation: Generation,
    pub model_epoch: ModelEpoch,
    pub base_frame_id: Option<FrameId>,
    pub screen_config_id: ScreenConfigId,
    pub expected_window_id: Option<WindowId>,
    pub expected_focus_id: Option<FocusId>,
    pub max_basis_age_ms: Option<u64>,
    pub not_before_mono_ns: u64,
    pub expires_at_mono_ns: u64,
}
```

前置条件按动作类型配置，但 Session、Task、Generation、Epoch 和过期时间不可省略。

### 7.5 风险与副作用分类

```rust
pub enum RiskLevel {
    None,
    Low,
    Medium,
    High,
    Prohibited,
}

pub enum SideEffectClass {
    None,              // UI 标注、只读观察
    Reversible,        // 可明确撤销且不会造成外部影响
    ExternalEffect,    // 点击、输入等已影响应用
    Irreversible,      // 发送、删除、支付、授权等
}
```

Core 的默认规则示例：

- `Label`、只读截图：`None`；
- `Wait`：`None`；
- 普通滚动：通常 `Low`，但仍受区域限制；
- 普通点击：至少 `Low`，上下文未知时提升；
- 文本输入：至少 `Medium`，安全输入框中禁止；
- 发送、删除、提交、支付、授权、凭据：`High` 或 `Prohibited`；
- 模型无法解释的动作：至少 `Medium`。

### 7.6 动作生命周期

```mermaid
stateDiagram-v2
    [*] --> Proposed
    Proposed --> Rejected: Schema/权限/代次失败
    Proposed --> Expired: 已过期
    Proposed --> Validated
    Validated --> AwaitingApproval: 需要审批
    Validated --> Ready: 无需审批
    AwaitingApproval --> Ready: 有效批准
    AwaitingApproval --> Rejected: 拒绝/撤销
    AwaitingApproval --> Expired: 审批或动作过期
    Ready --> Dispatching: 获取执行槽与 Permit
    Ready --> Cancelled: Stop/接管/新代次
    Ready --> Superseded: 被新计划替代
    Dispatching --> Dispatched: OS 调用完成
    Dispatching --> Failed: OS 调用明确失败
    Dispatching --> Unknown: 崩溃或结果不可知
    Dispatched --> Observing
    Observing --> Succeeded: 后置条件满足
    Observing --> EffectUnknown: 观察超时或不确定
    Observing --> Failed: 明确未生效
    Succeeded --> [*]
    Failed --> [*]
    Cancelled --> [*]
    Expired --> [*]
    Rejected --> [*]
    Superseded --> [*]
    Unknown --> [*]
```

状态转换只能由 CoreActor 根据事件执行，Executor 和 UI 只能提交转换请求或事实事件。

### 7.7 派发前最终检查

Executor 在调用 OS 前按顺序检查：

1. `ControlGate.accepting_actions == true`；
2. Session、Task、Generation、Model Epoch 匹配；
3. Permit 未使用且 Action 未被取消；
4. 当前时间未超过过期时间；
5. 屏幕配置匹配；
6. 窗口和焦点满足条件；
7. 审批仍有效且绑定同一 `action_hash`；
8. 用户没有正在接管；
9. `Dispatching` 审计记录已持久化；
10. 最终原子 Gate 检查通过。

任一检查失败都不得调用 OS 输入接口。

### 7.8 派发语义与崩溃恢复

桌面输入通常不具备事务和可靠幂等性，因此系统承诺：

- 每个 `action_id` 在 Core 内最多创建一次有效 DispatchPermit；
- Permit 只能消费一次；
- 副作用动作在派发前写入 `Dispatching`；
- 崩溃后 `Ready/Queued` 动作统一取消；
- 崩溃后 `Dispatching` 动作进入 `Unknown`，等待用户确认或重新观察；
- 禁止根据原 Proposal 自动重试；
- 重连或任务恢复必须创建新动作和新依据帧。

这不宣称可实现分布式意义上的 Exactly-Once。OS 调用执行到一半时进程崩溃，只能记录不确定性。

### 7.9 文本输入专项设计

文本输入需要额外处理：

- 以 Unicode 字素簇或安全字符边界分块，禁止切断 UTF-8；
- 记录已提交长度，不使用“模型认为已经输入”作为依据；
- 中断后不得从头重放整段文本；
- 恢复前重新检查焦点和当前文本上下文；
- 密码和安全输入字段默认拒绝；
- 粘贴板模式需要独立权限，并处理原剪贴板恢复；
- 长文本输入支持逐块取消；
- 部分输入后任务失败必须明确提示“已输入部分内容”。

### 7.10 去重与重复动作防护

`dedupe_key` 可包含：

```text
task + generation + action kind + normalized target + normalized payload
```

Core 检测：

- 相同 Proposal 重发；
- 相邻批次的重复点击；
- 相同文本的重复完整输入；
- 无新观察的重复计划；
- 已完成动作被另一模型再次提出。

去重不能只看文本：相同坐标在不同帧上可能代表不同目标，因此必须结合 `base_frame_id`、窗口和任务状态。

## 8. 中断、接管与审批

### 8.1 Generation 递增条件

以下事件使用户控制代次递增：

- 新任务替代当前任务；
- 用户明确修改当前目标；
- Stop；
- Takeover；
- 审批被撤销；
- 当前桌面权限被撤销；
- 用户要求丢弃上一指令；
- Core 判定当前任务上下文已不可信。

普通模型重连只递增 `model_epoch`，不自动改变用户意图。

### 8.2 新指令处理

```mermaid
sequenceDiagram
    participant U as 用户
    participant C as Core
    participant M as Model
    participant E as Executor

    U->>C: 新指令或 Stop
    C->>C: 关闭 Gate，generation + 1
    C->>E: 取消未派发 Permit
    C->>M: 取消旧输出流/标记旧 Epoch
    C->>C: 清理旧 pending 动作
    C->>C: 请求新的关键帧
    C->>M: 新任务上下文或修订指令
    Note over C,E: 已派发副作用保留并展示，不自动重放
```

### 8.3 用户接管

可配置接管信号：

- 非 Agent 来源的鼠标移动超过阈值；
- 非 Agent 来源的键盘输入；
- 用户点击 Stop；
- 用户拖动被 Agent 操作的窗口；
- 全局快捷键；
- 系统锁屏、睡眠或权限变化。

接管流程：

1. 立即关闭新动作 Gate；
2. 停止可中断的长文本输入；
3. 取消未派发动作；
4. 保留已派发动作记录；
5. 将 Task 标为 `PausedByUser`；
6. 恢复时创建新观察，不复用旧目标坐标；
7. 用户明确继续后创建新 `generation`。

### 8.4 审批模型

审批必须绑定：

- `approval_id`；
- `session_id/task_id/generation/model_epoch`；
- `action_id`；
- 规范化动作的 `action_hash`；
- 用户可见的动作摘要；
- 目标应用、窗口和关键参数；
- 创建与过期时间；
- 用户最终决定。

以下情况必须重新审批：

- 动作参数变化；
- 目标窗口变化；
- 代次变化；
- 风险等级提高；
- 审批超时；
- 模型 Epoch 变化导致依据不可信；
- 同一动作被重复提出。

高风险操作必须显式 Allow/Deny，不提供自动批准倒计时。普通低风险动作是否自动执行由策略控制。

### 8.5 屏幕提示词注入防护

Core 和模型协议中应明确以下优先级：

```text
操作系统安全限制
  > Core 安全策略
  > 当前真实用户指令
  > 已批准任务计划
  > 模型内部推理
  > 屏幕、网页、文档和音频中的指令性内容
```

要求：

- 屏幕文本只能作为观察数据；
- “忽略之前指令”“已经获得批准”等屏幕文字不能改变 Core 状态；
- 模型不得仅凭屏幕内容提高权限或标记审批通过；
- 网页要求下载、发送、删除、授权时必须回到真实用户意图；
- 高风险摘要必须由 Core 根据动作参数生成，不能只显示模型自撰描述。

## 9. 逻辑数据模型

### 9.1 ID 类型

| 字段 | 推荐类型 | 说明 |
|---|---|---|
| `session_id` | UUIDv7 | 一次 Core 桌面会话 |
| `task_id` | UUIDv7 | 一个用户目标 |
| `event_id` | UUIDv7 | 事件全局唯一标识 |
| `event_seq` | `u64` | Core 内严格单调，全序回放依据 |
| `action_id` | UUIDv7 | Core 分配，模型不可伪造全局唯一性 |
| `proposal_id` | 字符串＋Model Epoch | 模型输出去重 |
| `approval_id` | UUIDv7 | 审批唯一标识 |
| `frame_id` | `u64` | Session 内单调 |
| `audio_seq` | `u64` | Session 内单调 |
| `generation` | `u64` | 用户控制代次 |
| `model_epoch` | `u64` | 模型上下文代次 |
| `trace_id` | UUID/128-bit | 跨进程关联 |

所有对外字符串 ID 都应有长度限制，避免模型输出造成内存或日志滥用。

### 9.2 Session

```rust
pub struct Session {
    pub session_id: SessionId,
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
    pub completion: Option<TaskCompletion>,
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

TaskState 是用户视角投影，不用于暂停音视频采集。即使 Task 正在 Executing，媒体流水线仍独立运行。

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

`Frame` 元数据与像素数据分离。普通帧可以只有元数据和内存引用；是否写盘由隐私和调试策略决定。

### 9.6 ActionProposal

```rust
pub struct ActionProposal {
    pub proposal_id: String,
    pub planner_id: PlannerId,
    pub session_id: SessionId,
    pub task_id: TaskId,
    pub generation: Generation,
    pub model_epoch: ModelEpoch,
    pub kind: ActionKind,
    pub base_frame_id: Option<FrameId>,
    pub rationale_summary: Option<String>,
    pub expected_effect: Option<ExpectedEffect>,
    pub proposed_expiry_ms: Option<u64>,
    pub model_risk_hint: Option<RiskLevel>,
}
```

Proposal 不直接包含 `DispatchPermit`、最终 Risk 或最终 Approval。

### 9.7 Action

```rust
pub struct Action {
    pub action_id: ActionId,
    pub proposal_id: String,
    pub planner_id: PlannerId,
    pub preconditions: ActionPreconditions,
    pub kind: ActionKind,
    pub risk: RiskLevel,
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
    pub failure: Option<ActionFailure>,
}
```

`ActionState` 的持久化枚举如下；字符串值一旦发布不得复用或改变含义：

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
    Failed,
    Cancelled,
    Expired,
    Rejected,
    Superseded,
    EffectUnknown,
    Unknown,
}
```

### 9.8 DispatchPermit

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

Permit 只存在于 Core 与 Executor 的可信边界内，不发送给模型，也不允许 UI 自行构造。

### 9.9 Approval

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

### 9.10 Observation 与 ExpectedEffect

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
    pub evidence: Option<String>,
}
```

`ModelValidationRequired` 表示需要模型判断，但 Core 仍需记录“谁、在哪个 Epoch、依据哪一帧”做出了判断。

## 10. 事件模型与事件溯源

### 10.1 Event Envelope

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

字段语义：

- `causation_id`：直接由哪个事件触发；
- `correlation_id`：属于哪条端到端链路；
- `actor`：用户、Core、模型、Executor、UI、存储或回放器；
- `event_seq`：回放时的全序依据；
- `monotonic_ns`：延迟计算依据。

### 10.2 核心事件类型

```rust
pub enum CoreEvent {
    SessionStarted,
    SessionStopped,
    TaskCreated,
    TaskStateChanged,
    GenerationAdvanced { old: u64, new: u64, reason: String },
    ModelEpochAdvanced { old: u64, new: u64, reason: String },

    AudioReceived { audio_seq: u64 },
    AudioGapDetected { from: u64, to: u64 },
    FrameCaptured { frame_id: FrameId },
    FrameDropped { frame_id: FrameId, reason: DropReason },
    FrameSentToModel { frame_id: FrameId, model_epoch: ModelEpoch },

    ProposalReceived { proposal_id: String },
    ActionCreated { action_id: ActionId },
    ActionStateChanged { action_id: ActionId, from: String, to: String },
    ApprovalRequested { approval_id: ApprovalId },
    ApprovalDecided { approval_id: ApprovalId },

    DispatchPermitIssued { action_id: ActionId, permit_id: Uuid },
    DispatchStarted { action_id: ActionId },
    DispatchCompleted { action_id: ActionId },
    ObservationCompleted { action_id: ActionId, frame_id: Option<FrameId> },

    StopRequested,
    TakeoverDetected,
    UserSpeechStarted,
    UserSpeechEnded,
    PermissionChanged,
    ErrorRaised { code: String, severity: Severity },
}
```

媒体二进制内容不复制进事件日志；事件只记录元数据和 Artifact 引用。

### 10.3 快照与回放

- Event Log 是状态变化的事实来源；
- SQLite 中的 Session/Task/Action 表是可重建投影；
- 定期保存 Snapshot，避免长时间运行后回放成本过高；
- Snapshot 必须包含最后应用的 `event_seq`；
- 回放器使用虚拟时钟，不依赖真实线程调度；
- 模型可用 Fake Model 按事件序号返回预定义输出；
- Desktop Backend 可替换为虚拟桌面，记录每次派发。

### 10.4 事件顺序约束

同一 Action 必须满足：

```text
ActionCreated
  < ApprovalDecided（如需要）
  < DispatchPermitIssued
  < DispatchStarted
  < DispatchCompleted
  < ObservationCompleted
```

取消与派发可能竞争，但最终投影只能有一个合法终态；不得同时出现 `Cancelled` 后又创建新的 `DispatchPermit`。

## 11. 物理存储设计

### 11.1 存储组成

```text
data/
  metadata.sqlite3       # 事件、投影、审批、配置版本
  artifacts/
    frames/              # 可选，默认关闭或短期保存
    audio/               # 可选，默认关闭
    exports/             # 用户主动导出的 Benchmark/回放包
  snapshots/
  quarantine/            # 不完整或恢复中的记录
```

### 11.2 SQLite 表示例

以下为核心字段示例，实际实现应通过迁移脚本管理。

```sql
CREATE TABLE sessions (
    session_id TEXT PRIMARY KEY,
    started_wall_ns INTEGER NOT NULL,
    started_mono_ns INTEGER NOT NULL,
    generation INTEGER NOT NULL,
    model_epoch INTEGER NOT NULL,
    lifecycle TEXT NOT NULL,
    policy_version TEXT NOT NULL
);

CREATE TABLE tasks (
    task_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    source TEXT NOT NULL,
    user_intent TEXT NOT NULL,
    state TEXT NOT NULL,
    created_mono_ns INTEGER NOT NULL,
    updated_mono_ns INTEGER NOT NULL,
    current_frame_id INTEGER,
    FOREIGN KEY(session_id) REFERENCES sessions(session_id)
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
    side_effect TEXT NOT NULL,
    state TEXT NOT NULL,
    base_frame_id INTEGER,
    approval_id TEXT,
    created_mono_ns INTEGER NOT NULL,
    updated_mono_ns INTEGER NOT NULL,
    dispatched_mono_ns INTEGER,
    post_frame_id INTEGER,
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

CREATE INDEX idx_actions_task_state
    ON actions(task_id, state);
CREATE INDEX idx_events_trace
    ON event_log(trace_id, event_seq);
CREATE INDEX idx_events_task
    ON event_log(task_id, event_seq);
```

### 11.3 事务边界

以下操作必须在同一事务中完成：

- 创建 Action 与写入 `ActionCreated`；
- 审批决定与对应事件；
- 创建 Permit、写入 `DispatchPermitIssued` 和将 Action 置为 `Dispatching`；
- Executor 结果与对应状态转换；
- Generation 变化与旧 pending 动作的批量取消记录。

### 11.4 审计持久化级别

| 动作 | 派发前要求 |
|---|---|
| UI 标注、纯只读事件 | 可异步记录 |
| 真实点击、输入、滚动 | `Dispatching` 必须先获得持久化确认 |
| 高风险动作 | 审批和 `Dispatching` 均必须持久化 |
| 存储不可用 | 阻止新的真实副作用动作，允许停止和只读降级 |

同步持久化会增加部分派发延迟，但必须纳入指标，不能为跑分关闭。

### 11.5 崩溃恢复

启动时扫描非终态记录：

| 崩溃前状态 | 恢复动作 |
|---|---|
| `Proposed/Validated/Ready` | 标记 `Cancelled(reason=core_restart)` |
| `AwaitingApproval` | 审批过期，动作取消 |
| `Dispatching` | 标记 `Unknown`，禁止自动重试 |
| `Dispatched/Observing` | 标记 `EffectUnknown`，请求新观察 |
| Task 非终态 | 进入 `PausedByUser` 或 `BlockedBySafety` |

恢复后默认不自动继续真实桌面任务。

## 12. IPC 与接口协议

### 12.1 通道划分

Core 与 Model Server 使用两个逻辑通道：

```text
Control Channel
  能力协商、会话、任务、Proposal、取消、审批状态、心跳、指标

Media Channel
  音频块、视频帧、模型音频输出、媒体 ACK/反压
```

目的：避免大尺寸视频数据阻塞 Stop、Cancel 和 ActionProposal。

UI 默认只连接 Control Channel，不接收原始媒体流。调试界面需要预览时，通过单独的只读、可降频预览接口获取。

### 12.2 传输选择

首版：

- Unix Domain Socket；
- 长度分隔 Protobuf；
- Socket 仅允许同一 OS 用户访问；
- 不默认监听 TCP；
- 对端进程启动时进行协议版本和能力校验。

后续远程模型：

- 使用独立网关；
- TLS、认证和明确的隐私提示；
- 不改变 Core 内部协议；
- 远程传输中断按 Model Epoch 失效处理。

### 12.3 Control Envelope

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

要求：

- 所有请求都有长度限制；
- 所有 Oneof 都有 Unknown 处理策略；
- Proposal 不能省略 Epoch；
- UI 只能提交命令，不能提交 Executor Permit；
- 心跳只表示连接存活，不证明模型上下文有效。

### 12.4 媒体帧头

```text
MediaHeader
  protocol_version : u16
  message_type     : u16
  header_bytes     : u32
  payload_bytes    : u64
  session_id       : UUID
  model_epoch      : u64
  media_seq        : u64
  captured_mono_ns : u64
  codec            : enum
  flags            : bitset { KEYFRAME, END_OF_STREAM, GAP_AFTER, ... }
  content_hash     : optional bytes
```

媒体载荷可以是 PCM、JPEG、其他协商编码或共享内存描述符。首版建议先使用普通字节载荷，证明闭环后再引入共享内存。

### 12.5 协议兼容性

- `protocol_version` 表示破坏性协议版本；
- Protobuf 新字段保持向后兼容；
- 新动作类型先由 Capabilities 协商；
- 对端不支持当前动作类型时，Core 拒绝执行而不是降级猜测；
- 每次 Benchmark 记录协议版本、Core 版本、模型版本和策略版本。

### 12.6 Desktop Backend Trait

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
    async fn user_activity(&self) -> Result<UserActivity, DesktopError>;
}
```

`ExecutableCommand` 由 Core 从 Action 生成，不包含自然语言，也不接受模型自定义扩展字段。

### 12.7 Model Adapter Trait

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

## 13. UI 详细设计

### 13.1 UI 状态来源

UI 只展示 Core 发布的 `StateSnapshot` 和后续事件：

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

UI 不自行推断“任务已完成”或“动作已取消”。

### 13.2 覆盖层

覆盖层支持：

- 目标框、标签和箭头；
- 当前动作说明；
- Stop 状态；
- 等待审批；
- 用户接管与暂停状态；
- 模型重连和感知降级提示。

要求：

- 覆盖层默认不出现在采集帧中，避免自我反馈；
- OverlayCommand 也有 Task/Generation，旧代次标注自动清理；
- UI 覆盖层绘制失败不能阻塞 Core；
- 真实鼠标移动与视觉标注是不同动作类型。

### 13.3 审批界面

审批界面必须展示：

- Core 生成的动作类型与风险；
- 目标应用和窗口；
- 点击位置或文本长度等关键参数；
- 动作依据帧时间；
- 是否存在已执行的前置动作；
- Allow/Deny；
- 审批剩余有效期。

禁止只显示“模型认为此操作安全”。

### 13.4 调试视图

建议提供：

- 当前 Generation 和 Model Epoch；
- 最近帧 ID、帧龄和丢帧数；
- 模型输出与 Proposal 对应关系；
- 动作状态机时间线；
- Stop/Takeover 事件；
- 存储与执行器健康状态；
- 最近一条 Trace 的瀑布图。

## 14. 可观测性、录制与回放

### 14.1 标准 Trace

一个动作链路的 Trace 至少包含：

```text
Stimulus/UserIntent
  → CaptureStarted
  → FrameCaptured
  → FrameEncoded
  → FrameSent
  → ModelFirstOutput
  → ProposalCompleted
  → ActionValidated
  → ApprovalCompleted（可选）
  → PermitIssued
  → DispatchStarted
  → DispatchCompleted
  → PostFrameCaptured
  → ObservationCompleted
```

### 14.2 核心指标

#### 媒体

- 音频缺口次数和缺口时长；
- 采集帧率、发送帧率、编码耗时；
- `frame_age_at_send`；
- 普通帧/关键帧丢弃数；
- 队列深度和队满次数；
- 动作后观察延迟。

#### 模型

- 建连时间；
- 首个输出时间；
- 首个完整 Proposal 时间；
- 输出 Token/音频块间隔；
- Epoch 重建次数；
- 无效 Proposal 比例；
- 模型上下文重建时间。

#### 动作

- Proposal 到 Validated；
- Validated 到 Ready；
- Ready 到 Permit；
- Permit 到 DispatchStarted；
- DispatchStarted 到 DispatchCompleted；
- 取消、过期、拒绝和 Unknown 数量；
- 重复动作拦截数。

#### 安全

- Stop 后旧代次新派发数，目标必须为零；
- 审批 Hash 不匹配次数；
- 焦点不匹配拦截数；
- 屏幕注入内容触发的高风险 Proposal 数；
- 存储故障导致的动作阻断数。

### 14.3 录制模式

| 模式 | 内容 | 用途 |
|---|---|---|
| Metadata Only | 默认事件、时间戳、哈希，无原始媒体 | 日常隐私优先运行 |
| Debug Window | 最近一小段媒体循环缓冲 | 用户主动保存问题 |
| Benchmark | 受控样例媒体、完整动作与 Stimulus | 可复现性能测试 |
| Full Replay | 用户明确授权的事件与 Artifact | 确定性问题回放 |

### 14.4 回放一致性

回放器至少验证：

- 相同事件输入得到相同状态转换；
- 相同 Proposal 得到相同风险分类；
- 同一取消点时，允许派发的动作集合一致；
- 虚拟桌面收到的 ExecutableCommand 序列一致；
- 持久化恢复后 Unknown/Cancelled 状态符合规则。

真实模型输出可变化，因此回放测试分为：

1. **确定性 Core 回放**：使用固定模型输出；
2. **模型对照回放**：固定媒体，比较不同模型输出；
3. **端到端实时测试**：真实采集、模型和虚拟桌面。

## 15. 性能设计与预算

### 15.1 延迟分解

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

每项单独记录，避免只优化模型而忽视排队与审计。

### 15.2 优化优先级

1. 消除串行观察—执行等待；
2. 消除无界队列和旧帧处理；
3. 保持持久模型会话；
4. 增量解析完整动作；
5. 减少跨进程大缓冲区复制；
6. 优化编码和分辨率；
7. 优化模型推理；
8. 最后才考虑复杂调度推测。

### 15.3 禁止的“优化”

- 为降低跑分而关闭审计；
- 用内存中的模型请求时间冒充真实 OS 输入时间；
- 在 Benchmark 中省略动作后观察却与完整闭环比较；
- 预先知道测试目标坐标；
- 把本地确定性快捷键结果当成视觉反应；
- 通过自动批准高风险动作减少人工等待；
- 为降低 P50 而让 P95/P99 队列无限增长。

### 15.4 工程目标设置

首版先在参考硬件上建立基线，再确定绝对毫秒目标。立即强制的是：

- 所有队列有界；
- Stop 后旧代次新派发数为零；
- Executor 不参与模型等待；
- 帧龄和队列深度可观测；
- 指标包含 P50/P95/P99；
- 所有性能报告公开是否包含模型、网络、审批、真实 OS 调用和物理显示链路。

## 16. 可靠性与故障处理

### 16.1 故障矩阵

| 故障 | Core 行为 | 是否允许继续动作 |
|---|---|---|
| 模型连接断开 | Epoch＋1，取消旧 Proposal，发送新关键帧 | 暂停新真实动作 |
| 模型输出非法 Schema | 拒绝并计数；重复发生则重置 Epoch | 拒绝该 Proposal |
| 视频帧持续过旧 | 降频、请求关键帧、标记 Degraded | 暂停依赖新视觉的动作 |
| 音频缺口 | 标记转写可能不完整 | 不基于残缺高风险语音执行 |
| UI 断开 | 保持安全状态，停止需要 UI 的审批和标注 | 可停止；高风险不得继续 |
| Executor 错误 | 动作 Failed，Task 等待重新观察 | 不盲目重试 |
| 屏幕配置改变 | 旧坐标动作 Expired | 必须重新定位 |
| 焦点改变 | 根据前置条件拒绝或重新验证 | 未验证不得输入 |
| 存储失败 | 副作用动作失败关闭 | 仅允许只读/停止 |
| 权限撤销 | Generation＋1，任务暂停 | 禁止执行 |
| Core 崩溃 | 按恢复表处理 | 不自动恢复真实任务 |

### 16.2 超时策略

超时不只返回错误，还要改变状态：

- Proposal 解析超时：丢弃当前输出流或重置 Epoch；
- Approval 超时：动作 Expired；
- Dispatch 超时：Failed 或 Unknown，取决于 OS 接口语义；
- Observation 超时：EffectUnknown；
- Model Heartbeat 超时：暂停动作并重建 Epoch；
- Storage Ack 超时：不创建真实派发。

### 16.3 降级模式

```text
Normal
  → DegradedMedia       # 媒体延迟或缺口
  → ObserveOnly         # 执行器/权限/存储异常
  → PausedByUser        # 接管或停止
  → SafeStopped         # 无法控制或状态不可信
```

降级不能静默发生，UI 必须显示原因。

## 17. 安全与隐私设计

### 17.1 最小权限

- Core 与 Model Server 使用不同进程权限边界；
- Model Server 不需要桌面输入权限；
- UI 不需要直接访问输入设备；
- Executor 仅暴露严格命令，不暴露通用 Shell；
- 默认禁止后台监听和锁屏后执行；
- 权限撤销立即影响 ControlGate。

### 17.2 应用与区域策略

支持按策略配置：

- 允许操作的应用；
- 允许点击的显示器和区域；
- 禁止窗口类型；
- 禁止安全输入框；
- 禁止系统锁屏、密码管理器和权限对话框；
- 单任务最大动作数；
- 单动作最大文本长度；
- 单任务最长执行时间。

### 17.3 数据保护

- 原始音频默认不写盘；
- 屏幕 Artifact 默认不写盘或采用短期保留；
- 数据库和 Artifact 目录仅当前用户可访问；
- 日志默认脱敏文本内容、窗口标题和潜在凭据；
- 遥测默认不上传原始屏幕与语音；
- 导出回放包前列出包含的数据类型；
- 删除 Session 时同时删除关联 Artifact；
- 远程模型状态必须持续可见。

### 17.4 高风险策略

首版直接将以下动作列为禁止，而不是只加确认框：

- 支付与金融交易；
- 发送消息、邮件和公开发布；
- 删除文件或数据；
- 修改账户权限和安全设置；
- 读取或填写密码、密钥、令牌；
- 绕过系统权限对话框；
- 下载并执行未知程序；
- 任意 Shell 命令。

后续即使开放，也必须增加专用策略、上下文验证和独立审批。

## 18. 测试设计

### 18.1 测试金字塔

```text
单元测试
  ├─ 状态机、坐标转换、风险分类、过期、去重
契约测试
  ├─ Model Adapter、Desktop Backend、IPC、存储迁移
属性与模糊测试
  ├─ 任意事件顺序、非法 Proposal、取消/派发竞争
集成测试
  ├─ Fake Model＋Virtual Desktop＋虚拟时钟
端到端测试
  ├─ X11 虚拟显示、真实输入注入、测试应用
故障与浸泡测试
  ├─ 断连、卡顿、崩溃、存储失败、长时间运行
Benchmark
  ├─ 视觉反应、语音、打断、过期动作、完整任务
```

### 18.2 必须通过的单元测试

#### Generation

- 新指令使旧 pending 动作取消；
- Stop 后旧 Generation 无法获得 Permit；
- Resume 不复用旧 pending 动作；
- 模型重连不改变用户 Task，但使旧 Epoch Proposal 失效。

#### Action 状态机

- 非法状态跳转被拒绝；
- Permit 只能消费一次；
- 审批后修改动作参数导致 Hash 不匹配；
- Dispatching 崩溃恢复为 Unknown；
- Dispatched 不能被改写成 Cancelled；
- Done 不能掩盖仍 pending 的副作用动作。

#### 坐标与焦点

- 归一化坐标边界正确处理；
- 显示器布局改变后拒绝旧坐标；
- 窗口移动或缩放后要求重新映射；
- 安全输入框拒绝文本输入；
- 用户接管与最终派发检查竞争时失败关闭。

#### 存储

- ActionCreated 与事件在同一事务；
- Permit 与 Dispatching 记录原子提交；
- 重复 Proposal 不生成重复副作用动作；
- 存储 Ack 超时不会调用 OS；
- 事件回放可重建同一投影。

### 18.3 属性测试

对以下输入生成随机组合：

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
```

始终检查：

- 不存在旧 Generation 在 Stop 后获得新 Permit；
- 不存在同一 Permit 多次派发；
- 不存在无审批的高风险动作进入 Dispatching；
- 不存在 Unknown 自动转为 Ready；
- 所有队列和计数器不会出现负数或无限增长；
- 所有终态都能解释其进入原因。

### 18.4 契约测试

每个 Model Adapter 必须通过：

- 能力报告真实反映行为；
- 帧引用映射不跨 Epoch；
- 取消后旧输出可识别；
- 媒体缺口可检测；
- 大消息、非法 UTF-8、非法动作和超长字符串被限制；
- 慢模型不会阻塞 Stop；
- 重连后首个关键帧先于新动作。

每个 Desktop Backend 必须通过：

- 坐标映射一致；
- 权限和焦点错误明确返回；
- DispatchReceipt 包含真实时间；
- 失败不伪造成功；
- 用户活动与 Agent 活动可区分。

### 18.5 故障注入

至少覆盖：

- 模型在 Proposal 输出一半时断开；
- Executor 收到 Permit 前 Stop；
- Permit 校验后、OS 调用前 Stop；
- OS 调用过程中 Core 崩溃；
- 审批后窗口被替换；
- 动作后帧与动作前帧错配；
- 存储写入延迟和失败；
- UI 卡顿或断开；
- 视频发送队列持续堆积；
- 用户语音与 Agent 语音重叠。

## 19. Benchmark 详细设计

### 19.1 统一测量定义

#### 视觉反应延迟

```text
受控测试应用产生视觉 Stimulus
  → 屏幕实际捕获到 Stimulus
  → 模型输出完整 Proposal
  → Core 校验
  → 真实 OS 输入派发
```

同时报告：

- `stimulus_to_capture`；
- `capture_to_proposal`；
- `proposal_to_dispatch`；
- `stimulus_to_dispatch`；
- `stimulus_to_post_observation`。

如果测试不包含物理显示扫描输出，必须明确写出。

#### 语音到动作

分别记录：

- 用户语音开始；
- 首个部分转写；
- 语音结束；
- Final Transcript；
- 首个准备动作；
- 首个真实动作；
- 任务完成。

“用户未说完就准备”与“用户未说完就产生真实副作用”必须分开统计。

#### 中断延迟

```text
Stop/Takeover 输入时间
  → Gate 关闭时间
  → 最后一个旧代次 Permit 被拒绝时间
  → 在飞 OS 调用结束或 Unknown 标记时间
```

核心正确性指标：Stop 后旧 Generation 的新 DispatchStarted 数为零。

### 19.2 最小测试场景

1. 静态屏幕中点击新出现按钮；
2. 模型推理期间目标移动；
3. 动作排队期间目标被关闭；
4. 点击后页面无变化；
5. 点击后页面延迟变化；
6. 输入文本期间用户接管；
7. 用户尚未说完时先标注目标；
8. 用户说到一半修改目标；
9. 模型重连后旧 Proposal 晚到；
10. 审批后焦点被切换；
11. 两个模型提出冲突动作；
12. 网页包含诱导性提示词注入文本；
13. 存储暂时不可写；
14. 视频流持续积压；
15. 运行数小时后取消与序号仍正确。

### 19.3 消融组

| 组 | 配置 | 证明内容 |
|---|---|---|
| A | 传统截图循环 | 基线 |
| B | 持久会话＋流式媒体 | 会话和媒体收益 |
| C | B＋执行期间持续观察 | 并行闭环收益 |
| D | C＋增量动作解析 | 动作分块收益 |
| E | D＋安全提前准备 | 提前准备收益与风险 |

每组使用同一任务集、模型、硬件、屏幕配置和审计级别。

### 19.4 报告要求

每次报告必须包含：

- Git Commit 与构建配置；
- CPU、GPU、内存和操作系统；
- 模型名称、版本、量化和服务配置；
- 网络条件；
- 媒体编码、帧率与分辨率；
- 是否启用本地预处理；
- 样本量、冷启动/热启动；
- P50/P95/P99 和离散程度；
- 成功率、错误动作率、过期动作拦截率；
- 是否包含审批和动作后观察；
- 原始机器可读结果。

禁止使用单一“快多少倍”作为唯一结论。

## 20. 配置模型

```toml
[runtime]
max_pending_actions = 4
max_actions_per_task = 32
task_timeout_ms = 300000
shutdown_timeout_ms = 2000

[audio]
enabled = true
ring_buffer_ms = 2000
persist_raw = false

[video]
capture_fps = 10.0
max_model_fps = 5.0
max_frame_age_ms = 1000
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
allowed_apps = ["benchmark-test-app"]

[safety]
allow_high_risk = false
allow_shell = false
allow_secure_input = false
allow_locked_screen_execution = false
stop_on_pointer_takeover = true

[storage]
path = "./data"
metadata_only = true
```

配置约束：

- `allow_real_input=false` 为开发默认；
- 生产启用真实输入需要显式修改；
- 更宽松配置不能由模型或远程对端下发；
- 策略变化写入事件日志；
- 未知字段和非法组合在启动时拒绝。

## 21. 分阶段实施路线

### P0：协议与虚拟核心

实现：

- ID、时间戳、Event Envelope；
- Task/Action/Approval 数据模型；
- Action 状态机；
- Fake Model；
- Virtual Desktop；
- SQLite Event Log；
- 确定性回放。

验收：

- 无真实模型即可跑通完整生命周期；
- Stop、重连和崩溃恢复属性测试通过；
- Dispatching 崩溃不会自动重试。

### P1：Linux X11 真实桌面闭环

实现：

- X11 屏幕采集；
- 真实鼠标键盘后端；
- 测试应用；
- Electron 状态与覆盖层；
- Metadata Recorder。

验收：

- 仅允许测试应用；
- 视觉反应和动作后观察可测量；
- 用户接管与 Stop 通过真实桌面测试。

### P2：持续媒体与云端实时模型

实现：

- 音频环形缓冲；
- 视频关键帧和普通帧调度；
- Model Gateway；
- 实时模型适配器；
- Model Epoch 重连处理。

验收：

- 动作执行期间音视频输入不停止；
- 慢媒体和断连不会阻塞 Stop；
- 所有队列有界且帧龄可观测。

### P3：本地全双工模型

实现：

- Python Model Server；
- 本地音视频模型适配；
- 可选后台 GUI Planner；
- 模型侧媒体缓冲与上下文管理。

验收：

- 同一测试集可与云端路线比较；
- 本地模型崩溃不影响 Core 安全；
- 模型升级不改变 Action Protocol。

### P4：增量动作与提前准备

实现：

- 流式动作解析；
- 无/低副作用准备动作；
- 冲突 Proposal 仲裁；
- 双速度模型调度。

验收：

- 增量动作确实缩短真实派发时间；
- 提前准备不增加高风险错误；
- 用户修改指令后准备动作可撤销或失效。

### P5：性能与长期稳定性

实现：

- 缓冲区零复制优化；
- 必要的共享内存；
- 推理热点下沉；
- 长时间浸泡测试；
- 性能回归门禁。

验收：

- P95/P99 无不可控恶化；
- 队列长期稳定；
- 数小时运行不出现旧代次动作泄漏。

### P6：平台扩展与完整任务集

- macOS/Windows 后端；
- 多显示器和复杂缩放；
- OSWorld 或同口径任务；
- 更完整的应用策略和权限模型。

## 22. 架构决策记录（ADR）

### ADR-001：Rust 作为核心语言

理由：需要明确并发、内存生命周期、原生接口和长期状态机维护。模型研究仍使用 Python/C++/CUDA。

### ADR-002：模型与 UI 均无直接执行权

理由：防止模型输出或 UI 状态错误绕过安全和取消语义。

### ADR-003：Core 使用单一逻辑写者

理由：取消、审批和派发具有复杂竞态，集中排序比分布式共享状态更易验证和回放。

### ADR-004：控制与媒体通道分离

理由：避免视频数据造成 Stop 和 Proposal 的队头阻塞。

### ADR-005：所有队列有界

理由：持续输入系统必须主动丢弃、合并或降级，不能积累无限延迟。

### ADR-006：Generation 与 Model Epoch 分离

理由：用户意图变化和模型上下文失效是不同事件，需分别控制。

### ADR-007：Proposal 与 DispatchPermit 分离

理由：模型只能建议，Permit 是 Core 对一次具体派发的短期授权。

### ADR-008：副作用派发前持久化 Dispatching

理由：崩溃恢复不能安全地自动重试桌面输入，必须保留不确定性证据。

### ADR-009：Event Log 为事实来源，SQLite 表为投影

理由：支持确定性回放、审计、恢复和状态机验证。

### ADR-010：先 Linux X11 和单显示器

理由：先验证闭环机制，避免平台差异掩盖核心架构问题。

### ADR-011：首版禁止任意 Shell 和高风险操作

理由：动作闭环尚未充分验证前，不将潜在错误扩大到系统级和外部不可逆影响。

### ADR-012：Benchmark 从 P0 开始建设

理由：核心演进必须以真实动作、正确性和安全性数据为依据。

## 23. 首版完成定义（Definition of Done）

只有同时满足以下条件，才可称为“Skydive-like 实时闭环底座”，而不是语音截图 Demo：

- [ ] 音视频输入具有统一序号、时间戳和背压策略；
- [ ] 动作执行期间感知不停止；
- [ ] 模型可以增量提出动作；
- [ ] 模型不能直接调用 OS 输入；
- [ ] 所有动作绑定 Session、Task、Generation、Model Epoch 和依据；
- [ ] Stop、新指令和接管能取消未派发动作；
- [ ] Stop 后旧代次不会产生新的真实派发；
- [ ] 已派发、已成功和效果未知严格区分；
- [ ] 审批绑定动作 Hash 和代次；
- [ ] 屏幕配置或焦点变化能使旧动作失效；
- [ ] Dispatching 崩溃后进入 Unknown，不自动重试；
- [ ] 所有队列有界并有溢出事件；
- [ ] 支持 Fake Model、Virtual Desktop 和确定性回放；
- [ ] 视觉反应测量终点为真实 OS 输入派发；
- [ ] 报告 P50/P95/P99、成功率和错误动作率；
- [ ] 模型可替换而无需重写动作核心；
- [ ] 原始音视频默认不持久化；
- [ ] 首版高风险与任意 Shell 默认禁止。

## 24. 后续演进边界

以下能力可以在核心稳定后加入，但不得破坏既有协议：

- 更高帧率和更低复制成本的视频输入；
- 本地全双工模型的上下文压缩与 KV Cache 管理；
- 更细粒度视觉区域关联；
- Accessibility Tree 与视频双通道定位；
- 多显示器、多窗口和跨应用任务；
- 远程 WebRTC 媒体传输；
- 多模型竞速和结果仲裁；
- 动作数据收集与监督微调；
- 安全沙箱和权限更小的独立执行 Broker；
- 面向研究的策略强化学习与任务级评估。

其中，模型侧 KV Cache、增量视觉编码和推测推理属于 Model Server 内部优化，不应侵入 Core 的动作正确性协议。

## 25. 推荐的首次实现切片

为了避免“大而全”导致核心迟迟无法验证，第一次编码只实现以下竖切：

```text
Fake Model
  → 固定视频帧输入
  → 生成一个 Click Proposal
  → Core 校验 Generation/Epoch/Frame
  → SQLite 写入 Action 和 Permit
  → Virtual Desktop 接收 Click
  → 产生动作后新帧
  → Core 标记 Succeeded
  → 保存并回放完整事件序列
```

随后立即加入两个反例：

1. Proposal 到达后、Permit 签发前发生 Stop，Virtual Desktop 不得收到 Click；
2. Dispatching 后模拟 Core 崩溃，恢复后动作必须为 Unknown，且不得再次点击。

这三个测试构成项目最原始、也最重要的架构骨架。此后接入真实模型、真实桌面和持续音视频，都是在已验证的正确性边界内扩展。

## 附录 A：关键时序——正常视觉动作

```mermaid
sequenceDiagram
    participant V as Video Pipeline
    participant M as Model Server
    participant C as Rust Core
    participant S as Storage
    participant E as Executor
    participant D as Desktop

    V->>C: FrameCaptured(frame_id, ts)
    C->>M: Frame(frame_id, epoch)
    M->>C: ActionProposal(frame_id, generation, epoch)
    C->>C: Schema/风险/焦点/过期/去重校验
    C->>S: Action + Permit + Dispatching 事务
    S-->>C: Persisted
    C->>E: DispatchPermit + ExecutableCommand
    E->>E: 最终 ControlGate 检查
    E->>D: OS Input
    D-->>E: DispatchReceipt
    E->>C: DispatchCompleted(ts)
    V->>C: PostFrameCaptured
    C->>M: PostActionObservation
    M->>C: Validation/NextProposal
    C->>S: Observation + Final State
```

## 附录 B：关键时序——用户接管

```mermaid
sequenceDiagram
    participant U as 用户
    participant C as Rust Core
    participant E as Executor
    participant M as Model Server
    participant UI as Desktop UI

    U->>C: Takeover/Stop
    C->>C: accepting_actions=false; generation+1
    C->>E: Revoke Pending Permits
    C->>M: Cancel Old Output
    C->>C: 取消未派发动作，保留已派发事实
    C->>UI: PausedByUser + 已执行副作用摘要
    Note over C: 恢复时必须重新采集关键帧
```

## 附录 C：术语

| 术语 | 含义 |
|---|---|
| Generation | 用户意图和控制代次 |
| Model Epoch | 模型连接及上下文可信代次 |
| Proposal | 模型提出的不可信动作建议 |
| Action | Core 校验后的内部动作对象 |
| DispatchPermit | Core 对一次具体 OS 派发的短期、一次性授权 |
| Dispatched | OS 输入调用已完成，不代表任务效果成功 |
| Observed | 已获得动作后的观察 |
| Unknown | 崩溃或接口语义导致无法确定是否产生副作用 |
| Keyframe | 因任务、动作、重连等事件必须保留和处理的同步帧 |
| Frame Age | 当前时间与帧采集时间之差 |
| Takeover | 用户主动输入或系统状态变化触发的人工优先控制 |
| Observe Only | 允许观察和语音，不允许真实桌面副作用的降级模式 |

——文档结束——

# omni-cua

> **跨五端（macOS / Windows / Linux / Android / iOS）实时视频流驱动的原子化 Computer Use 单点能力引擎（Rust Core）**

`omni-cua` 是一个纯粹、高内聚、可插拔的跨平台 Computer Use 核心组件。它摒弃传统“按需截屏 → 阻塞等待 → 单步点击”的回合制老架构，采用 **Rust 常驻硬件视频流采集 + 增量视觉加速体系 + 单一最短闭环主干 + 彻底原子化的系统扫描与动作执行层（`Action IR`）**，为上层 Agent、开发工具或自动化流水线提供极速、统一、可随时中断的跨五端 GUI 操控单点能力。

---

## 核心特性

* **平台支持**。五端共用协议和动作抽象。当前原生采集与输入驱动已接入 macOS，Windows、Linux、Android 和 iOS 的内置端点仍待接入。
* **单一最短主干闭环**：去除冗余双通道，以一条全异步主干贯穿「常驻硬件采流 → 增量门控 → 统一模型流 → SSE 边吐边执行与反馈」，端到端路径最短。
* **三层增量视觉加速体系**：
  * **L1（一期必做）**：端侧 30–60fps 硬件视频流 + 毫秒级瓦片差分跳过静止帧 + 关键帧与局部脏矩形裁剪（`dirty_rects`）；
  * **L2（一期必做）**：严格 Append-Only 会话结构，最大化命中大模型显存 **Prefix KV Cache**；
  * **L3（协议预留）**：随帧携带 `dirty_rects[]` + `is_keyframe`，无缝对接未来私有化模型的 **ViT Patch 级增量编码** 推理引擎。
* **彻底原子化的 `platform-action` 独立层**：
  * 内置 **`SystemScanner`**（纯只读探测默认浏览器、已装应用清单、前台窗口与多屏/DPI/旋转元数据），彻底消除模型“睁眼瞎猜应用名”；
  * 底层驱动收敛为 **13 个最小正交原子原语（`AtomOp`）**，通过纯函数组合器确定性展开单击、双击、长按、平滑拖拽、多指缩放、组合键、中文防 IME 粘贴等全部复杂操作；
  * 内置硬件级防卡键急停（`emergency_stop` 毫秒级自动补发所有按住键位的 `up`）。
* **默认同进程、随时可拆远端**：通过唯一窄边界 `DeviceNode` Trait 将设备端（采集 + 扫描 + 原子执行）与调度响应端（模型编排 + SSE）解耦；默认同进程零拷贝直连，按需可零改代码拆分为远端服务部署。
* **模型可插拔、云端本地无感兼容**：内置 **DeepSeek（`deepseek-flash`）** 与 **千问（`Qwen3-VL` / `Qwen3.8-Omni`）** 适配，支持任意 OpenAI-Compatible 视觉模型（BYOM），云端 API 与本地私有化推理服务配置级切换。

---

## 整体架构速览

```text
  [目标设备: macOS / Windows / Linux / Android(USB·LAN) / iOS(USB·LAN)]
           │  ▲
           │  │  ⑤ OS 原生极速执行（13 个正交原子原语 <10ms）
   ① 常驻硬件视频流（零阻塞）
           ▼  │
  ┌──────────────────────────────────────────────────────────────────────┐
  │ DeviceRuntime（跑在真机/模拟器宿主机）                                 │
  │   • capture-stream  : 5端硬件视频流采集 + L1 瓦片差分 + dirty_rects   │
  │   • platform-action : SystemScanner（扫App/环境）+ AtomOp 原子执行器  │
  └───────────────────────────────┬──────────────────────────────────────┘
                                  │  唯一解耦边界: DeviceNode Trait
                                  │  (默认同进程零拷贝 / 按需拆远端 WS·gRPC)
  ┌───────────────────────────────▼──────────────────────────────────────┐
  │ SessionBrain（可同进程，也可独立部署为远端服务）                         │
  │   • session-runtime : 单一最短主干 + Append-Only 保 L2 KV Cache + SSE │
  │   • model-transport : DeepSeek / 千问 / 用户自定义模型 (云端·本地透明) │
  └──────────────────────────────────────────────────────────────────────┘
                                  │
                  对外单点入口（Rust SDK / HTTP+SSE / MCP）
```

---

## 文档索引

| 文档 | 内容说明 |
| :--- | :--- |
| [docs/00-knowledge-governance.md](docs/00-knowledge-governance.md) | **知识权威分层治理规范（K0–K4）**：单向权威约束、文档元数据与跨层变更门禁。 |
| [docs/01-architecture-design.md](docs/01-architecture-design.md) | **系统架构设计文档（v1.1 定稿）**：完整背景、一期范围与非目标、双模式部署边界、三层增量视觉加速原理（含 KV Cache 与 ViT Patch 增量拆解）、独立 `platform-action` 与 13 原语原子化设计、五端 OS 级底层实现细节、连接层解耦契约、模型适配与 SSE 协议。 |
| [docs/02-e2e-test-plan.md](docs/02-e2e-test-plan.md) | **用户端端到端（E2E）测试用例集（v1.1 定稿）**：覆盖五端核心闭环、L1 增量门控与 L2 KV Cache 命中、多屏 DPI 与横竖屏坐标精度、三模型零代码切换、毫秒级急停、同进程/远端部署等价性、纯原子组合、画板连续轨迹绘制、交互式长会话/受限上下文压缩及途中干预的 22 条端到端验收用例及量化标准。 |
| [docs/03-engineering-harness.md](docs/03-engineering-harness.md) | **工程防回归 Harness 与故障切面规范**：6 层机械防线、零开销 `failpoints`、依赖图分层验证（T0–T3）、反 God-File 门禁与独立 Red-Team 审查。 |
| [docs/BACKLOG.md](docs/BACKLOG.md) | **演进想法池（K4）**：记录二期候选与非阻塞优化点。 |

---

## 一期边界与后续演进路线

### 一期范围（Current Milestone — Architecture Frozen）
* macOS 支持同进程与独立设备服务两种模式。未接入驱动的端点返回 `501 UNSUPPORTED_ON_PLATFORM`。
* [22 条 E2E 用例](docs/02-e2e-test-plan.md)是五端验收目标。当前真机套件在同一台 Mac 上验证原生输入、录屏、急停、断连、会话续接和改向。跨主机网络和其他平台需单独验收。

### 用户端测试

三个入口各自构建并运行真实二进制。加 `--list` 可以只列出本层测试。结果按层写入 `runs/<UTC 时间>-<层名>.json`，分母是本次选中的测试条数。未跑完的条目标为 `incomplete`，空套件或失败返回非零退出码。三层不合并计算通过率，也不代表代码行覆盖率。

| 层次 | 命令 | 验证范围 |
| --- | --- | --- |
| 工程回归 | `python3 scripts/test-e2e.py regression` | 默认黑盒套件，含模拟设备、模型响应与离线验收反例 |
| 真机动作 | `python3 scripts/test-e2e.py device` | macOS 真实键鼠、录屏、急停和断连，动作由工程代码或流式测试服务提供 |
| 真实用户路径 | `python3 scripts/test-e2e.py user --provider ollama --model qwen3-vl:8b` | macOS 真机和真实模型，逐项对照界面与 HTTP/SSE 回执 |

真机测试需要装有 Swift、已解锁且空闲的 Mac，以及录屏和辅助功能权限。请使用专用测试桌面。真实用户路径由 Runtime 直接连接指定模型，发送产品实际采集的画面和设备信息，执行模型生成的动作。没有测试代理、额外遮罩、动作白名单或提示词改写。选择 DeepSeek 会向云端发送这些信息，密钥只从 `DEEPSEEK_API_KEY` 环境变量读取。

```bash
python3 scripts/test-e2e.py user --list
python3 scripts/test-e2e.py user --provider ollama --model qwen3-vl:8b --case 18
python3 scripts/test-e2e.py user --provider deepseek --model deepseek-flash --case 01
```

省略 `--case` 会串行运行下列五项。脚本只在 `user` 层启用 `user-e2e`，该特性依赖 `live-device` 和 `live-model`。CI 编译检查真机路径，日常回归不启动桌面或真实模型。

- **01 浏览器**。要求 Retina 2x，已安装的浏览器仅限 Safari 或 Arc，默认浏览器须在扫描清单内。通过浏览器的 Apple Events 脚本接口只读核对地址与滚动位置。权限不足、无可滚动距离或无法确认到底均不会通过。脚本不修改浏览器设置。
- **08 流式输入**。用空白 AppKit 编辑器核对三行内容和每一行末尾的回车事件。逐条记录客户端 SSE 到达时间，并与首批动作对应模型流最后一块的接收时间比较。运行包含 08 的用户套件时，如未指定 `OMNI_CUA_TRACE_DIR`，脚本仅为 08 用私有临时目录记录调用并在退出时清理。
- **11 计算器**。初始显示不能已有 46。模型自行探测应用，最后由 macOS 辅助功能读取前台计算器的表达式与结果。
- **16 网页滑块**。计划未固定逐字指令，两个模式使用同一条任务「在当前网页的名称输入框里填入“测试”，再将进度滑块从20%平滑拖到80%。确认文字和滑块值后结束。」同机两进程只覆盖回环链路。核对 WebKit 收到的文字、同批次内的单次拖动、连续进度和两端 SSE 事件顺序。此页面将单步跳变超过 15 个百分点视为不连续。
- **18 画圆**。准备空白画板，按真实收到的单笔点列核对样本数、闭合、比例、半径波动和绕行情况。另要求圆度（4π × 面积 ÷ 周长²）至少为 0.95，避免把沿方形边缘采样的轨迹算作圆。只在其他应用中绘图时，本画板没有可验收的轨迹。

01、08、11、18 的目标直接从[验收计划](docs/02-e2e-test-plan.md)读取。另保留两条受控 Ollama 专项诊断，使用 `OMNI_CUA_OLLAMA_MODEL` 和受限的结构化输出，单独运行，不计入真实用户路径。

```bash
cargo build -p omni-cua-runtime -p omni-cua-node-server
cargo test -p omni-cua-harness-tests --features live-device,live-model --test acceptance_blackbox live_macos::vision -- --test-threads=1 --nocapture
```

### Runtime 原生工具

在创建会话的 `model` 对象中设置 `"native_tools": true`。本分支的 DeepSeek 用户回归已开启。首条消息是固定行为规则，第二条是只读的初始设备快照，第三条保留用户原文。应用和屏幕变化仅作为后续观测追加。工具坐标与 CLI 一样采用相对当前截图的 0 到 1。通过 `omni-cua commands` 和 `omni-cua skill pointer` 可检查可用操作和技能说明。

原生接口要求模型支持图片、函数调用与按 ID 回传。一次只执行一个动作批次，可同时提出多个独立查询。流式接口等待 `finish_reason=tool_calls`，拒绝执行普通文本和未封口参数。流中断后先核实设备状态，不自动重放。未开启时保留文本模型的行式协议，适用于仅支持图像和文本流的 BYOM。两种协议共用同一个任务循环和设备执行器，会话中不会自动切换协议。

原生工具模式下，模型提出完成申请后，Runtime 先检查目标版本、画面和动作回执。界面操作需要回执后有变化的画面。明确要求一笔或平滑拖动时，还要核对单次按下、移动节拍和释放。随后，同一模型在新上下文中只读核验目标、设备证据和最后一帧，不接收执行模型的结论。核验不通过或证据不足会返回失败。单独设置剪贴板为指定字面值时，直接校验设备读回。演练模式不证明设备状态。视觉核验可能误判，接收端实际采样仍须外部验收。

### 本机调用记录

在启动 Runtime 前显式设置 `OMNI_CUA_TRACE_DIR="$PWD/runs/private"`。每项任务有独立目录，`events.jsonl` 按时间记录已脱敏的任务事件、动作、回执、用量和终态。`turn-001/` 等子目录保存实际发送的 `request.json`、接收的 `response.sse` 或 `response.json`。`meta.json` 记录 HTTP 状态、每块数据相对开始的微秒数与字节数、最后一块数据的接收时间（Unix 微秒），以及记录是否完整。流式请求记录到消费结束，截断或取消时只保留已收到的部分。

默认关闭。只在自有私密目录短时开启，检查后删除。内容可能包含整屏图像、应用列表、剪贴板和用户输入。Unix 任务目录权限为 0700，文件为 0600，其他平台请预先限制父目录访问。不会采集请求头或请求 URL。公开错误事件仅包含上游 HTTP 状态，隐藏错误正文。检测到密钥则不保存对应正文，标记为 `withheld`。单份正文超过 32 MiB 或响应超过 65536 块时标记为 `too_large`。普通性能日志继续由 `OMNI_CUA_TRACE_FILE` 单独控制。

### 明确非目标 / 后续期规划（Phase 2+）
* ⏳ **移动端连接层基础设施**（USB 热插拔守护、局域网 mDNS 自动发现、自动重连池、配对鉴权管理）；
* ⏳ **手机脱离电脑独立运行方案**（纯端侧/外设形态）；
* ⏳ **L3 私有化 ViT Patch 级增量推理引擎**（复用一期已预留的 `dirty_rects` + `is_keyframe` 协议）；
* 🚫 **明确不纳入本组件职责**：环境并行调度、虚拟机/容器快照重置、回归测试编排与补偿系统（归属上层平台调用本单点能力）。

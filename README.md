# omni-cua

> **跨五端（macOS / Windows / Linux / Android / iOS）实时视频流驱动的原子化 Computer Use 单点能力引擎（Rust Core）**

`omni-cua` 是一个纯粹、高内聚、可插拔的跨平台 Computer Use 核心组件。它摒弃传统“按需截屏 → 阻塞等待 → 单步点击”的回合制老架构，采用 **Rust 常驻硬件视频流采集 + 增量视觉加速体系 + 单一最短闭环主干 + 彻底原子化的系统扫描与动作执行层（`Action IR`）**，为上层 Agent、开发工具或自动化流水线提供极速、统一、可随时中断的跨五端 GUI 操控单点能力。

---

## 核心特性

* **五端统一覆盖**：一套标准抽象统一驱动 **macOS、Windows、Linux（X11 / Wayland）、Android（USB / 局域网 `scrcpy`）、iOS（USB / 局域网 `WDA`）**。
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
* ✅ 完成 `omni-cua` 四模块 Rust Workspace 架构、核心 Trait 与五端采集/扫描/原子执行通用能力；
* ✅ Android（USB / 局域网 `scrcpy`）与 iOS（USB / 局域网 `WDA`）直连已就绪 `DeviceEndpoint` 完成通用操控与采流；
* ✅ 内置 DeepSeek + 千问 + BYOM 模型适配，跑通全部 22 条用户端 E2E 验收用例。

### 明确非目标 / 后续期规划（Phase 2+）
* ⏳ **移动端连接层基础设施**（USB 热插拔守护、局域网 mDNS 自动发现、自动重连池、配对鉴权管理）；
* ⏳ **手机脱离电脑独立运行方案**（纯端侧/外设形态）；
* ⏳ **L3 私有化 ViT Patch 级增量推理引擎**（复用一期已预留的 `dirty_rects` + `is_keyframe` 协议）；
* 🚫 **明确不纳入本组件职责**：环境并行调度、虚拟机/容器快照重置、回归测试编排与补偿系统（归属上层平台调用本单点能力）。

## 许可证

本项目采用 [MIT + NO CLAUDE License（MITNC-1.0）](LICENSE)。第 2 条规定了对 Anthropic 及相关主体的授权限制。再分发和衍生作品须保留这些限制。

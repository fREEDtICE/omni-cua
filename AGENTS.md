# AGENTS.md — omni-cua

跨五端（macOS / Windows / Linux / Android / iOS）实时视频流驱动的原子化 Computer Use 单点能力引擎（Rust Workspace，`v1.1` 架构基线）。

## 1. 文档与代码索引（按任务按需读取，勿一次全读）

| 你要做什么 | 先读哪里 |
| :--- | :--- |
| 了解 K0–K4 知识权威分层、单向约束与冲突仲裁铁律 | `docs/00-knowledge-governance.md` |
| 理解整体架构、双模式部署（`DeviceNode`）、L1–L3 增量视觉、`13 原语 AtomOp`、五端技术矩阵与 SSE 协议 | `docs/01-architecture-design.md` |
| 核对 22 条用户端端到端验收用例（`E2E-01`~`E2E-22`）与量化基准 | `docs/02-e2e-test-plan.md` |
| 了解 6 层机械防回归防线、零开销 `failpoints`、依赖图增量验证、反膨胀门禁与 GC Wave | `docs/03-engineering-harness.md` |
| 提 PR 前高危面自检与独立零共享上下文对抗审查流程 | `.agents/skills/omni-cua-pr-gate/SKILL.md` |
| 项目总览与一期边界 | `README.md` |

> Cargo Workspace 目录分工：`crates/omni-cua-failpoints`（零开销故障切面）· `crates/omni-cua-protocol`（K2 零 OS/网络依赖纯类型）· `crates/omni-cua-capture`（五端采流 + L1 瓦片差分）· `crates/omni-cua-action`（独立层：`SystemScanner` + `CoordMapper` + 13 原语 + `ActiveState` + `AtomComposer`）· `crates/omni-cua-model`（DeepSeek/Qwen/BYOM 薄适配）· `crates/omni-cua-node-server`（远端 `DeviceNode` 服务端）· `crates/omni-cua-runtime`（单一闭环主干 + HTTP/SSE/MCP/CLI）· `crates/omni-cua-harness-tests`（受保护防回归套件）。

## 2. 不可违背的核心准则

0. **K0–K4 知识单向权威（严禁实现倒逼底层）**：
   本仓按 `K0 → K1 → K2（含 docs/02、crates/omni-cua-protocol、contracts/）→ K3 → K4` 分层。代码与底层冲突时一律以底层为准，**绝对禁止因漏实现或测试挂掉反向修改 K0–K2 凑绿灯**；确需演进底层必须先停下上报并拆为独立底层 PR（由 `scripts/check-knowledge-layers.sh` 机械拦截）。
1. **单点能力边界与双模式解耦**：
   - 坚守“纯粹单点能力”定位，严禁引入环境并发调度、VM 快照重置、回归编排等越界职责；
   - 设备端（`capture` + `action`）与调度端（`runtime` + `model`）只能通过唯一窄边界 `DeviceNode` Trait（批量透传 `Vec<AtomOp>`）通信，确保同进程 `LocalDeviceNode` 与远端 `RemoteDeviceNode` 行为等价。
2. **Rust 工程、依赖边界与 `unsafe` 红线**：
   - 全栈强制 `rustls`，**严禁引入 `openssl-sys` / `openssl` / `native-tls`**；
   - 严格遵守 Crate 依赖隔离（`scripts/check-arch-deps.py` 机械校验）：`protocol` 零 OS/网络依赖、`action` 零 `capture`/`model` 依赖、`capture` 零 `action`/`model` 依赖、`model` 零 `capture`/`action` 依赖；
   - 生产代码禁止 `.unwrap()` / `.expect()` / `panic!` / 跨 `.await` 持同步锁 / 私加 `#[allow|expect(clippy::...)]`；
   - `protocol`/`model`/`runtime`/`node-server` 永久 `unsafe_code = "forbid"`；OS FFI 仅允许隔离在 `capture`/`action` 专用 `ffi` 模块内并逐块写明 `// SAFETY:`（`clippy::undocumented_unsafe_blocks = "deny"`）。
3. **领域核心硬不变量**：
   - **L1 静止门控与模型判停**：空闲静止期无效模型请求为 `0`。动作执行后等待画面稳定，将观测和回执交给模型判断进展。连续 `max_stagnant_steps` 轮画面重复只提醒一次。模型明确报告受阻时返回 `task_stagnated`，步数或时间超限返回 `task_failed`。严禁仅凭回执或画面变化率判定完成。
   - **L2 Prefix KV Cache Append-Only 铁律**：静态前缀 `[System Prompt + AtomOp 语法 + 初始 DeviceProfile]` 永久不可变、严禁写入动态时间戳或实时窗口标题；新帧/事件/回执只能追加到末尾；
   - **13 原语正交性与防卡键急停**：底层五端 Driver 只实现 13 个 `AtomOp`，复合动作一律经公共 `AtomComposer` 确定性展开；任何报错、异步取消或 `emergency_stop()` 路径必须在 `<50ms` 内按 `ActiveState` 补发全部 `KeyUp`/`PointerUp`，绝对 0 卡键；
   - **归一化坐标与多屏/DPI/旋转精度**：上层统一 `[0.0, 1.0]` 归一化坐标，经 `CoordMapper` 精确处理 Retina 2x/3x、Windows 虚拟桌面 `0..65535` 与 DPI、负坐标副屏及移动端旋转；
   - **Android 极速通道红线**：**严禁回退使用慢速 `adb shell input`**（机械门禁直接拦截）；
   - **SSE 显式终态铁律**：每条任务流必以 `task_completed` / `task_failed` / `task_cancelled` / `task_stagnated` 之一结束，严禁静默 EOF；
   - **凭据安全**：模型 API Key 仅通过环境变量读取，严禁写入日志、SSE 事件、测试夹具或被 Git 追踪。
4. **防回归、反假绿、拆单与反膨胀红线**：
   - **1 Wave = 1 小 PR**：底座重构、单端能力与排障严格拆单；
   - **修 Bug 先红后绿 & 严禁假绿**：严禁未授权删改 `tests/` 断言、添加 `#[ignore]`、或在测试中写条件提前 `return` 软跳过；真机/真模型测试必须经显式 Cargo Feature（如 `--features live-device`）物理隔离；
   - **黑盒端到端真实性**：`tests/acceptance/` 严禁引用内部引擎 crate，必须通过真实二进制/外部接口验证真实输出，并显式对应 `docs/02-e2e-test-plan.md` 中的 `E2E-01`~`E2E-22`；
   - **反膨胀与周期性 GC Wave（Garbage Collection）**：遵守 `scripts/check-anti-bloat.py`（硬字符上限：`AGENTS.md ≤ 5500`、`omni-cua-pr-gate/SKILL.md ≤ 8000`；单文件：生产 ≤ 800L / 测试 ≤ 1000L / 脚本 ≤ 500L；单函数：测试 ≤ 200L / 生产 ≤ 150L；禁止新增零调用 `pub fn`、同 PR 新旧双轨并存与篡改 `anti-bloat-baseline.json`）；每完成 **3–4 个功能 Wave**（或阶段收口前）专设 1 个 **垃圾回收与收敛 Wave（`gc-wave`）**，明确授权清冗余/合夹具及零新功能的小规模内部结构收敛，硬验收目标为**零新业务功能 + 同等覆盖率下净不膨胀（`deletions >= additions`）**。

## 3. 改动前与完成前检查

- **改动前**：按索引读对应文档，并对照 `.agents/skills/omni-cua-pr-gate/SKILL.md` Step 0 自检高危面。
- **开发循环中（T0/T1 快速增量回归）**：
  ```bash
  bash scripts/verify-fast.sh
  ```
- **编码完成与推 PR 前（T2 全量机械门禁，必须零 Warning 退出码 0）**：
  ```bash
  bash scripts/verify-all.sh
  ```
- **独立对抗审查、2 轮重设计熔断与透明汇报**：
  - 机械门禁归零后，按 `.agents/skills/omni-cua-pr-gate/SKILL.md` 启动零共享上下文独立 Red-Team Reviewer；若在架构/并发/状态机/FFI 边界**连续 `BLOCK` 达第 2 轮**，须触发 `STOP_AND_REDESIGN` 推倒简化抽象，严禁补丁叠补丁；
  - 汇报时必须分列「① 已实际执行的命令、测试套件与条数」「② 本环境未覆盖的平台/真机路径与接管方（CI job / 手工真机验收）」及「③ Red-Team 轮次与结论」，禁止笼统宣称“全绿”。

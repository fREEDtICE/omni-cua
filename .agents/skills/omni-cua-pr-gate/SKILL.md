---
name: omni-cua-pr-gate
description: >-
  Run omni-cua high-risk surface baseline checks, tiered mechanical anti-regression verification,
  zero-shared-context Red-Team review tailored to cross-platform CUA invariants (OS FFI safety,
  multi-monitor/DPI/rotation CoordMapper, ActiveState zero-stuck-keys, L2 Prefix KV Cache
  immutability, SSE terminal events, Local/Remote DeviceNode parity), sibling sweep after fixes,
  and transparent coverage-boundary reporting before pushing any PR.
---

# omni-cua Pre-PR Gate & Red-Team Review Runbook

职责明确分层：**一切可机械校验的项全部下沉到本地脚本与 CI**；Red-Team Reviewer 零共享编码上下文，专注架构、并发、OS FFI、安全与端到端语义对抗。

## Step 0: 高危面基线核对（动工前避坑 / 提 PR 前自检）

先锁定本次变更依赖的 **K0–K2 基准文档与契约**（`docs/00`–`03`、`crates/omni-cua-protocol`、`contracts/`）为只读边界，再对照涉及的高危面逐项核对：

- **OS FFI / 平台原生接口面（`omni-cua-capture` / `omni-cua-action`）**：
  - 任何 `unsafe` 仅允许位于隔离的 `ffi` 子模块，且每处具备清晰 `// SAFETY:` 证明（指针有效性、生命周期、线程安全、错误处理）；
  - 权限缺失或 OS API 返回失败必须结构化上报，严禁静默吞错或 Panic；
  - Android 严禁回退 `adb shell input`。
- **坐标与几何换算面（`CoordMapper` / `DisplayInfo`）**：
  - 全面覆盖 Retina 2x/3x（macOS 抓屏物理像素 vs `CGEvent` 逻辑点；iOS WDA 逻辑点）、Windows `PER_MONITOR_AWARE_V2` 与 `0..65535` 虚拟桌面坐标、副屏负坐标（`origin_x < 0`）、移动端 0/90/180/270° 旋转；
  - `NaN`/`Inf`/越界坐标及零宽高屏幕必有确定性防御，不溢出不 Panic。
- **异步取消、防卡键与资源清理面（`ActiveState` / `emergency_stop`）**：
  - 跨 `.await` 持有的按住键位、指针、采集流、Socket/进程句柄必须在获取当行绑定 `Drop` / 急停清理路径；
  - `tokio::select!` 取消分支保证 Cancellation Safety；`emergency_stop()` 须在 `<50ms` 内清队列并补发所有 `KeyUp`/`PointerUp`；
  - 严禁跨 `.await` 持同步锁。
- **L1 增量门控 & L2 Prefix KV Cache 面（`TileDiffGate` / `AppendOnlySession`）**：
  - 静态前缀严禁混入动态时间戳、实时前台窗口标题或易变字段；历史消息严格 Append-Only（前缀哈希不可变）；
  - 静止画面不触发无效模型请求；连续 `max_stagnant_steps` 零变化必发 `task_stagnated`（严禁误报 `task_completed`）。
- **流式传输、SSE 终态与双模式等价面（`ModelTransport` / `DeviceNode` / `runtime`）**：
  - 每条任务 SSE 流无论正常、失败、取消、断连还是停滞，必发出且仅发出 1 条明确终态事件，严禁静默 EOF；
  - `LocalDeviceNode` 与 `RemoteDeviceNode` 统一透传 `Vec<AtomOp>` 批次，错误码与行为等价；
  - 模型 API Key 仅经环境变量读取，严禁进入日志、SSE、错误回执或快照。
- **测试诚实度与模块化面**：
  - 严禁新增 `#[ignore]`、条件提前 `return` 软跳过、或绕过真实入口手造内部对象冒充 E2E；
  - 新增文件与改动文件满足 `scripts/check-file-size.py` 粒度阈值，拒绝 God File。

## Step 1: 拆单体积与职责纯度自检

1. 检查 `git diff --stat origin/main...HEAD`：确认单 PR 只覆盖 1 个 Wave（或 1 个纯底座重构 / 1 个独立 Bugfix），不混杂排障顺手改业务。
2. 检查 K0–K4 层级归属：纯 K3 PR 不得顺手改动 `docs/00`–`03`、`crates/omni-cua-protocol/` 或 `contracts/`。

## Step 2: 全量机械门禁（零 Warning 归零）

编码中用 `bash scripts/verify-fast.sh` 快速迭代；进入 Red-Team 前必须跑通全量门禁且退出码为 0：

```bash
bash scripts/verify-all.sh
```

Commit 后、Push 前，再对 `origin/main` 复核一次差量门禁（防止工作区绿、提交后 CI 红）：

```bash
bash scripts/check-anti-cheat.sh origin/main
bash scripts/check-knowledge-layers.sh origin/main
python3 scripts/check-file-size.py
```

## Step 3: 零共享上下文独立对抗审查（Red-Team Reviewer）

启动零共享编码上下文的只读子代理（Role: `Red-Team PR Reviewer`），**不传编码推导过程**，仅提供：
1. `AGENTS.md` 及本次触及的 `docs/01`–`03` 对应章节；
2. `git diff origin/main` 与 `git status --short`（含 untracked 文件）；
3. **客观范围清单（3 项事实）**：① 当前 Wave 与目标 `E2E-XX` 用例边界；② 知识层级属性（纯 K3 / 独立 K2）；③ 本地已通过的 Step 2 门禁清单。

**调用链穿透要求**：对 diff 中新增/修改的每个公共入口、Trait 实现、FFI 边界或异步任务，向上/向下至少多读 1 跳（caller & callee）后再定性；定性任何 `BLOCK` 前必须确认外层边界（Newtype/类型约束/调用方）确实未拦截。

### 必查 7 条硬红线
0. **知识层级倒挂（K0–K4）**：是否存在为迁就 K3 实现而削弱/倒改 K0–K2 契约或验收标准？
1. **架构与依赖越界**：是否破坏 `DeviceNode` 窄边界、污染独立层（`protocol`/`action`/`capture`/`model`）、或引入单点能力之外的越界平台职责？
2. **OS FFI / 坐标 / 急停安全**：是否存在缺少或站不住脚的 `// SAFETY:`、DPI/负坐标/旋转换算缺陷、跨 `.await` 取消导致卡键或资源泄漏、或偷偷回退 `adb shell input`？
3. **L1/L2 与流式终态不变量**：是否存在破坏 Append-Only 前缀哈希、静止期漏发请求、停滞误报 `task_completed`、或 SSE 静默结束？
4. **凭据与默认路径诚实度**：是否存在 API Key 进日志/SSE/错误文本、或未连接设备/未配置模型却返回假成功？
5. **反假绿与真实端到端语义**：是否存在软跳过、弱化断言、绕入口造假对象，或仅测状态码忽略真实动作/画面/事件语义？
6. **模块膨胀与拆单纪律**：是否存在超出 Wave 范围的改动或把多职责塞进超大单文件？

### 裁决协议与反误报铁律
单轮结论仅允许 **`PASS`** 或 **`BLOCK`**，无“带病放行”通道：
1. **3 类非法 `BLOCK` 禁区**：
   - 明确属于后续 Wave / Phase 2（见 `README.md` 与 `docs/01` §1.2）的能力缺口 → 标 `OUT_OF_SCOPE`（记入 `docs/BACKLOG.md`）；
   - 在纯 K3 PR 中诱导顺手改 K0–K2（若确属底层矛盾，标 `K2_EVOLUTION_REQUIRED` 暂停编码上报拆独立 PR）；
   - 找不到文档依据也构造不出具体失效路径的纯风格偏好。
2. **四要素证据格式（Evidence-or-Drop）**：每条 `BLOCK` 必须同时给出：① 精确 `file:line` 与原文摘录；② 违背的规范条文或失效模型；③ 具体触发输入/并发时序；④ 最小复现方式。缺任一项仅标 `QUESTION`。
3. **核查证明单（禁止空口 `PASS`）**：
   ```markdown
   审查对象：Wave / 受审 SHA（或基线 + 工作区补丁）
   红线核查：实际读过的 file:line（含 caller/callee）→ 对应红线与结论
   执行记录 [编号]：来源（实跑 / 提交方 / CI）；命令或 CI job；套件、条数与结果（未跑写「未跑」）
   E2E 覆盖卡：推进或闭环的 E2E-XX（见 docs/02）→ 本次证据实际覆盖的边界（单测/集成/黑盒/真机）
   输入→输出数据流：入口输入 → 转换/编排 → 执行/模型边界 → 最终事件/设备状态（附 file:line 与实跑/源码标注）
   未覆盖边界：缺失平台/真机/模型路径及接管方
   ```
4. **`BLOCK` 的 4 条唯一合法出口（1 轮反证闭环 + 僵持升人工）**：
   - **`FIXED`**：先写复现测试看红（Red），修复转绿（Green），执行下方同类横扫与 Step 2，再复审至 `PASS`；
   - **`DISMISSED_FALSE_POSITIVE`**：构造精确《反证包》（上游拦截 `file:line`/类型约束/命令输出）交原 Reviewer 做且仅做 1 轮复核，获显式撤回方生效；
   - **`OUT_OF_SCOPE_LOGGED`**：引用 `docs/01` §1.2 或 `README.md` 边界经 Reviewer 1 轮确认后记入 `docs/BACKLOG.md`；
   - **`DISPUTED` / `K2_EVOLUTION_REQUIRED`**：1 轮复核仍分歧或属底层规范冲突时，停止推送，并排呈现双方锚点交用户裁决。

### 修复 `BLOCK` 后的同类横扫（Sibling Sweep）
每修完 1 条证实的 `BLOCK`：
1. 用 `rg` 横扫全仓兄弟平台/驱动/枚举分支（例如修 macOS `CoordMapper` 必扫 Win/Linux/Android/iOS；修 DeepSeek 适配必扫 Qwen/BYOM；修 `LocalDeviceNode` 必扫 `RemoteDeviceNode`）；
2. 重跑 `bash scripts/verify-all.sh` 确认零告警后再提交复审。

## Step 4: 透明边界汇报模板

向用户汇报 PR 就绪状态时，分三段清晰输出（禁止笼统宣称“全绿”）：
1. **已实际执行且通过的门禁**：精确命令、套件与通过条数（仅计本次受审版本）；
2. **本环境未覆盖的路径与接管方**：如未在本地运行的 Windows/Linux/Android/iOS 真机或 `--features live-device` / `--features live-model` 路径，指明由哪个 CI job 或人工真机验收接管；
3. **Red-Team 独立审查结论**：最终状态 + 核查证明单 + `FIXED` / `DISMISSED_FALSE_POSITIVE` / `OUT_OF_SCOPE_LOGGED` / `DISPUTED` 逐项清单。

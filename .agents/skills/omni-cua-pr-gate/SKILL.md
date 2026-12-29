---
name: omni-cua-pr-gate
description: >-
  Run omni-cua high-risk surface baseline checks, tiered mechanical anti-regression & anti-bloat
  verification, zero-shared-context Red-Team review (with 2-round stop-and-redesign fuse &
  GC Wave protocol) tailored to cross-platform CUA invariants, sibling sweep, and
  transparent coverage-boundary reporting before pushing any PR.
---

# omni-cua Pre-PR Gate & Red-Team Review Runbook

职责明确分层：**确定性规则全部下沉到本地脚本与 CI**；Red-Team 零共享编码上下文，专注架构、并发、OS FFI、安全、反膨胀与端到端语义对抗。本文受 `scripts/check-anti-bloat.py` 硬字符上限约束（`≤ 8,000` 字符），严禁打补丁式追加，须提纯重写或下沉脚本。

## Step 0: 高危面基线核对（动工前避坑 / 提 PR 前自检）

锁定本次依赖的 **K0–K2 基准文档与契约**（`docs/00`–`03`、`crates/omni-cua-protocol`、`contracts/`）为只读边界，对照涉及高危面核对：
- **OS FFI / 平台驱动（`capture` / `action`）**：`unsafe` 仅限隔离的 `ffi` 子模块并逐块写明 `// SAFETY:`；权限缺失或 OS 报错结构化上报禁静默吞错/Panic；Android 严禁回退 `adb shell input`。
- **坐标与几何（`CoordMapper` / `DisplayInfo`）**：覆盖 Retina 2x/3x、Windows `PER_MONITOR_AWARE_V2` 物理虚拟桌面 `0..65535`、副屏负坐标（`origin_x < 0`）、移动端 0/90/180/270° 正立方向一致性；防御 `NaN`/`Inf`/越界与零宽高。
- **异步取消与防卡键（`ActiveState` / `emergency_stop`）**：跨 `.await` 持有的键位/指针/流/句柄在获取当行绑定 `Drop` 与急停清理；`tokio::select!` 保证 Cancellation Safety；`emergency_stop()` 在 `<50ms` 内按 `ActiveState` 补发全部 `KeyUp`/`PointerUp`；严禁跨 `.await` 持同步锁。
- **L1/L2 增量视觉与停滞（`TileDiffGate` / `AppendOnlySession`）**：静态前缀禁含时间戳或实时窗口标题，严格 Append-Only；空闲静止期零无效请求。按 E2E-14 核对动作后反馈，连续 `max_stagnant_steps` 轮画面重复只提醒一次。模型明确报告受阻时返回 `task_stagnated`，步数或时间超限返回 `task_failed`。
- **流式终态、双模式等价与凭据（`ModelTransport` / `DeviceNode` / `runtime`）**：每条 SSE 流必发且仅发 1 条明确终态禁静默 EOF；`LocalDeviceNode` 与 `RemoteDeviceNode` 行为等价；API Key 仅读环境变量并在日志/SSE/错误文本中按前缀与 `api_key_env` 精确值双重脱敏。
- **反假绿与反膨胀**：禁 `#[ignore]`、软跳过、绕入口伪造 E2E；遵守 `scripts/check-anti-bloat.py` 全部阈值与单轨替换纪律。

## Step 1: 拆单体积、知识层与 Wave 类型自检

先核对实际合入分支。已有 PR 以 GitHub 的目标分支为准，新 PR 使用计划合入的分支。先 `git fetch origin`，再设置 `export BASE_REF=origin/<目标分支>`。本地也可用 `git config "branch.$(git branch --show-current).gh-merge-base" <目标分支>` 保存分支名（不含 `origin/`）。

GitHub PR 使用事件目标。本地按脚本首个参数、`BASE_REF`、当前分支的 `gh-merge-base`、`origin/main` 依次取值。不要把功能分支自己的推送目标当作合入分支。基线缺失或无共同祖先时补齐引用与历史再验证。集成分支最终合入主线时须显式使用 `origin/main` 复核累计差异。

运行 `base=$(bash scripts/resolve-gate-base.sh) && git diff --stat "$base" HEAD` 确认：
1. **单 Wave 纯度**：仅含 1 个功能 Wave / 1 个底座重构 / 1 个独立 Bugfix / 1 个 **垃圾回收与收敛 Wave（GC Wave）**，严禁把排障与业务职责混单。
2. **K0–K2 只读边界**：纯 K3 PR 严禁反向改动 `docs/00`–`03`、`AGENTS.md`、`crates/omni-cua-protocol/` 或 `contracts/`。
3. **GC Wave 授权边界（PR 标 `gc-wave` / 本地 `GC_WAVE=1`）**：授权 **Sweep（清冗余）+ Compact（零新功能的小规模内部架构收敛）**——删除死分支/旧层、合并重复夹具、瘦身大文件、收紧内部边界、压降 `anti-bloat-baseline.json` 与提纯 K3 文档；硬目标为**同等覆盖率下净不膨胀（`deletions >= additions`）且零新增外部业务功能**；若合并/退役受保护测试，Step 3 必须附《覆盖率等价证明单》。

## Step 2: 全量机械门禁（零 Warning 归零）

开发循环跑 `bash scripts/verify-fast.sh`；送入 Red-Team 前必须跑通 T2 全量门禁：

```bash
bash scripts/verify-all.sh
```

Commit 后、Push 前，刷新实际目标分支并复核差量门禁。GC Wave 设置 `GC_WAVE=1` 或在反膨胀检查中追加 `--gc-wave`，脚本同时检查实际目标和 `origin/main`，缺少主线引用时须先获取。若比较基线或受审内容变化，重新验证与审查。

```bash
git fetch origin
resolved=$(bash scripts/resolve-gate-base.sh --with-target) || exit 1
base=${resolved%% *}
export GATE_TARGET="${resolved#* }"
bash scripts/check-anti-cheat.sh "$base"
python3 scripts/check-anti-bloat.py --base "$base"
bash scripts/check-knowledge-layers.sh "$base"
```

## Step 3: 零共享上下文独立对抗审查（Red-Team Reviewer）

启动零共享编码上下文只读子代理（Role: `Red-Team PR Reviewer`），**不传编码推理过程**，仅提供：
1. `AGENTS.md` 及触及的 `docs/01`–`03` 章节；
2. 实际目标分支及比较基线，`git diff "$base"` 与 `git status --short`（含 untracked）；
3. **Scope Fact Sheet（零推理污染）**：① Wave 编号/类型（常规 Wave 或 `GC Wave`）与目标 `E2E-XX`；② 知识层级属性；③ Step 2 已过门禁；④ **当前审查轮次（`R1` / `R2` / `Redesign-R1`）**。

**调用链穿透**：对新增/修改的公共入口、Trait 实现、FFI 或异步任务向上/向下至少多读 1 跳（caller & callee）；定性 `BLOCK` 前须确认外层边界（Newtype/类型/调用方）未拦截。

### 必查 8 条硬红线（0–7）
0. **知识层级倒挂（K0–K4）**：严禁为迁就 K3 削弱/倒改 K0–K2 契约或验收标准。
1. **架构与依赖越界**：禁破坏 `DeviceNode` 窄边界、污染独立层（`protocol`/`action`/`capture`/`model`）或引入越界平台职责。
2. **OS FFI / 坐标 / 急停安全**：禁缺/虚假 `// SAFETY:`、DPI/负坐标/旋转缺陷、跨 `.await` 取消卡键或资源泄漏、或回退 `adb shell input`。
3. **L1/L2 与流式终态不变量**：禁破坏 Append-Only 前缀哈希、空闲轮询模型、因画面重复跳过动作反馈或强制判停、仅凭回执判定完成或 SSE 静默结束。
4. **凭据与默认路径诚实度**：禁 API Key 进日志/SSE/错误文本，或未连设备/未配模型返回假成功。
5. **反假绿与真实端到端语义**：禁软跳过、弱化断言、绕入口造假对象，或仅测状态码忽略真实动作/画面/事件语义；**GC Wave** 调整/退役受保护测试缺《覆盖率等价证明单》即 `BLOCK`。
6. **拆单纪律**：禁超单 Wave 范围顺手改动。
7. **反膨胀与单轨实现（`docs/03` §3）**：严禁以“虚构向后兼容”在私有 monorepo 留存零调用旧 `pub` 路径或同 PR 新旧双轨并存；严禁往超长测试/生产函数粘贴数百行重复逻辑而不抽夹具；核对 `anti-bloat-baseline.json` 应降未降或规则文档堆砌补丁；GC Wave 须同时满足**零新业务功能 + 覆盖率等价 + 净不膨胀（`deletions >= additions`）**。

### 裁决协议、反误报铁律与「2 轮重设计熔断」
单轮结论仅限 **`PASS`** 或 **`BLOCK`**（无带病放行）：
1. **3 类非法 `BLOCK` 禁区**：① 后续 Wave / Phase 2 能力缺口（标 `OUT_OF_SCOPE` 记入 `docs/BACKLOG.md`）；② 纯 K3 PR 中诱导顺手改 K0–K2（确属底层矛盾标 `K2_EVOLUTION_REQUIRED` 暂停上报）；③ 无规范依据也无失效模型的纯风格偏好。
2. **四要素证据（Evidence-or-Drop）**：每条 `BLOCK` 须齐备「`file:line` 原文 + 违背依据/失效模型 + 可执行触发路径/并发时序 + 最小复现」，缺项降为 `QUESTION`。
3. **核查证明单（禁止空口 `PASS`）**：
   ```markdown
   审查对象：Wave / 类型 / 轮次（R1|R2|Redesign-R1）与受审 SHA
   红线核查：实读 file:line（含 caller/callee）→ 红线 0–7 结论（含反膨胀/双轨核查）
   执行记录 [编号]：来源（实跑 / 提交方 / CI）；命令或 CI job；套件与条数（未跑写「未跑」）
   E2E 覆盖卡 / 等价证明卡：目标 E2E-XX → 实证边界（GC Wave 逐项列「删减/收敛项 → 等价覆盖锚点」）
   输入→输出数据流：入口输入 → 转换/编排 → 执行/模型边界 → 最终事件/设备状态（附 file:line 与实跑/源码标注）
   未覆盖边界：缺失平台/真机/模型路径及接管方
   ```
4. **4 条唯一合法出口（1 轮反证闭环 + 僵持升人工）**：`FIXED`（先红后绿 → 同类横扫 → 重跑 Step 2 → 复审 `PASS`）、`DISMISSED_FALSE_POSITIVE`（《反证包》交原 Reviewer 仅 1 轮复核撤回）、`OUT_OF_SCOPE_LOGGED`（1 轮确认后记 `docs/BACKLOG.md`）、`DISPUTED` / `K2_EVOLUTION_REQUIRED`（停推升人工裁决）。
5. **2 轮 Red-Team「停下来重设计」熔断（`STOP_AND_REDESIGN`）**：
   - 同一 PR 连续 **`BLOCK` 至第 2 轮（`R2 BLOCK`）**且涉及架构/并发/状态机/FFI 边界（尤其 R2 缺陷由 R1 补丁新引入）时，Reviewer 须标 **`BLOCK (STOP_AND_REDESIGN_REQUIRED)`**；
   - **禁止直接进入 R3 补丁叠加**：主 Agent 须先写《重设计备忘录》（初版边界错因 + 更简抽象/单一原子入口方案，目标净 diff 小于 R2 补丁栈）再推倒简化重写（重审标 `Redesign-R1`），若简化需演进 K0–K2 则暂停升级人工（`REDESIGN_ESCALATED`）；
   - **非阻塞 `NOTE` 克制**：修复 `BLOCK` 时严禁顺手塞入大体积非阻塞 `NOTE` 放大变更面（除非 `<10` 行且零新边界，否则记 `docs/BACKLOG.md` 或留待 GC Wave）。

### 同类横扫 & 周期性收敛
- **同类横扫**：修完 `BLOCK` 后用 `rg` 横扫全仓兄弟平台/驱动/枚举分支（macOS/Win/Linux/Android/iOS、DeepSeek/Qwen/BYOM、Local/Remote），重跑 `verify-all.sh` 后送复审。
- **周期性 GC Wave（Garbage Collection）**：每完成 **3–4 个功能 Wave**（或阶段收口前）执行只读主链路穿透审计并安排 1 个 **GC Wave PR** 集中清冗余与小规模结构收敛。
- **文档 GC**。GC Wave 或总体架构换版时，独立 Reviewer 按[文档与图示复核](../omni-cua-evolution-review/SKILL.md#文档与图示复核)核对版本、引用和图文一致性。只读执行该节，不运行主 Agent 的复盘流程。未引用的资源只列候选，不能单凭此项判 `BLOCK`。

### 交付前复盘（主 Agent）

在 Step 4 或受阻交接前执行一次 [Evolution Review](../omni-cua-evolution-review/SKILL.md)，与任务收口合并去重。只使用 Reviewer 已返回的结论，禁止把开发 Trace 传给独立 Reviewer。K4 增量与已审补丁分开，不能改变审查结论或解除停工。远端 CI 回来时只补审新增证据。安排 GC Wave 前做跨 Wave 复盘。

## Step 4: 透明边界汇报模板

分三段输出（禁笼统宣称“全绿”）：
1. **已实际执行通过的门禁**：精确命令、CI job、套件与通过条数（仅计本次受审版本）；
2. **本环境未覆盖路径与接管方**：未在本地运行的跨 OS / 真机 / 真模型路径及对应 CI job 或手工验收方；
3. **Red-Team 独立审查结论**：最终状态、审查轮次（含是否触发 `STOP_AND_REDESIGN`）、核查证明单与 `FIXED` / `DISMISSED_FALSE_POSITIVE` / `OUT_OF_SCOPE_LOGGED` / `DISPUTED` / `REDESIGN_ESCALATED` 清单。

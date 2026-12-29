---
layer: K1
authority: architecture
---

# 03. 工程防回归 Harness 与故障切面（Failpoints）规范

本规范约束工程实现与验证方式。[v2.0 总体设计](01-architecture-design.md)定义系统职责。[现行 K2 验收基线](02-e2e-test-plan.md)仍约束对应版本。架构定稿不意味着新增模块已经接入依赖检查或设备测试。

---

## 1. 核心原则

1. **机械强制优先（Mechanical Enforcement）**：凡是编译器、类型系统、依赖图、词法/AST 扫描与 CI 脚本能拦住的问题，绝不依赖口头约定或长 Prompt。
2. **主动引爆故障（Proactive Fault Injection）**：使用编译期零开销 `failpoints` + `proptest` 属性测试 + 定期 `cargo-mutants` 变异测试，在合并前把跨 `.await` 竞态、批处理中断卡键、流式断连与坐标边界缺陷确定性引爆。
3. **快速分层反馈（Tiered Verification）**：用依赖图增量回归（`verify-fast.sh`）保障日常秒级开发循环，用全量门禁（`verify-all.sh`）和三 OS CI 矩阵保障合并质量，用周级变异测试与漏洞巡检（`scheduled-audit.yml`）守护核心不变量。
4. **反复杂度膨胀（Modularity Guardrail）**：管住 crate 间依赖边界的同时，通过双向技术债账本机械限制单文件膨胀，防止出现 100 KB+ 难以审计的 God File。

### 1.1 工作区职责与架构约束

总体设计中的模块按逻辑职责划分。下表列出当前 Rust 工作区的实际边界，设计中的独立角色不要求各建一个 crate。

| Crate | 工程职责 |
|---|---|
| `omni-cua-protocol` | K2 公共契约与纯数据类型 |
| `omni-cua-capture` | 屏幕采集、帧元数据与 L1 差分 |
| `omni-cua-action` | 只读环境扫描、物理动作组合、坐标映射与输入释放 |
| `omni-cua-model` | 模型传输、供应商适配、鉴权与流式解析 |
| `omni-cua-runtime` | 会话、任务控制、执行循环、设备访问与用户入口 |
| `omni-cua-node-server` | 远端设备服务 |
| `omni-cua-failpoints` | 故障注入，未启用时零开销 |
| `omni-cua-harness-tests` | 受保护的契约、不变量、故障注入和黑盒套件 |

**v2 的依赖方向。** Planner、SubAgent 与工具层经受控接口访问设备，模型适配器不直接接触设备。物理输入与 AX 语义动作保持独立。新增平台模块或 FFI 边界须先明确允许的依赖、授权及清理责任，再由对应的依赖检查和验证套件覆盖。现有 crate 的限制持续有效。

**验证职责。** 工具层验证依赖与执行范围，SubAgent 判断阶段进展，Planner 核验用户目标，Runtime 仲裁权限和终态。回归验证须覆盖这些边界，尤其是跨角色交接、迟到写入、重复报告和取消。真实用户目标是否达成由独立的外部结果判定，不能用内部报告自行证明通过。

---

## 2. 六层机械防回归防线

### 第 1 层：Rust 编译期架构、安全与类型不变量
1. **Crate 级物理依赖隔离（`scripts/check-arch-deps.py` + `cargo-deny`）**：
   - 全栈强制纯 Rust TLS（`rustls`），**全局禁止 `openssl-sys`、`openssl`、`native-tls`**；
   - `omni-cua-protocol`：纯领域类型，**严禁**依赖任何 OS/网络/运行时/采集/动作/模型 crate；
   - `omni-cua-action`：独立抽离层，**严禁**依赖 `omni-cua-capture`、`omni-cua-model` 或 HTTP 服务端/模型客户端栈；
   - `omni-cua-capture`：纯视频流与 L1 差分层，**严禁**依赖 `omni-cua-action`、`omni-cua-model`；
   - `omni-cua-model`：模型薄适配层，**严禁**依赖 `omni-cua-capture`、`omni-cua-action` 或 OS GUI FFI crate。
2. **严格 Lint 与 `unsafe` 精准边界**：
   - Workspace 默认 `unsafe_code = "forbid"`、`clippy::unwrap_used = "deny"`、`clippy::expect_used = "deny"`、`clippy::panic = "deny"`、`clippy::await_holding_lock = "deny"`、`clippy::unimplemented = "deny"`、`clippy::undocumented_unsafe_blocks = "deny"`，以及 Cargo Manifest Lints（`unused_dependencies` / `unused_workspace_dependencies` / `unused_workspace_package_fields = "deny"`）；
   - 生产代码禁止 `.unwrap()`、`.expect()`、`panic!` 和跨 `.await` 持有同步锁，禁止私加 `#[allow(...)]` 或 `#[expect(...)]` 绕过 Clippy。测试代码的例外由 `clippy.toml` 统一管理。
   - **OS FFI 隔离红线**：`omni-cua-protocol`、`omni-cua-model`、`omni-cua-runtime`、`omni-cua-node-server` 永久保持 `unsafe_code = "forbid"`。当前 OS FFI 仅允许出现在 `omni-cua-capture` 或 `omni-cua-action`。引入 OS 原生 API（`ScreenCaptureKit` / `DXGI` / `SendInput` / `CGEvent` / `MIT-SHM`）时，仅允许在独立的 `ffi` 子模块中使用最小 `unsafe` 块，并强制每块附带 `// SAFETY:` 不变量证明。
3. **领域 Witness / Newtype 不变量**：
   - `NormalizedCoord` 封装有限 `[0.0, 1.0]` 坐标（拒绝 `NaN`/`Inf`/越界）；
   - `AppendOnlySession` 通过私有字段与只增不可改前缀快照（`SealedPrefix` + SHA-256 哈希锁）物理保护 L2 Prefix KV Cache；
   - `ActiveState` 维护按下状态。任何错误、取消或 `emergency_stop()` 路径都必须生成完整的 `KeyUp`、`PointerUp` 补偿序列并清空状态，符合[设备急停约束](01-architecture-design.md#141-用户干预)。
   - `SseStreamTerminus` 保证每条任务流必以 4 种明确终态之一（`TaskCompleted` / `TaskFailed` / `TaskCancelled` / `TaskStagnated`）收尾，杜绝静默断流。

### 第 2 层：契约黄金锁、黑盒验收与升级版反作弊门禁
1. **公开契约 Golden Snapshot 锁（`tests/contracts/` + `contracts/`）**：
   - `AtomOp`（严格 13 原语）、`DeviceEndpoint`、`SseEvent` 的 JSON 序列化契约、`rust-toolchain.toml` ↔ CI 版本一致、`Cargo.toml`/`clippy.toml` 严苛 Lint 完整性、以及 `E2E-01`~`E2E-22` 用例索引全部纳入契约锁。
2. **真黑盒进程验收隔离（`tests/acceptance/` + `check-anti-cheat.sh`）**：
   - 黑盒用例须显式对应[验收基线](02-e2e-test-plan.md)中的用例编号，通过真实二进制的外部接口验证实际结果。
   - `tests/acceptance/**/*.rs` 物理禁止引用内部引擎 crate（`omni_cua_capture` / `omni_cua_action` / `omni_cua_model` / `omni_cua_runtime` / `omni_cua_node_server`）或 `#[path = ...]` / `include!(`，必须拉起真实编译产物（`omni-cua` / `omni-cua-node-server`）做黑盒验证。
3. **CI 测试目标单源锁**：
   - `tests/contracts/main.rs` 解析 `crates/omni-cua-harness-tests/Cargo.toml` 全部 `[[test]]` 条目，强制校验 `.github/workflows/ci.yml` 与 `scripts/verify-all.sh` 100% 覆盖每个测试目标，杜绝新建测试文件却漏配 CI。
4. **升级版词法级反作弊门禁（`scripts/check-anti-cheat.sh`，自带 `--self-test`）**：
   - 拦截新增 `#[ignore]`（覆盖已追踪 diff 与 untracked 文件）；
   - 拦截测试中静默 soft-skip（含 `"skipping"` 文案及基于 `env::var`/`Path::exists` 的无 feature 提前 `return` 假绿）；依赖真实设备或外部模型密钥的测试必须显式挂在 `--features live-device` / `--features live-model` 下；
   - 词法级剥离 `#[cfg(test)]` 后扫描生产代码：拦阻 `#!?\[(allow|expect)\(clippy::`、`#!?\[(allow|expect)\(warnings`、`cfg_attr(..., allow/expect(clippy::...))` 与生产 `.unwrap()`/`.expect()`（彻底避免误伤内联 `#[cfg(test)]` 单测）；
   - 拦阻领域红线：`adb shell input` 回退调用；
   - 拦阻未授权删除 `tests/` 既有断言（CI 通过受控维护者标签 `allow-protected-test-edit` 放行合法断言重构）；
   - 拦阻 CI 工作流漂移（旧版 Node 20 `actions/checkout@v1-v4`、未锁版 `dtolnay/rust-toolchain@stable`、缺少 `timeout-minutes`）。

### 第 3 层：属性测试（`proptest`）+ 变异测试（`cargo-mutants`）
- **`tests/invariants/`**：使用 `proptest`（高用例数）对 `ActiveState`、`CoordMapper`（含多屏负坐标、Retina 2x/3x、Win 150% DPI、0/90/180/270° 旋转）、`AtomComposer`、`TileDiffGate`、`AppendOnlySession` L2 前缀锁与 `StagnationGuard` 做随机乱序压力验证；
- **周级/手动触发 `cargo-mutants`（`.github/workflows/scheduled-audit.yml`）**：对核心不变量模块定期运行变异测试，识别“代码被故意改坏但测试仍绿”的逃逸变异体。

### 第 4 层：零开销编译期故障切面（`omni-cua-failpoints`）
- 默认 Release 构建关闭 `failpoints` feature，`omni_fail_point!` 编译期展开为空（**0 字节体积、0 运行时损耗**）；
- 测试开启 `--features failpoints`，支持 `return(...)`、`panic`、`delay(ms)`、`pause` 确定性复现并发窗口。
- 统一命名规范：`<layer>::<component>::<exact_boundary_point>`：

| 所属层 | 核心必埋切面示例 | 验证的不变量 |
| :--- | :--- | :--- |
| **Action / 原子执行** | `action::batch::before_atom_exec`<br>`action::batch::mid_batch_error`<br>`action::batch::mid_drag_pause`<br>`action::emergency_stop::during_release` | 批处理中途出错或取消零卡键、`pause` 复现拖拽中急停竞态、`<50ms` 清理 |
| **Capture / 视频流** | `capture::stream::frame_drop`<br>`capture::stream::device_disconnect`<br>`capture::tile_diff::unexpected_geometry_change` | 无锁最新帧槽不阻塞、旋转尺寸变更安全重建、断连 `≤2s` 快速失败 |
| **Model / 模型流** | `model::transport::stream_mid_abort`<br>`model::transport::malformed_action_chunk` | 断流必产出终态事件、半包不触发残缺动作 |
| **Runtime / 闭环主干** | `runtime::session::after_action_before_receipt`<br>`runtime::session::sse_emit_error`<br>`runtime::remote::rpc_disconnect_mid_batch` | SSE 必发明确终态、同进程/远端 `DeviceNode` 错误语义一致 |

### 第 5 层：基于依赖图的分层验证（T0/T1/T2/T3）与模块粒度守卫
- **T0 / T1 增量快速回归（`bash scripts/verify-fast.sh`）**：由 `scripts/affected-crates.py` 解析 `cargo metadata` + `git diff` 计算所有直接及传递受影响 crate，仅重跑受影响 crate 的 Clippy 与单测 + `invariants` + `contracts` + 静态门禁，支撑高频开发循环；
- **T2 全量提 PR 门禁（`bash scripts/verify-all.sh`）**：全特性矩阵 Clippy、依赖边界、统一反膨胀门禁与 `merge-base` 棘轮、`cargo-deny`、全量单测/doctest、不变量、契约锁、默认 & `failpoints` 故障注入、真黑盒二进制验收、Release 零开销构建、反作弊（含 `--self-test`）与 K0–K4 知识治理；
- **T3 定时与跨端矩阵（`.github/workflows/ci.yml` + `scheduled-audit.yml`）**：Linux / macOS / Windows 三 OS 平台编译与核心测试 + 每周 RustSec 漏洞巡检 + `cargo-mutants` 变异测试；
- **统一反膨胀门禁（`scripts/check-anti-bloat.py` + `scripts/rust_lexer.py` + `scripts/rust_syntax.py` + `scripts/anti-bloat-baseline.json`）**：取代原单一文件行数脚本，并与 `scripts/check-anti-cheat.py` 共享唯一 Rust 词法与语法扫描模块（门禁脚本自身去冗余），从文档体积、单文件、单函数、零调用公开符号与双轨并存五个维度锁死膨胀（详见第 3 节）。

### 第 6 层：零共享上下文独立对抗审查（Red-Team PR Gate）
- 详见 `.agents/skills/omni-cua-pr-gate/SKILL.md`：机械门禁归零后，启动零共享上下文独立 Reviewer 按 `omni-cua` 高危面（OS FFI `// SAFETY:`、坐标与 DPI/旋转、异步取消与防卡键、L2 KV Cache 前缀不可变、SSE 终态、远端/本地等价、敏感凭据脱敏、反膨胀与单轨实现）做结构化对抗审查，配套 2 轮重设计熔断与透明覆盖边界报告。

---

## 3. 反膨胀红线、2 轮重设计熔断与 GC Wave（打破“只加不减”博弈）

仅靠单向“防漏型”门禁会制造激励不对称（做加法零风险、做减法高风险，导致五端驱动新旧双轨并存、测试千行粘贴、规则文档补丁堆砌与多轮补丁叠补丁）。本仓通过三条对称机制施加反向收敛压力：

### 3.1 统一反膨胀机械门禁（`scripts/check-anti-bloat.py` + `scripts/anti-bloat-baseline.json`）
接入 `scripts/verify-fast.sh`、`scripts/verify-all.sh`、`.githooks/pre-commit` 与 `.github/workflows/ci.yml`（push & PR），以**零初始负债空基线**执行六项硬拦截与防篡改 `merge-base` 双向棘轮锁：
1. **规则文档硬字符上限（零豁免）**：`AGENTS.md ≤ 5,500` 字符、`.agents/skills/omni-cua-pr-gate/SKILL.md ≤ 8,000` 字符、其余 `SKILL.md ≤ 4,000` 字符；超限时禁止继续打补丁追加，必须提纯压缩或将确定性条款下沉为脚本；
2. **单文件行数阈值**：生产 Rust（`crates/*/src/**/*.rs`）`≤ 800L`，测试 Rust（`tests/`、`crates/*/tests/`）`≤ 1,000L`，治理脚本（`scripts/*.{py,sh}`）`≤ 500L`；
3. **单函数行数阈值（同时约束测试与生产）**：单个 `#[test]` / `#[tokio::test]` 函数 `≤ 200L`，单个生产 `fn`（排除 `#[cfg(test)]`）`≤ 150L`，防止在合规文件内塞入巨型 God Function；
4. **Workspace 级零调用 `pub fn` 检测**：扫描内部 crate（`capture` / `action` / `model` / `node-server` / `runtime`）生产代码中的 `pub fn`（剥离注释、字面量、多行 `pub use` 重导出与自身递归，准确区分 `#[cfg(all(test, ...))]` 与 `#[cfg(not(test))]`），严禁新增全仓零调用公开函数借 `pub` 绕过 `-D dead_code`；
5. **同 PR 新旧实现双轨并存拦截（`--base <ref>`）**：同一内部 crate 新增 `pub fn <base>_{with_*,v1..v9,new,old,detached,strict,legacy,compat,...}` 且原 `pub fn <base>` 仍保留为非薄委托（>12 行或未直接调用新函数）时直接红灯，强制同 PR 就地替换删除；
6. **防篡改 `merge-base` 棘轮校验**：比对 `git show <merge_base>:scripts/anti-bloat-baseline.json`，严禁在 PR 中私自向账本新增债务项或抬高上限（且严禁类型混淆如 `bool`/非正整数）；债务缩减 `≥ 20L` 或清零时强制同步下调基线锁死减法成果。

### 3.2 多轮 Red-Team「停下来重设计」熔断（`STOP_AND_REDESIGN`）
- 每次 PR 的 Scope Fact Sheet 与 Step 4 汇报须显式标明审查轮次（`R1` / `R2` / `Redesign-R1`）；
- **触发阈值**：同一 PR 在架构、并发、状态机、事务或 OS FFI 边界问题上**连续 `BLOCK` 达到第 2 轮（`R1 BLOCK` → 修补 → `R2 BLOCK`）**，尤其是 R2 暴露的问题由 R1 补丁新引入时，视为初版抽象边界选错，**强制触发 `STOP_AND_REDESIGN`**；
- **强制动作**：禁止继续打第 3 轮增量补丁；主 Agent 须先输出简洁《重设计备忘录》（定位边界错因 + 给出更少状态/更窄临界区/单一原子入口的简化方案，目标净 diff 小于 R2 补丁栈）再推倒重写；若简化方案需演进 K0–K2 则暂停升级人工裁决（`REDESIGN_ESCALATED`）；
- **非阻塞 `NOTE` 克制**：修复 `BLOCK` 时严禁把大体积非阻塞 `NOTE` 顺手塞进当前 PR 放大变更面（除非 `<10` 行且零新边界，否则记入 `docs/BACKLOG.md` 或留待 GC Wave）。

### 3.3 周期性「垃圾回收与收敛 Wave（`gc-wave` / Garbage Collection Wave）」制度
- **固定节奏**：每完成 **3–4 个功能 Wave**（或完成某个平台端 / 里程碑收口前），专设 1 个 **GC Wave PR**，使用分支前缀 `refactor/gc-*` / `chore/gc-*` 与维护者 PR 标签 `gc-wave`（本地 `GC_WAVE=1`）；
- **授权范围（Sweep + Compact，零新业务功能）**：
  1. **Sweep（清冗余）**：删除零调用旧层与死分支、合并重复测试夹具、在提供 Red-Team **《覆盖率等价证明单》** 前提下退役已被高层真黑盒 E2E 完整覆盖的重复低层测试（CI 在 `gc-wave` 标签下同步绑定 `GC_WAVE=1` 与受控 `ALLOW_PROTECTED_TEST_EDIT=1`）、提纯 K3 文档与压降 `anti-bloat-baseline.json`；
  2. **Compact（小规模内部架构收敛）**：在**零新增外部业务功能、零改动 K0–K2 契约**的前提下，允许瘦身/拆分逼近阈值的大文件、抽取跨模块公共抽象、收紧内部模块边界，单次 GC 聚焦 2–3 个明确熵增点；
- **硬验收目标**：零新增外部业务功能，全部不变量、契约和对应 `E2E-XX` 覆盖率零回退。执行 `python3 scripts/check-anti-bloat.py --base origin/<实际目标分支> --gc-wave`。排除 `Cargo.lock`，计入未跟踪文件，要求相对目标分支共同祖先有实质变动且删除行数 ≥ 新增行数。
- **主线审计**：所有 GC 都须取得 `origin/main` 并执行主线差量检查。默认对主线也要求有实质变动且净不增行。仅当实际目标为长期集成分支 `codex/runtime-agent-base` 时，以同一主线共同祖先分别统计本次 GC 前、后的累计净增行数并输出，两者之差必须 ≤ 0。已有增量保留在审计中，其他反膨胀检查不变。CI 按 PR 事件目标识别，本地按已获取的远端目标核对。缺少主线或无共同祖先时失败。目标无法确认为该集成分支时执行默认双重检查。最终向主线提交仍按主线全量差异验收。

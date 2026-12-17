---
layer: K1
authority: architecture
---

# 03. 工程防回归 Harness 与故障切面（Failpoints）规范

> 版本：`v1.0`（Sprint 0 基线）  
> 目标：为 `omni-cua` 跨五端 Computer Use 引擎建立**“机械强制 + 主动引爆故障 + 分层快速反馈 + 模块粒度治理”**的工程防回归体系，防止在多平台 FFI、并发视频流与异步动作执行演化中出现假绿、接线断链、坐标漂移、卡键或单文件膨胀。

---

## 1. 核心原则

1. **机械强制优先（Mechanical Enforcement）**：凡是编译器、类型系统、依赖图、词法/AST 扫描与 CI 脚本能拦住的问题，绝不依赖口头约定或长 Prompt。
2. **主动引爆故障（Proactive Fault Injection）**：使用编译期零开销 `failpoints` + `proptest` 属性测试 + 定期 `cargo-mutants` 变异测试，在合并前把跨 `.await` 竞态、批处理中断卡键、流式断连与坐标边界缺陷确定性引爆。
3. **快速分层反馈（Tiered Verification）**：用依赖图增量回归（`verify-fast.sh`）保障日常秒级开发循环，用全量门禁（`verify-all.sh`）和三 OS CI 矩阵保障合并质量，用周级变异测试与漏洞巡检（`scheduled-audit.yml`）守护核心不变量。
4. **反复杂度膨胀（Modularity Guardrail）**：管住 crate 间依赖边界的同时，通过双向技术债账本机械限制单文件膨胀，防止出现 100 KB+ 难以审计的 God File。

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
   - 通过 `clippy.toml` 仅在测试代码允许 `unwrap`/`expect`/`panic`；
   - **OS FFI 隔离红线**：`omni-cua-protocol`、`omni-cua-model`、`omni-cua-runtime`、`omni-cua-node-server` 永久保持 `unsafe_code = "forbid"`；Wave 1+ 在 `omni-cua-capture` / `omni-cua-action` 引入 OS 原生 API（`ScreenCaptureKit` / `DXGI` / `SendInput` / `CGEvent` / `MIT-SHM`）时，仅允许在独立的 `ffi` 子模块中使用最小 `unsafe` 块，并强制每块附带 `// SAFETY:` 不变量证明。
3. **领域 Witness / Newtype 不变量**：
   - `NormalizedCoord` 封装有限 `[0.0, 1.0]` 坐标（拒绝 `NaN`/`Inf`/越界）；
   - `AppendOnlySession` 通过私有字段与只增不可改前缀快照（`SealedPrefix` + SHA-256 哈希锁）物理保护 L2 Prefix KV Cache；
   - `ActiveState` 维护按住键位与指针集合，任何错误、取消或 `emergency_stop()` 路径都必须清空并产出精确的 `KeyUp` / `PointerUp` 补偿序列；
   - `SseStreamTerminus` 保证每条任务流必以 4 种明确终态之一（`TaskCompleted` / `TaskFailed` / `TaskCancelled` / `TaskStagnated`）收尾，杜绝静默断流。

### 第 2 层：契约黄金锁、黑盒验收与升级版反作弊门禁
1. **公开契约 Golden Snapshot 锁（`tests/contracts/` + `contracts/`）**：
   - `AtomOp`（严格 13 原语）、`DeviceEndpoint`、`SseEvent` 的 JSON 序列化契约、`rust-toolchain.toml` ↔ CI 版本一致、`Cargo.toml`/`clippy.toml` 严苛 Lint 完整性、以及 `E2E-01`~`E2E-17` 用例索引全部纳入契约锁。
2. **真黑盒进程验收隔离（`tests/acceptance/` + `check-anti-cheat.sh`）**：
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
- **T2 全量提 PR 门禁（`bash scripts/verify-all.sh`）**：全特性矩阵 Clippy、依赖边界、文件大小双向账本、`cargo-deny`、全量单测/doctest、不变量、契约锁、默认 & `failpoints` 故障注入、真黑盒二进制验收、Release 零开销构建、反作弊（含 `--self-test`）与 K0–K4 知识治理；
- **T3 定时与跨端矩阵（`.github/workflows/ci.yml` + `scheduled-audit.yml`）**：Linux / macOS / Windows 三 OS 平台编译与核心测试 + 每周 RustSec 漏洞巡检 + `cargo-mutants` 变异测试；
- **反 God-File 双向技术债门禁（`scripts/check-file-size.py` + `scripts/known-large-files.txt`）**：生产 Rust 文件上限 **800 行**、测试文件 **1200 行**、脚本 **600 行**；任何超限新文件直接红灯，历史豁免项必须在账本登记，一旦重构回落到阈值内而未移除账本条目同样红灯。

### 第 6 层：零共享上下文独立对抗审查（Red-Team PR Gate）
- 详见 `.agents/skills/omni-cua-pr-gate/SKILL.md`：机械门禁归零后，启动零共享上下文独立 Reviewer 按 `omni-cua` 高危面（OS FFI `// SAFETY:`、坐标与 DPI/旋转、异步取消与防卡键、L2 KV Cache 前缀不可变、SSE 终态、远端/本地等价、敏感凭据脱敏）做结构化对抗审查，附逐条 `E2E-XX` 证据卡与透明覆盖边界报告。

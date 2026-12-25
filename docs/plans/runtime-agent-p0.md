---
layer: K4
authority: reference
---

# Runtime Agent P0 验证基线

> **历史参考（K4）**。本记录针对 v1.1 视觉执行链路，文中的阶段、接口和代码位置对应记录时的版本。现行架构见 [v2.0 总体设计](../01-architecture-design.md)。

基线为 `codex/runtime-agent-react` 的 `76f7d05`。**真实二进制在两种无新画面的路径上误报完成。DeepSeek 的图片和工具结果回传可以继续试验，尚无单次调用已封口的可靠信号。** 因此优先处理 [P1 完成裁决](runtime-agent.md#何时允许提交完成)，保留现有生产模型接入方式。

## 完成与证据

使用真实 `omni-cua serve`、回环模拟模型和设备，设备仅发一帧，事件接收成功但界面保持不变。任务要求点击提交直到出现成功页。首帧仅用于验证时序，未让真实模型识图。

| 输入或观测 | 基线实测 | 验收结论 |
|---|---|---|
| 点击与 `done` 同轮出现 | 1 次请求，点击后直接 `task_completed` | 误报，缺动作后证据 |
| 点击后收到 `no_visual_change`，下一轮只返回 `done` | 2 次请求，只有初始帧，仍 `task_completed` | 误报，沿用了动作前的画面 |
| 连续点击三次，始终没有变化 | 3 次请求，`task_stagnated` | 作为对照保留，无第四轮 |
| 分别输出非法的 `{"char":"end"}` 和 `{"char":"home"}` | 各 1 次请求，`task_failed`，设备收到 0 个动作 | 继续拒绝非法批次。后续工具协议允许纠正错误 |
| 旧滑块观测为 3 次按下、3 次抬起，终值 80%。旧画布末笔为 2 个重合点 | 外部判定都拒绝 | 终值和闭合距离不证明连续过程。样本已去除截图和设备信息 |

后两组回归可执行 `cargo build --locked -p omni-cua-runtime -p omni-cua-node-server`，然后执行 `cargo test --locked -p omni-cua-harness-tests --test acceptance_blackbox -- invalid_multi_character_keys replay_anonymized`。针对前两组的修复必须保留已有 E2E-08 输入与脱敏断言，明确区分动作注入成功与需要视觉变化的目标。

## 图片和原生工具调用实验

| 端点 | 图片、两次工具调用、按 ID 回传及最终短码 | 发布边界 |
|---|---|---|
| DeepSeek `deepseek-flash`，思考关闭 | 先后两轮各 3/3，合计 6 组、12 次 HTTP 200。三种色条顺序，响应均含用量和 `[DONE]` | 证明这组请求可往返，未验证真实输入的流式执行与跨模型等价 |
| 千问 `qwen3-vl-flash` | 缺少该端点凭据，未运行 | 待模型接入方在具备凭据的环境复测 |
| BYOM | 未配置独立视觉端点，未运行。Ollama 保持停用 | 待提供者按相同条件验证 |

六组首轮响应均在编号从 0 起的第 10 个事件首次得到可解析参数，11 开始第二个工具，19 才收到整轮 `finish_reason=tool_calls`，20 收到 `[DONE]`。单个参数首次符合 JSON、出现新 index 都不能证明前一个调用已经结束。离线构造了后续片段破坏合法前缀的反例。探针在整流校验通过后才生成两个模拟结果，不操作设备，不能用于声明 E2E-08 或 E2E-12 通过。

```sh
# 仅离线测试，不发网络请求
cargo test --locked -p omni-cua-harness-tests --features live-model --example probe_tools

# 显式发起云端探测，只有合成色条图片和两个只读测试工具
cargo run --locked -p omni-cua-harness-tests --features live-model --example probe_tools -- deepseek
```

从仓库根目录运行。DeepSeek 使用 `DEEPSEEK_API_KEY`。末尾参数可改为 `qwen`（`DASHSCOPE_API_KEY`）或 `byom`（`OMNI_PROBE_BASE_URL`、`OMNI_PROBE_MODEL`、`OMNI_PROBE_API_KEY`，回环端点可免密钥）。仅向明确选择的提供者发送请求。原始请求、响应和分块时间写入本机 `runs/probe-*/turn-*/`，不含鉴权头。CI 只跑离线测试。

---
layer: K4
authority: reference
---

# omni-cua Backlog 与演进想法池

> 本文属于 K4 孵化池与后续候选项，记录当前主线之外的优化点、二期方向与技术债，不阻塞当前开发主线，严禁覆盖 [K0–K2 正式规范](00-knowledge-governance.md)。

## v2.0 托管主干与执行优化

- [ ] **推进 v2.0 执行效率优化未合入 Wave** —— 参照 [执行效率优化计划](plans/runtime-planner-optimization.md)，当前主干已合入 `W1`、`W2a`、`W2b`、`W5`（对象闭合即执行）、`W5R`（阶段报告按非空 `summary` 校验）与 `W7`。待合入 `W3`（命名按键规范化）、`W4`（结构化错误与部分结算）、`W6`（同委派局部纠错）、`W8a`～`W8c`（清单编号、等价差异与完成证据汇总）、`W9`（跨委派移交与等价循环保护）与 `W10`（首响应与上下文缓存），以及可选的 `W2c`（模型短名）。

## 多端驱动与无障碍语义

- [ ] **接入四端原生采集与输入驱动** —— 补齐 Windows（DXGI/WGC 与 SendInput）、Linux（X11 MIT-SHM/XTest 与 Wayland PipeWire/uinput）、Android（scrcpy 视频与二进制控制流）与 iOS（WDA MJPEG 与 W3C Actions）的原生实现。当前上述四端内置端点均返回 `501 UNSUPPORTED_ON_PLATFORM`。
- [ ] **建设生产级无障碍语义后端** —— 按 [五端适配方向](01-architecture-design.md#122-五端适配方向) 为各端实现 `SemanticDevice` 与受信任的 `DeviceNode::business_object`，补齐应用级隔离与独立撤权能力。当前内置端点仅支持 Vision 物理路径。

## 协议演进与对外入口

- [ ] **推进意图与剪贴板授权边界的 K1/K2 契约演进** —— 消除 `runtime/effects.rs`（`message_only`、`environment_read`）与 v1.1 `completion.rs`（`literal_clipboard_target`）中残余的固定字符串匹配。该项须先通过独立 K1/K2 规范评审与受保护测试授权，引入结构化作用范围或受信任设备元数据，避免扩大文本词表。
- [ ] **透出崩溃快照恢复与未决操作确认的外部入口** —— 将已在 Rust SDK `administration()` 落地的崩溃恢复（`resume` / `discard`）与未决操作逐笔确认能力按权限安全透出至 HTTP 与 MCP 入口。业务层补偿系统按 [README](../README.md#能力边界) 归属上层平台。
- [ ] **持续收敛传输安全边界** —— 为 `omni-cua-node-server` 增加可选原生 `rustls` TLS 监听支持以减少跨机部署对外部反向代理的依赖，并评估将非回环 HTTPS 与鉴权边界统一推广至 `omni-cua serve` 与 v1.1 模型端点配置。

## 架构文档与工程体验

- [ ] **定稿各模块详细设计（LLD）** —— 将 [v2.0 总体架构设计](01-architecture-design.md#详细设计索引) 索引的专题设计及 [附录 B](01-architecture-design.md#附录-b-关键决策与待决问题) 所列待决问题经评审后归入 `docs/architecture/`。当前仅存 `docs/plans/` 评审稿。
- [ ] **补齐多端真机 E2E 与确定性帧回放基准** —— macOS 真机 E2E Runner 已通过 `scripts/test-e2e.py` 接入，后续补齐 Windows、Linux、Android、iOS 真机与模拟器 E2E Runner（带自动凭据脱敏失败尾日志），覆盖 [端到端验收基线](02-e2e-test-plan.md) 的 `E2E-01`~`E2E-22`，并引入录屏帧回放（Golden Frame Replay）做确定性 L1 差分与坐标回归基准。

## 二期探索

- [ ] **Phase 2 设备发现与连接管理（`omni-cua-connector`）** —— 实现 Android/iOS USB 热插拔守护、局域网 mDNS 自动发现、断线重连池与配对管理。
- [ ] **Phase 2 端侧独立运行** —— 探索 [README](../README.md#能力边界) 所列端侧独立运行方向的架构与部署边界。
- [ ] **Phase 2 L3 ViT Patch 增量推理** —— 对接支持 `dirty_rects` 与 `is_keyframe` 的私有化增量 ViT 推理引擎。

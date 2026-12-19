---
layer: K4
authority: reference
---

# omni-cua Backlog & 演进想法池

> 定位：K4 孵化池，随时记录非当前 Wave 范围内的优化点、二期候选与技术债，不阻塞当前开发主线，严禁覆盖 K0–K2 规范。

## 待评估 / 后续期候选项
- [ ] **Phase 2 (`omni-cua-connector`)**：Android/iOS USB 热插拔守护、局域网 mDNS 自动发现、断线重连池与配对管理
- [ ] **Phase 2 (L3 ViT Patch 增量推理)**：对接支持 `dirty_rects` + `is_keyframe` 的私有化增量 ViT 推理引擎
- [ ] **工程体验**：Wave 2 后引入录屏帧回放（Golden Frame Replay）做确定性 L1 差分与坐标回归基准
- [ ] **工程体验**：接入真实设备/模拟器 E2E Runner（带自动凭据脱敏失败尾日志），覆盖 `E2E-01`~`E2E-18`

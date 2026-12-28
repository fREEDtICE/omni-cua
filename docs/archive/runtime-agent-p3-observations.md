---
layer: K4
authority: reference
---

# 多屏观测与切屏验收边界

> **历史参考（K4）**。本记录针对 v1.1 视觉执行链路，文中的阶段、接口和代码位置对应记录时的版本。现行架构见 [v2.0 总体设计](../01-architecture-design.md)。

## 如何判断该看哪块屏幕

在绑定的会话内运行以下命令。用 `device scan` 的 `profile.display.id` 识别当前采集屏，用 `device displays` 的 `is_primary` 识别系统主屏。两者可以不同。负原点表示该屏可能在主屏左侧或上方。坐标仍相对于当前采集屏归一化，不能直接拿副屏坐标点击主屏。

```sh
omni-cua --session "$SESSION" device scan
omni-cua --session "$SESSION" device displays
omni-cua --session "$SESSION" device foreground
omni-cua --session "$SESSION" device locate --app-id com.apple.calculator
```

前台应用与窗口位置分别来自设备扫描和窗口定位。返回 `null` 时无法确定，不能用主屏代替。各次调用是独立快照。窗口移动、切换焦点或显示器变化后应重新查询。查询不会切屏或抢占输入。

## 为什么不能用刚到达的关键帧直接定位

[帧元数据](../../crates/omni-cua-protocol/src/frame.rs#L26)记录序号、时间、尺寸和差分。[远端封装](../../crates/omni-cua-runtime/src/remote_node.rs#L86)携带该元数据和编码图像。[切屏等待](../../crates/omni-cua-runtime/src/display_switch.rs#L350)检查序号和关键帧。若两块屏幕分辨率相同，切屏前已发出、切屏后才抵达的旧屏关键帧也能满足这两项检查。切回同一块屏幕时，单独比对屏幕 ID 仍无法排除上一轮采集的画面。

## 需要独立评审的契约

- 由采集端在生成图像时绑定屏幕 ID、采集代次和帧号。成功切屏的回执带回新代次。切回原屏、重连、坐标映射变化也应使旧代次失效。不能在接收时补写当前屏幕作为图像来源。
- 本机与远端沿同一证据链核对关键帧。依赖图像的坐标操作须在实际执行端检查代次。复用旧帧只代表再次查看，不能作为新的动作后证据。
- 缺少来源的旧节点保留现有只读查询能力。依赖来源证明的操作报告无法验证。验收至少覆盖同分辨率延迟旧帧、A → B → A、切屏中断、拓扑变化、断流重连、同帧复用和真实副屏正例。

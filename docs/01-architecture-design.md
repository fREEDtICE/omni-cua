---
layer: K1
authority: architecture
---

# omni-cua 系统架构设计文档（v1.1 定稿）

> **版本**：v1.1（架构定稿）  
> **状态**：已定稿，作为一期 Rust 核心实现与 E2E 验收的唯一设计基线  
> **适用范围**：macOS、Windows、Linux（X11 / Wayland）、Android（USB / 局域网）、iOS（USB / 局域网）

---

## 1. 背景与建设边界

### 1.1 问题背景与技术演进
早期 Computer Use 方案普遍采用**“静态截屏回合制”**（请求拍一张 PNG → 压缩上传 → 模型全量 Prefill 推理 → 执行单步点击 → 固定 `sleep` 等待 → 再次截屏）。这套范式在实际研发与交互场景中存在三大结构性痛点：

1. **串行阻塞导致延迟极高**：抓屏编码、网络上传、视觉编码器重算、动作执行完全串行，复杂桌面任务动辄耗时 5–10 分钟；
2. **环境黑盒导致盲操试错**：模型只能盯着像素猜这台机器装了什么软件、默认浏览器是谁、当前焦点的窗口是什么，一个本应 10ms 直达的“打开浏览器”经常要反复试错 3–5 轮；
3. **跨五端操控高度碎片化**：五大操作系统在采集接口、坐标空间（物理像素 / 逻辑点 / 虚拟桌面 `0..65535` / 屏幕旋转）、文本输入（中文输入法 IME 拦截）与应用唤起机制上截然不同。

以 OpenAI Skydive 及同期开源项目（Freefall、DeskDive、OpenSkydive）为代表的新一代范式证明：真正带来数量级提速的核心，是将“看屏—思考—操作”改造成**常驻硬件视频流采集 + 增量视觉处理 + 流式动作边生成边执行 + 原生系统能力协同**的全异步闭环。

### 1.2 组件定位：纯粹的单点能力
`omni-cua` 定位于一个**高内聚、零越界、可嵌入也可独立部署的跨五端 Computer Use 单点能力组件**。

| 维度 | 一期明确要做（In Scope） | 明确不做（Out of Scope / 留待后续期） |
| :--- | :--- | :--- |
| **核心能力** | 五端常驻视频流采集、增量差分门控、系统扫描、13 原语原子化执行、单主干模型调度、SSE 实时反馈、毫秒级急停 | 环境并发调度、VM/容器快照重置、测试用例编排、回归脚本固化与补偿、语音全双工流、C 端上架合规改造 |
| **桌面端** | macOS、Windows、Linux（X11 & Wayland）完整采集、扫描与原子执行 | — |
| **移动端** | Android（USB / 局域网 `scrcpy`）与 iOS（USB / 局域网 `WDA`）的**通用采集、扫描与原子操控能力**，通过标准化 `DeviceEndpoint` 直连接入 | ① **连接层基础设施**（USB 热插拔监听、局域网 mDNS 自动发现、断线重连池、配对管理）留待二期；<br>② **手机完全脱离电脑独立运行**留待后续期 |
| **部署形态** | 默认**同进程零拷贝运行**，同时在代码边界上通过 `DeviceNode` Trait 支持将采集执行端与调度响应端**拆分为远端服务部署** | 多租户集群调度与计费网关 |
| **模型支持** | 内置 **DeepSeek（`deepseek-flash`）** 与 **千问（`Qwen3-VL` / `Qwen3.8-Omni`）**，支持接入**任意用户自定义模型（BYOM）**，云端与本地服务无感兼容 | 模型底层权重训练（一期专注 L1/L2，对 L3 仅在协议层预留字段） |

---

## 2. 总体架构与双模式部署设计

### 2.1 单一最短主干数据流
拒绝增加维护成本的“多通道 / 双脑并行分叉”，整个系统内部仅保留**一条全异步双向闭环主干**：
* **上行**：设备端常驻视频流采集，实时计算增量变化并维护最新帧槽，零阻塞喂入模型主干；
* **下行**：模型通过统一流式通道吐出动作指令，一方面**边解析边交由设备端立即执行**，另一方面通过同一条 **SSE（Server-Sent Events）** 实时向外推送结构化过程事件。

```text
  [真实设备 / 模拟器: macOS · Windows · Linux · Android(USB/LAN) · iOS(USB/LAN)]
               │  ▲
               │  │  ⑤ OS 原生原子注入（13 个最小正交原语 <10ms）
    ① 常驻硬件视频流（零阻塞）
               ▼  │
  ┌─────────────────────────────────────────────────────────────────────────┐
  │ 侧 A：DeviceRuntime（设备端：运行在真机 / 模拟器宿主机）                    │
  │   ┌──────────────────────────┐    ┌──────────────────────────────────┐  │
  │   │ capture-stream           │    │ platform-action（独立抽离层）     │  │
  │   │ • 5端常驻视频流采集       │    │ • SystemScanner（只读环境扫描）   │  │
  │   │ • L1 瓦片差分门控         │    │ • AtomOp（13 个最小原子原语）     │  │
  │   │ • LatestFrame 无锁最新槽  │    │ • CoordMapper（多屏/DPI/旋转换算）│  │
  │   │ • dirty_rects + 关键帧    │    │ • ActiveState（防卡键急停释放）   │  │
  │   └──────────────────────────┘    └──────────────────────────────────┘  │
  └────────────────────────────────────┬────────────────────────────────────┘
                                       │
                  ════════ 唯一解耦边界：DeviceNode Trait ════════
                  • 默认模式：LocalDeviceNode（同进程内存 Channel，零拷贝）
                  • 远端模式：RemoteDeviceClient ⇄ DeviceNodeServer（WS/gRPC）
                                       │
  ┌────────────────────────────────────▼────────────────────────────────────┐
  │ 侧 B：SessionBrain（调度与响应端：默认同进程，可随时独立部署为远端服务）     │
  │   ┌──────────────────────────────────────────────────────────────────┐  │
  │   │ session-runtime（唯一闭环主干）                                   │  │
  │   │ • 严格 Append-Only 上下文（最大化命中 L2 Prefix KV Cache）         │  │
  │   │ • AtomComposer（将高频复合宏确定性展开为纯原子批次 Vec<AtomOp>）   │  │
  │   │ • SSE 统一流式下行（边吐边执行 + 实时对外观测反馈）                │  │
  │   │ • 毫秒级 emergency_stop() + 模型判停与预算保护                    │  │
  │   └───────────────────────────────┬──────────────────────────────────┘  │
  │                                   │ 极薄统一抽象：ModelTransport         │
  │                                   ▼                                     │
  │   ┌──────────────────────────────────────────────────────────────────┐  │
  │   │ model-transport（云端 / 本地无感兼容）                             │  │
  │   │ • DeepSeek Provider（deepseek-flash / V4.1-Flash-1214）           │  │
  │   │ • Qwen Provider（Qwen3-VL-Flash / Qwen3-VL / Qwen3.8-Omni）       │  │
  │   │ • BYOM Provider（任意 OpenAI-Compatible 视觉模型端点）             │  │
  │   └──────────────────────────────────────────────────────────────────┘  │
  └─────────────────────────────────────────────────────────────────────────┘
                                       │
                      对外单点入口（Rust SDK / HTTP+SSE / MCP）
```

### 2.2 `DeviceNode` 窄边界契约（同进程 / 远端零侵入切换核心）

```rust
#[async_trait]
pub trait DeviceNode: Send + Sync {
    /// 1. 订阅常驻视频帧流（输出带 seq、ts、is_keyframe、dirty_rects 的流）
    async fn subscribe_frames(&self, cfg: StreamConfig) -> Result<FrameStream>;

    /// 2. 只读环境扫描（屏幕几何、默认浏览器、已装 App 清单、当前前台上下文）
    async fn scan(&self, req: ScanRequest) -> Result<ScanResult>;

    /// 3. 按严格顺序执行一批原子操作，逐条返回结构化回执
    ///    注意：以批次 Vec<AtomOp> 透传，确保拆分为远端服务时，
    ///    拖拽插值/组合键等高频序列仅需 1 次网络 RTT，在设备本地按精确毫秒节拍执行。
    async fn execute_atoms(&self, batch: Vec<AtomOp>) -> Result<Vec<AtomReceipt>>;

    /// 4. 毫秒级紧急中断：清空待执行队列，并自动对所有 held 状态键位/指针补发 up
    async fn emergency_stop(&self) -> Result<()>;
}
```

### 2.3 Rust Workspace 四大核心 Crate 分工

| Crate 名称 | 所属部署侧 | 职责与边界约束 |
| :--- | :--- | :--- |
| `omni-cua-protocol` | 公共纯类型 | 零 OS/网络依赖的纯数据契约：`FramePacket`、`DeviceProfile`、`AtomOp`、`AtomReceipt`、`SseEvent`、`DeviceEndpoint`。 |
| `omni-cua-capture` | `DeviceRuntime` | 五端常驻视频流采集 + L1 瓦片差分门控 + `LatestFrame` 无锁槽。零模型依赖。 |
| `omni-cua-action` | `DeviceRuntime` | **独立抽离层**。`SystemScanner` + `CoordMapper` + 13 原语五端原生执行器 + `ActiveState` 急停保护 + `AtomComposer` 纯函数宏展开器。零模型、零采集依赖，可完全独立单测与复用。 |
| `omni-cua-model` | `SessionBrain` | 极薄 `ModelTransport` 适配层（DeepSeek / 千问 / BYOM），屏蔽协议、图像编码与坐标规范差异，云端与本地透明。 |
| `omni-cua-runtime` | `SessionBrain` / 入口 | 单一闭环主干、Append-Only 上下文与 KV Cache 保护、`LocalDeviceNode` / `RemoteDeviceNode` 绑定，对外暴露 Rust SDK、HTTP+SSE 与 MCP Server。 |

---

## 3. 核心技术深解：三层增量视觉加速体系

之所以强调视频流而不是静态截图，本质在于**消除无变化像素的重复采集、传输与视觉重算**。受限于当前通用云端大模型接口（H.264 增量仅省传输带宽，服务端收到后仍需解码为完整帧进入 ViT），`omni-cua` 将增量视觉加速明确划分为 **L1 / L2 / L3 三层**，清晰界定一期立即落地能力与二期推理引擎演进接口：

### 3.1 L1 层：端侧常驻视频流 + 毫秒级瓦片差分门控（一期必做，全模型通用）
1. **常驻零阻塞采集**：后台采集线程以设备原生硬件流水线（30–60fps）持续产帧，彻底消除“需要看屏时才临时调用截屏 API 并等待编码”的串行开销。
2. **极速瓦片差分（Tile-based Perceptual Diff）**：
   * 每帧在 Rust 内存中降采样为极小灰度签名（如 `64×40`，划分为 `16×10` 瓦片网格），单帧耗时 `<0.5ms`；
   * **静止门控**：变化比例低于阈值（如 `0.25%`）时直接跳过，静止画面期间向模型发送的无效请求为 **0**；
   * **脏矩形连通域提取（`dirty_rects[]`）**：用连通域合并所有变化的相邻瓦片，得到精确的归一化变化包围盒列表；
   * **关键帧（`is_keyframe`）与局部裁剪（Dirty Crop）**：全屏大变（如切换应用，`changed > 35%`）标记 `is_keyframe = true` 推送整帧（统一缩放长边至 `1280px`）；局部小变（如弹窗/输入框变化，`changed < 30%`）在支持裁剪的模式下仅推送局部清晰 Crop + 坐标偏移，进一步削减视觉 Token；
   * **动作后观测**：一轮输入全部执行并取得回执后，等待界面稳定，即使画面没有变化也向模型反馈最新观测和回执。相同图片可复用。达到等待上限时说明画面可能仍在变化，未取得新样本时说明画面可能早于操作。空闲时继续用 Diff 过滤静止帧。
   * **进展与终态**：模型根据反馈决定继续、换策略、报告受阻或申请完成。连续 `max_stagnant_steps` 轮画面重复时仅提醒一次，有新画面后重新计数。Runtime 校验回执和观测时效，执行急停、步数和时间限制。模型明确报告受阻时返回 `task_stagnated` 并保留原因。最后一个允许的动作仍可交给模型判断结果，继续请求超预算的动作或任务超时返回 `task_failed`。

### 3.2 L2 层：Prefix KV Cache 复用（一期必做，全模型通用）
* **底层原理（Key 与 Value 的本质）**：
  * Transformer 将整个多模态会话（文本 Token + 画面视觉 Token）展平为一维序列。每个 Token $i$ 在每一层经线性投影产生两个向量：
    * **Key ($K_i$)**：**检索标签/索引特征**（表征“该 Token 是什么、在屏幕哪个位置、与哪些上下文相关”）。生成下一动作时，用当前 Query $Q$ 与所有历史 $K_i$ 做点积计算注意力权重；
    * **Value ($V_i$)**：**实际语义载荷**（表征“被关注时贡献出的具体信息内容”）。按注意力权重对历史 $V_i$ 加权聚合送入后续层。
  * **KV Cache** 将历史所有 Token 的 $(K, V)$ 缓存在显存中（如 DeepSeek-V4.1-Flash 采用压缩架构将 KV 体积压至前代 1/4）。新帧到来时只需计算新追加 Token 的 $(K_{\text{new}}, V_{\text{new}})$，前序所有历史帧与指令 **零重算**。
* **工程红线（Append-Only 不可变前缀铁律）**：
  * Prefix KV Cache 要求前缀 Token **逐位完全一致**，任意一处修改都会导致后续整段缓存雪崩失效；
  * `session-runtime` 强制保证：**`[System Prompt + AtomOp 语法 + 初始 DeviceProfile]` 永久固定于消息最前端，严禁写入动态时间戳或实时变化的窗口标题**；所有新变化帧、前台窗口变更与动作回执**一律只往对话末尾追加**，达上下文上限时再做整段压缩切分。

### 3.3 L3 层：ViT 内部 Patch 级增量编码（一期预留协议，二期私有化演进）
* **解决什么问题**：标准 ViT 只要画面变动 1 个像素，整屏几百上千个视觉 Patch 仍须全部重跑 20–30 层 Transformer。
* **实现机制（Training-Free 推理引擎优化）**：
  1. **脏 Patch 划分**：依据 `dirty_rects` 或第一层 Embedding 相似度，将整屏 Patch 分为静态集 $S_{\text{static}}$（80%–95%）与变化集 $S_{\text{dirty}}$（5%–20%）；
  2. **逐层稀疏前向 + 特征/KV 复用**：在 ViT 第 $l$ 层，仅对 $S_{\text{dirty}}$ 计算新的 $Q_t, K_t, V_t$ 和高开销 FFN；$S_{\text{static}}$ 直接复用上一帧在显存中缓存的第 $l$ 层 $(K_{t-1}, V_{t-1})$ 与输出特征；$S_{\text{dirty}}$ 做 Attention 时查询 `[静态历史 K/V ∪ 脏区新 K/V]`，在保留全屏全局空间上下文的同时砍掉 80%+ ViT 计算量；
  3. **M-RoPE 脏 Token 裁剪与周期 I 帧刷新**：结合多模态 3D 时空位置编码跳过冗余背景 Token 传入主 LLM，并在 `is_keyframe = true` 或连续 $N$ 帧后触发全量 ViT 重建缓存防误差漂移。
* **一期接口预留**：`FramePacket` 原生携带 `is_keyframe: bool` 与 `dirty_rects: Vec<RectNorm>`。调云端 API 时用于 L1 门控/裁剪；二期一旦对接自建增量 ViT 推理引擎（如魔改私有千问 `Qwen3-VL`/`Qwen3.5` 推理内核），采集端与传输协议**零改动直接生效**。

---

## 4. 独立层设计：`platform-action`（系统扫描 + 原子化 Action IR）

将“摸清设备有什么”与“如何把原子动作精准落到当前 OS”完全独立抽离为 `omni-cua-action`，彻底与模型推理、视频采集解耦。

### 4.1 左侧能力：`SystemScanner`（五端只读环境扫描）
对外统一返回标准化 `DeviceProfile`：

```json
{
  "os": "macos | windows | linux | android | ios",
  "display": {
    "origin": [0, 0],
    "logical_size": [1512, 982],
    "physical_size": [3024, 1964],
    "scale_factor": 2.0,
    "rotation": 0
  },
  "default_browser": { "id": "company.thebrowser.Browser", "name": "Arc" },
  "foreground": { "app_id": "com.apple.finder", "title": "Desktop" },
  "installed_apps": [
    { "id": "com.google.Chrome", "name": "Google Chrome", "category": "browser" },
    { "id": "com.apple.Safari", "name": "Safari", "category": "browser" }
  ]
}
```

### 4.2 右侧能力：13 个最小正交原子原语（`AtomOp`）
五端底层 Driver **只实现这 13 个不可再分的原子方法**，严禁在平台 Driver 内重复实现复合逻辑：

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AtomOp {
    // ── 1. 指针与多点触控原子 (4) ──
    /// 将指定 pointer_id（桌面默认 0，移动多指用 0,1,...）移至归一化坐标 [0.0, 1.0]
    PointerMove { x: f32, y: f32, #[serde(default)] pointer_id: u8 },
    PointerDown { button: PointerButton, #[serde(default)] pointer_id: u8 },
    PointerUp   { button: PointerButton, #[serde(default)] pointer_id: u8 },
    Wheel       { dx: i32, dy: i32 },

    // ── 2. 键盘与剪贴板原子 (5) ──
    /// KeyCode 涵盖修饰键(Primary/Meta/Ctrl/Alt/Shift)、字符键与系统键(Home/Back/Recents/Esc/Enter)
    KeyDown      { key: KeyCode },
    KeyUp        { key: KeyCode },
    /// 原子 Unicode 文本注入（不依赖键盘物理布局）
    TextInput    { text: String },
    ClipboardSet { text: String },
    ClipboardGet,

    // ── 3. 系统扫描与原生意图原子 (3) ──
    ScanDevice,
    ScanApps { query: Option<String> },
    /// 调 OS 原生打开：AppId 拉起或聚焦指定应用，Url 由系统默认浏览器打开
    OsOpen   { target: OpenTarget },

    // ── 4. 时序控制原子 (1) ──
    Sleep { ms: u32 },
}
```

### 4.3 纯函数组合器（`AtomComposer`）：以原子拼出全部复杂操作
所有高频动作均在公共层确定性展开为 `Vec<AtomOp>`，确保五端行为、节拍与手感完全一致：

| 复合操作 | 确定性原子展开序列（`Vec<AtomOp>`） |
| :--- | :--- |
| **单击 `click(x, y)`** | `PointerMove(x,y,0)` → `PointerDown(Left,0)` → `Sleep(30)` → `PointerUp(Left,0)` |
| **双击 `double_click(x, y)`** | `click(x,y)` → `Sleep(50)` → `click(x,y)` |
| **右键 `right_click(x, y)`** | `PointerMove(x,y,0)` → `PointerDown(Right,0)` → `Sleep(30)` → `PointerUp(Right,0)` |
| **长按 `long_press(x, y, ms)`** | `PointerMove(x,y,0)` → `PointerDown(Touch,0)` → `Sleep(ms)` → `PointerUp(Touch,0)` |
| **拖拽/滑动 `drag(A→B, ms)`** | `PointerMove(A,0)` → `PointerDown` → 按 10ms 步长线性/缓动插值 `[PointerMove(P_i,0), Sleep(10)]` → `PointerUp` |
| **双指缩放 `pinch`** | 双指 `PointerMove(A1,0)`+`(B1,1)` → 双指 `PointerDown(Touch,0/1)` → 同步插值移动 → 双指 `PointerUp` |
| **组合键 `Cmd/Ctrl+Shift+T`** | `KeyDown(Primary)` → `KeyDown(Shift)` → `KeyDown(T)` → `Sleep(20)` → `KeyUp(T)` → `KeyUp(Shift)` → `KeyUp(Primary)` |
| **稳健中文/长文本粘贴** | `ClipboardSet(text)` → `KeyDown(Primary)` → `KeyDown(V)` → `Sleep(20)` → `KeyUp(V)` → `KeyUp(Primary)` |
| **系统全局搜索兜底** | Mac: 组合键 `Meta+Space` / Win·Linux: `KeyDown/Up(Meta)` → `Sleep(150)` → `TextInput(name)` → `KeyDown/Up(Enter)` |

### 4.4 统一坐标映射（`CoordMapper`）与防卡键保护（`ActiveState`）
* **归一化坐标铁律**：上层模型与 `AtomOp` 全部使用 `[0.0, 1.0]` 归一化坐标，由各端 `CoordMapper` 根据实时 `DisplayInfo` 在执行前做精确反算，彻底隔离 Retina 2x/3x、Windows DPI 缩放、副屏负坐标和移动端横竖屏翻转。
* **防卡键急停闭环**：`DeviceRuntime` 本地维护 `ActiveState { held_keys: HashSet<KeyCode>, held_pointers: HashSet<(u8, PointerButton)> }`。任何时刻触发 `emergency_stop()`，立即终止未执行批次并按 `ActiveState` 自动补发所有 `KeyUp` / `PointerUp`，绝不遗留按死键位。

---

## 5. 五端底层采集、扫描与原生操控技术细节矩阵

| 平台 | `capture-stream` 常驻视频流 | `SystemScanner` 只读扫描 | `AtomOp` 原生注入实现 | 关键坑点与工程红线 |
| :--- | :--- | :--- | :--- | :--- |
| **macOS** | `ScreenCaptureKit`（GPU 硬件零拷贝帧流） | • 默认浏览器：`LaunchServices` (`LSCopyDefaultHandlerForURLScheme("https")`)<br>• 已装 App：扫 `/Applications`、`~/Applications`、`/System/Applications` 的 `Info.plist`（拿真实 `CFBundleIdentifier` + 本地化名）<br>• 前台：`lsappinfo` | • 指针/键/滚轮：`core-graphics` 调 `CGEventPost(kCGHIDEventTap)`<br>• `TextInput`：`CGEventKeyboardSetUnicodeString`（中文长串可组合 `NSPasteboard` + `Cmd+V`）<br>• `OsOpen`：`open -b <bundle_id>` / `open <url>` | ① 抓屏是 2x 物理像素，**`CGEvent` 吃 1x 逻辑点**，必除 `backingScaleFactor` 并加副屏原点偏移；<br>② 需授“屏幕录制”+“辅助功能”权限；<br>③ 密码框安全输入模式会拦截合成按键。 |
| **Windows** | `DXGI Desktop Duplication` / `Windows.Graphics.Capture` (WGC) | • 默认浏览器：注册表 `HKCU\...\UrlAssociations\https\UserChoice`<br>• 已装 App：`shell:AppsFolder` (AUMID) + 注册表 `App Paths`<br>• 前台：`GetForegroundWindow` + 进程名 | • 指针/键/滚轮：`windows-rs` 直调 Win32 `SendInput` (`MOUSEEVENTF_ABSOLUTE \| MOUSEEVENTF_VIRTUALDESK`)<br>• `TextInput`：`KEYEVENTF_UNICODE` 注入 UTF-16<br>• `OsOpen`：`explorer.exe <url>` / `shell:AppsFolder\<aumid>` | ① 进程首行必调 `SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2)`；<br>② 绝对鼠标坐标范围是 **`0..65535` 虚拟桌面整数空间**（需算 `SM_XVIRTUALSCREEN / SM_CXVIRTUALSCREEN`）；<br>③ 操作管理员窗口需提权绕过 UIPI。 |
| **Linux** | • X11：`MIT-SHM`（1080p `<6ms`）<br>• Wayland：`xdg-desktop-portal` ScreenCast + PipeWire | • 默认浏览器：`xdg-settings get default-web-browser`<br>• 已装 App：解析 `/usr/share/applications/*.desktop` 与 `~/.local/share/applications/*.desktop`<br>• 前台：X11 `_NET_ACTIVE_WINDOW` / Compositor IPC | • X11：`x11rb` 调 `XTest` 扩展<br>• Wayland：内核 `/dev/uinput` 注册虚拟绝对坐标指针 + 虚拟键盘（合成器通吃），或 `RemoteDesktop` Portal + `libei`<br>• `OsOpen`：`xdg-open <url>` / `gtk-launch <desktop_id>` | ① `/dev/uinput` 需配 udev 规则或用户加入 `input` 组；<br>② X11/Wayland 剪贴板需对应适配 X11 Selection / `wl-clipboard` 协议。 |
| **Android** *(USB / 局域网通用能力)* | 直连 **`scrcpy-server` 视频 TCP Socket**，硬件 `MediaCodec` H.264 裸流解码（30–60fps，~30ms） | • 默认浏览器：常驻 ADB `cmd package resolve-activity -a VIEW -d https://...`<br>• 已装 App：`pm list packages`<br>• 前台：`dumpsys window` | • 直发 **`scrcpy` 二进制控制 Socket**（`<10ms`，零 fork）：`INJECT_TOUCH_EVENT`（含 `pointer_id` 多点触控）、`INJECT_KEYCODE`、`INJECT_SCROLL_EVENT`<br>• `ClipboardSet` + 粘贴：`TYPE_SET_CLIPBOARD(paste=true)` 一包直贴中文<br>• `OsOpen`：`am start` / `VIEW Intent` | ① **严禁使用慢速 `adb shell input`**（单次 300–800ms）；<br>② `scrcpy` 吃**当前旋转方向下的物理像素**，旋转时宽高实时翻转；<br>③ 银行/密码页 `FLAG_SECURE` 系统级黑屏不可强绕。 |
| **iOS** *(USB / 局域网通用能力)* | 直拉 **WebDriverAgent (WDA)** 内置 **MJPEG 实时视频流端口**（如 `:9100`） | • 模拟器：`xcrun simctl listapps`<br>• 真机：`usbmuxd` / WDA `/wda/activeAppInfo` 与已装 Bundle ID 列表 | • HTTP Keep-Alive 直连 **WDA 控制端口**（如 `:8100`）：`POST /session/{id}/actions`（W3C 指针与多指轨迹）、`/wda/keys`、`/wda/setPasteboard`、`/wda/pressButton`、`/wda/apps/launch` | ① **WDA 全吃逻辑点（Points）而非 2x/3x 物理像素**，必按 `GET /window/size` 换算并随旋转联动；<br>② 保持长连接复用以压低单步 HTTP 延迟。 |

---

## 6. 移动端连接层解耦契约（一期 vs 二期边界）

一期不做移动端连接层运维基础设施（不负责拉起/守护 `adb forward`、`iproxy`、局域网设备扫描或断线重连池），仅将**操作 Android 与 iOS 的采集、扫描、原子执行做为完整通用能力**，通过统一 `DeviceEndpoint` 接收外部已就绪的 USB 转发端口或局域网 IP 端点：

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeviceEndpoint {
    /// 操作当前运行 DeviceRuntime 的本机桌面 (macOS / Windows / Linux)
    LocalDesktop,

    /// 操作 Android 设备（USB 端口转发或局域网可达 IP，协议完全一致）
    AndroidScrcpy {
        video_addr: String,    // 例: "127.0.0.1:27183" (USB) 或 "192.168.1.50:27183" (LAN)
        control_addr: String,  // scrcpy 二进制控制 Socket 地址
        adb_target: String,    // 用于 SystemScanner 与 am start，如 "192.168.1.50:5555" 或 serial
    },

    /// 操作 iOS 设备（模拟器或真机；USB usbmuxd 转发或局域网可达 IP，协议完全一致）
    IosWda {
        wda_base_url: String,     // 例: "http://127.0.0.1:8100" (USB) 或 "http://192.168.1.60:8100" (LAN)
        mjpeg_stream_url: String, // 例: "http://127.0.0.1:9100" 或 "http://192.168.1.60:9100"
        udid: Option<String>,
    },
}
```

> **二期演进**：二期新增独立 `omni-cua-connector` 模块，负责设备自动发现、配对、保活与动态产出 `DeviceEndpoint`，**一期所有采集与操控代码零修改直接复用**。

---

## 7. 模型适配层（`model-transport`）与云端/本地透明接入

### 7.1 统一配置规范
云端与本地对主干完全透明，仅通过配置文件切换 `base_url` 与参数：

```toml
[model]
provider = "deepseek"                      # deepseek | qwen | openai_compatible
model = "deepseek-flash"                   # deepseek-flash | qwen3-vl-flash | qwen3.8-omni-flash-realtime | 自定义名
base_url = "https://api.deepseek.com/v1"   # 云端 API 或本地推理端点如 http://127.0.0.1:8000/v1
api_key_env = "DEEPSEEK_API_KEY"           # 本地无鉴权模型可留空
coord_space = "normalized_1000"            # normalized_1000 | normalized_1 | pixel_resized
image_max_long_edge = 1280                 # 统一缩放长边，贴合模型视觉预算
stream = true
```

### 7.2 三大内置插槽说明
1. **DeepSeek Provider（内置主力）**：默认 `deepseek-flash`（`DeepSeek-V4.1-Flash-1214`）。采用 `1280px` 长边控制单图不超过 1024 tokens，严格保持静态前缀不变以吃满 1/4 HBM KV Cache 命中率，流式解析批量动作指令。
2. **千问 Provider（内置主力）**：默认 `qwen3-vl-flash` / `qwen3-vl`（支持云端百炼或本地 vLLM/SGLang 私有化部署）；同时支持 `qwen3.8-omni-flash-realtime` 的长连接追帧协议（`input_image_buffer.append`），在 Adapter 内部抹平协议差异，向上输出同一条 `Stream<ModelEvent>`。
3. **BYOM（用户自定义模型）**：任意兼容 OpenAI `/v1/chat/completions`（带 `image_url` base64 与 `stream: true`）的第三方云端或用户自研模型，通过配置 `base_url`、`coord_space`、`extra_body` 零改代码接入。

---

## 8. 对外单点接口与 SSE 事件协议

对外同时支持 **Rust SDK**、**HTTP + SSE** 与 **MCP Server** 三种形态（底层共享同一套核心契约）：

### 8.1 两种调用模式
1. **托管任务闭环（Task Mode）**：
   * `POST /v1/sessions`（绑定 `DeviceEndpoint` 或远端 `DeviceNode` 地址 + `ModelConfig`）→ 返回 `session_id`
   * `POST /v1/sessions/{id}/tasks`（入参：`goal`、`max_steps`、`max_stagnant_steps?`、`timeout_ms`、`dry_run?`）→ 返回 **`text/event-stream` (SSE)**
   * `POST /v1/sessions/{id}/stop` → 立即触发 `emergency_stop()`
2. **原子直调模式（Atom Mode，供外部 Agent 自行编排时直调）**：
   * `GET /v1/sessions/{id}/scan` → 触发 `ScanDevice` / `ScanApps` 返回 `DeviceProfile`
   * `POST /v1/sessions/{id}/atoms` → 直接提交 `Vec<AtomOp>`（或宏指令）执行并返回 `Vec<AtomReceipt>`

### 8.2 标准 SSE 事件流定义

| `event` 类型 | 触发时机 | 关键载荷字段 |
| :--- | :--- | :--- |
| `session_ready` | 会话初始化与首次扫描完成 | `session_id`, `device_profile`, `deploy_mode (local\|remote)` |
| `frame_delta` | 交付新采样帧，动作后采样的变化率可以为 0 | `frame_seq`, `ts_ms`, `is_keyframe`, `changed_ratio`, `dirty_rects[]` |
| `action_planned` | 模型流式解析出一条完整动作或原子批次 | `step`, `atoms[]`, `raw_macro?` |
| `action_executed` | `DeviceNode` 返回原子批次执行回执 | `step`, `receipts[]`, `elapsed_ms`, `foreground_app` |
| `usage_update` | 每轮模型推理结束 | `prompt_tokens`, `prompt_cache_hit_tokens`, `completion_tokens`, `ttft_ms` |
| `task_completed` / `task_failed` / `task_cancelled` / `task_stagnated` | 明确终态（必选其一，严禁静默结束） | `reason`, `summary?`, `error_code?`, `total_steps`, `total_elapsed_ms` |

---

## 9. 目标目录结构与开源参考基线

### 9.1 推荐 Rust Workspace 目录树
```text
omni-cua/
├── Cargo.toml
├── docs/
│   ├── 01-architecture-design.md
│   └── 02-e2e-test-plan.md
└── crates/
    ├── omni-cua-protocol/       # 纯类型契约（AtomOp / FramePacket / DeviceProfile / SseEvent）
    ├── omni-cua-capture/        # 5端常驻采集 + L1 瓦片差分门控
    ├── omni-cua-action/         # 【独立层】SystemScanner + CoordMapper + 13原语5端执行 + AtomComposer
    ├── omni-cua-model/          # DeepSeek / Qwen / BYOM 薄适配层
    ├── omni-cua-node-server/    # 可选独立二进制：远端 DeviceNode 服务端（WS/gRPC）
    └── omni-cua-runtime/        # 单主干 SessionBrain + HTTP/SSE + MCP Server + CLI
```

### 9.2 核心开源参考基线
* **纯 Rust 跨桌面硬件采流与原生注入**：参考 [lymvista/DeskDive](https://github.com/lymvista/DeskDive)（`MIT-SHM` `<6ms` 采集、macOS `CGEvent` / Windows `windows-rs` 物理像素与 DPI 处理、安全原生启动器）；
* **流式动作边吐边执行与局部差分门控**：参考 [walidboulanouar/freefall](https://github.com/walidboulanouar/freefall)（行式流式解析、`ChangeGate` + `diff_box` 局部裁剪、六段时钟延迟埋点）与 [wr-web/openskydive](https://github.com/wr-web/openskydive)（16×10 瓦片连通域脏矩形与 `ui_ready` 状态机）；
* **移动端高速视频流与原生控制协议**：复用 [Genymobile/scrcpy](https://github.com/Genymobile/scrcpy)（Android 硬件 H.264 视频流 + 二进制控制 Socket）与 [appium/WebDriverAgent](https://github.com/appium/WebDriverAgent)（iOS MJPEG 视频流 + W3C Actions Keep-Alive 控制）。

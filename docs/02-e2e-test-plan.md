---
layer: K2
authority: contract
---

# omni-cua 用户端端到端（E2E）测试用例集（v1.1 定稿）

**v1.1 仍是现行基线。** 本次入口取证说明须独立评审，未合入前以已发布的 v1.1 为准。用例中的补充输入只用于定位问题，不替代原任务。分项计分与轨迹核验等调整见 [v1.2 评审稿](plans/e2e-v1.2.md)，在独立契约评审通过并正式切换前不生效。

**按入口核验证据。** 所有用例从真实外部接口发起，核对真实设备或模拟器的物理结果与性能。禁止用内部 Mock、构造的状态或受控流冒充真实模型端到端通过。

| 验证范围 | 必需证据 |
|---|---|
| 托管任务（HTTP + SSE、SDK、MCP） | 真实常驻视频流、真实模型端点、完整任务事件流及唯一终态。HTTP 采集完整 SSE，SDK 和 MCP 核对对应事件 |
| 明确指定的原子直调（E2E-17、E2E-09 的原子路径） | 真实设备或模拟器的常驻视频、原子批次、逐项回执或中断错误、实际落点或输入状态及耗时。直调不产生模型请求和任务 SSE，不能据此认定托管任务通过 |
| 补充工程验证 | 受控模型流、同机回环、单项用户操作分别记录，不能替代用例要求的真实模型、跨机部署或完整操作链 |

---

## 1. 测试覆盖矩阵

| 覆盖维度 | 覆盖范围 |
| :--- | :--- |
| **目标平台（5 端全覆盖）** | macOS（含 Retina 2x & 多屏）、Windows（含 150%/200% DPI & 多屏）、Linux（X11 & Wayland）、Android（USB 转发 & 局域网 TCP）、iOS（USB usbmuxd & 局域网 WDA，模拟器/真机） |
| **核心技术验证** | L1 静止门控与脏矩形提取、L2 Prefix KV Cache 命中率、SSE 流式边吐边执行、`SystemScanner` 环境感知、13 原语纯原子组合、`CoordMapper` 坐标精度、`ActiveState` 防卡键急停 |
| **模型覆盖（零代码切换）** | 云端 `deepseek-flash`（V4.1-Flash-1214）、云端/本地千问（`qwen3-vl-flash` / `qwen3.8-omni`）、用户自定义 OpenAI-Compatible 模型（BYOM） |
| **部署模式覆盖** | 默认同进程部署（`LocalDeviceNode`）与跨机远端拆分布署（`RemoteDeviceNode`） |

---

## 2. 端到端测试用例明细（E2E-01 ~ E2E-22）

### 用例组 A：五端核心闭环（系统扫描 + 原生意图直达 + 视频流交互）

#### E2E-01 · macOS：未知浏览器系统探测 + 网页访问与滚屏
* **目标平台**：macOS（Retina 2x，前置条件：机器仅安装 Safari 或 Arc，不安装 Chrome，任务指令中**不告知**模型具体浏览器名）
* **用户输入**：`POST /v1/sessions/{id}/tasks`，`goal = "打开这台电脑上的浏览器，访问 https://example.com，然后将页面滚动到底部"`
* **预期端到端行为**：
  1. 会话初始化时 `SystemScanner` 扫出系统默认浏览器与真实 `installed_apps` 列表并固化在静态前缀；
  2. 模型读取设备清单后直接下发 `os_open(Url("https://example.com"))` 或 `os_open(AppId(<真实BundleID>))`；
  3. 视频流感知页面渲染稳定后，执行原子 `wheel` 滚动至页面底部并输出 `done`。
* **验收标准（Pass Criteria）**：
  * 一次精准唤起本机真实存在的浏览器，**0 次**因盲猜 `"Google Chrome"` 导致的 `APP_NOT_FOUND` 报错；
  * 浏览器最终真实停留在 `https://example.com` 且页面已滚动至底部；
  * SSE 完整按序输出 `session_ready` → `action_planned` → `action_executed` → `task_completed`。

**补充输入，仅作分项诊断。** 分别检查指定应用、系统默认浏览器和本地 WebKit 长页。三项都通过仍需独立验证上述完整链路。

* **用户输入（01-safari）** `goal = "打开 Safari 浏览器。"`
* **用户输入（01-browser）** `goal = "打开这台电脑的默认浏览器，访问 https://example.com。"`
* **用户输入（01-scroll）** `goal = "将当前网页滚动到底部。"`

#### E2E-02 · Windows：150% DPI 缩放下系统扫描 + 中文混合输入与剪贴板校验
* **目标平台**：Windows 11（显示器缩放设置为 150%，开启中文输入法）
* **用户输入**：`goal = "打开记事本，输入'你好 omni-cua 测试 123'，然后全选并复制到剪贴板"`
* **预期端到端行为**：
  1. `SystemScanner` 识别 150% DPI 与记事本 AUMID/路径；
  2. `os_open` 拉起记事本并置顶；
  3. 经由原子组合（`clipboard_set` + `Primary+V` 或 `KEYEVENTF_UNICODE`）注入文本，再执行 `Primary+A`、`Primary+C`。
* **验收标准（Pass Criteria）**：
  * 记事本内容与 `"你好 omni-cua 测试 123"` **逐字 100% 一致**，无中文输入法候选框阻塞或乱码丢字；
  * 150% DPI 缩放下编辑区点击坐标精准命中窗口内部；
  * 通过原子 `clipboard_get` 读回的系统剪贴板内容与输入文本完全一致。

#### E2E-03 · Linux（X11 & Wayland）：默认浏览器启动 + 表单点击与提交
* **目标平台**：Linux X11（`MIT-SHM + XTest`）与 Linux Wayland（`Portal+PipeWire + /dev/uinput`）各执行一次
* **用户输入**：`goal = "打开默认浏览器访问本地测试页 http://127.0.0.1:8080/form，点击页面上第二个按钮，在输入框填入 'linux-ok' 并回车提交"`
* **预期端到端行为**：`SystemScanner` 解析 `.desktop` 与 `xdg-settings` 默认浏览器，拉起页面后基于常驻视频流完成精准点击、文本输入与回车提交。
* **验收标准（Pass Criteria）**：
  * 本地测试页服务端收到合法表单提交且字段值为 `linux-ok`；
  * 第二按钮点击状态真实触发；
  * X11 单帧采集延迟 p50 `<8ms`，Wayland `<15ms`。

#### E2E-04 · Android（USB 转发 & 局域网双模式）：`scrcpy` 高速流 + 系统设置中文搜索
* **目标平台**：Android 真机或模拟器；**分别**传入 USB 转发 `DeviceEndpoint`（`127.0.0.1:27183`）与局域网 `DeviceEndpoint`（`<LAN_IP>:27183`）执行两次
* **用户输入**：`goal = "打开系统设置，点击顶部搜索框输入'蓝牙'，并点进蓝牙设置页面"`
* **预期端到端行为**：
  1. `capture-stream` 直连 `scrcpy` H.264 视频 Socket 实时解帧；
  2. `SystemScanner` 探测设置包名并通过 `os_open` 拉起；
  3. 经 `scrcpy` 二进制控制 Socket 完成点击与 `TYPE_SET_CLIPBOARD(paste=true)` 中文瞬间粘贴，并点入搜索结果。
* **验收标准（Pass Criteria）**：
  * USB 与局域网两种端点均完整通过；
  * 单条点击原子回执耗时 **`<30ms`**（确认走的是 `scrcpy` 二进制通道而非慢速 `adb shell input`）；
  * 手机最终真实停留在系统“蓝牙”设置页面，中文搜索无乱码。

#### E2E-05 · iOS（USB usbmuxd & 局域网 WDA 双模式）：MJPEG 实时流 + 设置页滑动与导航
* **目标平台**：iOS 真机或 3x Retina 模拟器；**分别**传入 USB 转发 WDA 端点与局域网 WDA 端点执行两次
* **用户输入**：`goal = "打开系统设置，向下滑动找到'通用'并点进去，然后打开'关于本机'"`
* **预期端到端行为**：
  1. 拉取 WDA MJPEG 实时流并从 `SystemScanner` 获取当前逻辑点尺寸（Points）；
  2. `os_open(AppId("com.apple.Preferences"))` 唤起系统设置；
  3. 原子组合 `swipe` 平滑滑动，经 `CoordMapper` 换算逻辑点精准点击“通用 → 关于本机”。
* **验收标准（Pass Criteria）**：
  * USB 与局域网两种端点均完整通过；
  * 3x Retina 屏幕上逻辑点换算零偏移，无点击落空；
  * 最终屏幕真实展示“关于本机”页面内容。

---

### 用例组 B：增量视频流（L1）、Prefix KV Cache（L2）与流式实时性验证

#### E2E-06 · L1 静止门控与局部脏矩形唤醒验证
* **目标平台**：桌面端（macOS / Windows / Linux 任一）
* **前置条件**：设备处于静止空白桌面；外部测试脚本在任务启动 **5 秒后**才在屏幕右下角弹出一个 `300×180px` 的“任务就绪”确认对话框。
* **用户输入**：`goal = "持续观察屏幕，等待'任务就绪'弹窗出现后立即点击弹窗上的'确定'按钮"`
* **预期端到端行为**：前 5 秒内采集流保持 30fps 运行，L1 瓦片差分判定画面无变化并抑制向模型发送帧；第 5 秒弹窗出现瞬间触发局部 `dirty_rects` 变化，立即唤醒模型完成点击。
* **验收标准（Pass Criteria）**：
  * 静止的 5 秒窗口内，发往模型的无效视觉请求次数为 **0**（或不超过 1 次可选心跳）；
  * SSE `frame_delta` 事件中 `dirty_rects` 精确覆盖右下角弹窗局部区域（`changed_ratio < 0.15`）；
  * 弹窗出现后被准确点击关闭。

#### E2E-07 · L2 多轮连续操作 Prefix KV Cache 命中率验证
* **目标平台**：桌面端或移动端，使用 `deepseek-flash`
* **用户输入**：一个需要连续 **8 步以上**页面导航、填表与确认的多步操作任务（如在本地多页向导应用里完成 4 步注册表单）。
* **预期端到端行为**：`session-runtime` 严格执行 Append-Only 规则，永不篡改静态前缀与已发送历史帧，仅在末尾追加新变化帧与回执。
* **验收标准（Pass Criteria）**：
  * 校验 SSE `usage_update` 中模型官方返回的 `prompt_cache_hit_tokens`；
  * 第 2 步至最后一步的**平均 Prefix KV Cache 命中率 ≥ 75%**；
  * 完整完成全部多步表单操作。

#### E2E-08 · SSE 流式边吐边执行与外部实时可观测验证
* **目标平台**：桌面端（打开空白文本编辑器并已获得焦点）
* **用户输入**：`goal = "依次输入三行内容：第一行 alpha、第二行 beta、第三行 gamma，每行后按回车"`，外部客户端实时订阅 SSE 并打本地时间戳。
* **预期端到端行为**：模型流式输出连续动作序列；主干在解析出第一条完整动作（输入 `alpha`）时立即提交 `execute_atoms`，无需等待整段模型输出完毕。
* **验收标准（Pass Criteria）**：
  * 第 1 条 `action_executed` 的执行完成时间戳**早于**当轮模型响应流的结束时间戳；
  * 外部 SSE 订阅端按真实发生顺序实时收到全部 `action_planned` / `action_executed` 事件，非任务结束一次性吐出；
  * 编辑器最终内容严格为三行 `alpha` / `beta` / `gamma`。

---

### 用例组 C：多屏异构 DPI、旋转自适应与异常降级验证

#### E2E-09 · 多屏异构缩放（含副屏负坐标）九宫格靶心精准点击
* **目标平台**：macOS（主屏 2x Retina + 左侧副屏 1x，副屏 X 为负坐标）与 Windows（主屏 150% + 副屏 100%）
* **前置条件**：在主屏与副屏的四角、四边中点与中心各渲染 9 个 `24×24px` 编号靶心按钮（共 18 个），点击即变绿并记录真实落点偏差。
* **用户输入**：通过原子/任务接口依次点击全部 18 个靶心。
* **验收标准（Pass Criteria）**：
  * 主屏与副屏全部 18 个靶心命中率 **100%**；
  * 点击真实落点与靶心中心像素偏差 **`<5px`**。

#### E2E-10 · 移动端竖屏 ↔ 横屏动态旋转坐标自适应
* **目标平台**：Android（`scrcpy`）与 iOS（`WDA`）各测一次
* **前置条件**：打开支持自动旋转的测试 App，在竖屏顶部与横屏右下角分别放置目标按钮。
* **用户输入**：先点击竖屏顶部按钮；随后触发设备旋转 90° 至横屏，再执行点击横屏右下角按钮与横向滑动。
* **验收标准（Pass Criteria）**：
  * 旋转后 `capture-stream` 与 `SystemScanner` 自动同步新的宽高与 `rotation`；
  * 竖屏点击、横屏点击与横屏滑动均准确命中，无坐标轴错位或越界异常。

#### E2E-11 · 目标应用不存在时的探测与降级自愈
* **目标平台**：macOS / Windows
* **用户输入**：`goal = "尝试打开名为 FakeNonExistentApp999 的软件；如果电脑上没装这个软件，就改打开系统计算器并计算 12 + 34"`
* **预期端到端行为**：模型依据 `DeviceProfile` 或调用 `scan_apps("FakeNonExistentApp999")` / 尝试 `os_open` 收到明确 `APP_NOT_FOUND` 回执后，立即放弃无效重试并拉起系统计算器完成计算。
* **验收标准（Pass Criteria）**：
  * 无死循环重复尝试拉起不存在应用；
  * 回执包含结构化错误码 `APP_NOT_FOUND`（若尝试打开）；
  * 系统计算器最终屏幕清晰显示结果 **`46`**。

---

### 用例组 D：模型可插拔与云端/本地透明切换验证

#### E2E-12 · DeepSeek / 千问 / BYOM 三模型零代码切换等价性
* **目标平台**：macOS + Android
* **测试方式**：针对同一标准任务（*“打开浏览器访问测试页并在搜索框输入 `omni` 点击搜索”*），**仅修改 TOML 配置文件（零代码修改、零重新编译）**，依次跑完 3 组配置：
  1. 云端 **DeepSeek**：`provider = "deepseek"`, `model = "deepseek-flash"`；
  2. 云端/本地 **千问**：`provider = "qwen"`, `model = "qwen3-vl-flash"`（及可选 `qwen3.8-omni-flash-realtime`）；
  3. **用户自定义模型（BYOM）**：`provider = "openai_compatible"`，指向本地私有化 vLLM/SGLang 视觉模型或第三方端点。
* **验收标准（Pass Criteria）**：
  * 3 组模型配置均无需改动任何业务代码即可启动并端到端跑通；
  * 3 组运行产出的 SSE 事件格式、`AtomOp` 结构与最终页面结果完全等价。

---

### 用例组 E：毫秒级急停、无响应界面处理与断连快速失败

#### E2E-13 · 任务执行中途毫秒级 `stop()` 急停与键位释放
* **目标平台**：桌面端（macOS / Windows）与移动端（Android / iOS）
* **前置条件**：下发一个包含长串文本输入或长距离拖拽的多步任务；监控脚本在收到第 2 条 `action_executed` SSE 事件的瞬间立刻调用 `POST /v1/sessions/{id}/stop`。
* **验收标准（Pass Criteria）**：
  * 从发出 `/stop` 到目标设备彻底停止一切输入动作耗时 **`<50ms`**；
  * 检查设备物理键鼠/触控状态：无卡死的鼠标左键、Shift/Cmd/Ctrl 修饰键，人工立即操作设备完全正常；
  * SSE 以明确终态事件 `task_cancelled` 干净关闭。

#### E2E-14 · 无响应界面的动作反馈与模型判停
* **目标平台**：全平台通用
* **前置条件**：测试页放置一个点击后无响应的假“提交”按钮。配置 `max_stagnant_steps = 3`、`max_steps = 4`，并设置任务超时。
* **用户输入**：`goal = "点击页面上的'提交'按钮，直到进入成功提示页"`
* **验收标准（Pass Criteria）**：
  * 空闲静止时模型请求数为 0。每轮输入全部执行并取得回执后，等待画面稳定，将最新画面和回执交给模型。Diff 继续过滤静止帧，相同截图可引用已发送的图片。持续变化达到等待上限时返回最新帧并标记未稳定，没有新采样时明确标记画面可能早于操作。
  * 受控场景下连续 3 轮交付相同画面，检查第 3 轮动作后的下一次模型请求包含该轮反馈和一次提醒。每轮只执行一次动作且无穿插查询时，这是第 4 次请求。画面持续重复时不重复提醒。模型可以换策略、继续观察或明确报告无法推进。动作同轮附带的完成声明不能跳过反馈。
  * 假按钮始终无效时，模型报告受阻应返回 `task_stagnated` 并保留原因。若持续重试，最多执行 4 轮动作，最后仅允许一次结果判断。超出步数或时间预算返回 `task_failed`。各路径仅有一个 SSE 终态，不能误报 `task_completed`。
  * 对照场景中，若后续操作出现真实成功提示，模型可据此确认完成。验收独立核对页面结果，不能用回执或变化率代替。

#### E2E-15 · Android / iOS 端点断连快速失败（一期无连接层边界校验）
* **目标平台**：Android（`scrcpy`）与 iOS（`WDA`）
* **前置条件**：任务运行中途人为拔掉 USB 线或强制关闭局域网 `scrcpy`/WDA 监听端口。
* **验收标准（Pass Criteria）**：
  * 组件在 **`≤2s`** 内检测到断连并干净退出任务，SSE 返回明确错误码 `DEVICE_DISCONNECTED`；
  * 进程无 Panic、无僵尸线程或 Socket 句柄泄漏；端点恢复后新建会话可立即正常工作。

---

### 用例组 F：双模式部署等价性与纯原子自由组合（v1.1 增补）

#### E2E-16 · 同进程部署 vs 跨机远端拆分布署等价性验证
* **目标平台**：跨机组合（例如：调度端 `SessionBrain` 跑在机器 A，设备端 `DeviceRuntime` 跑在局域网机器 B 或挂载 Android/iOS 手机的宿主机 B）
* **测试方式**：对同一复杂任务（包含浏览网页、中文输入、平滑拖拽滑块）分别在 **模式 1（默认同进程 `LocalDeviceNode`）** 与 **模式 2（远端 `RemoteDeviceNode`）** 下执行。
* **验收标准（Pass Criteria）**：
  * 两种部署模式业务代码与任务入参完全一致，无需改动上层调用方式；
  * 两种模式下 SSE 输出结构与目标设备最终 UI 状态完全等价；
  * 远端模式下拖拽滑块（批次透传 `Vec<AtomOp>`）平滑连续，无因网络抖动导致的断触或跳点。

**补充输入，仅作表单结果诊断。** 允许多次修正。终值正确不能证明平滑拖动，同机双进程不能证明跨机等价。

* **用户输入** `goal = "在当前网页的名称输入框里填入“测试”，再将进度滑块从20%调到80%。确认文字和滑块值后结束。"`

#### E2E-17 · 13 原语纯原子自由组合 + 拖拽中途急停状态恢复验证
* **目标平台**：桌面端（macOS / Windows）与移动端（Android / iOS）
* **测试方式**：通过 `POST /v1/sessions/{id}/atoms` 仅提交 13 个 `AtomOp` 的自由组合：
  1. 桌面端：组合 `KeyDown(Shift)` + 连续 3 次不同坐标点击（多选列表 3 项）+ `KeyUp(Shift)`；组合 `PointerDown(Left)` + 20 步插值 `PointerMove` 将滑块从 20% 拖至 80% + `PointerUp`；
  2. 移动端：组合 `pointer_id=0` 与 `pointer_id=1` 同步反向移动实现双指放大图片/地图；
  3. 急停测试：在发出“按住 `Shift` + 按住鼠标左键持续拖动 2 秒”的原子批次到 0.5 秒时，通过外部 `POST /v1/sessions/{id}/stop` 触发 `emergency_stop()`。
* **验收标准（Pass Criteria）**：
  * 桌面端准确选中 3 项且滑块停留在 `80% ± 3%`；移动端图片/地图真实发生双指放大；
  * 急停触发后 `<50ms` 中断拖拽，且 `ActiveState` 自动补发 `PointerUp(Left)` 与 `KeyUp(Shift)`，设备无任何残留按住状态。

#### E2E-18 · 自由画板应用探测 + 连续指针轨迹画圆验证
* **目标平台**：桌面端（macOS / Windows / Linux；支持系统自带画板应用如 macOS 无边记 `Freeform` / Windows 画图，或本地全屏 HTML5 Canvas 画板页）
* **前置条件**：目标画板已就绪（或待任务通过 `scan_apps` 自主发现并 `os_open` 拉起，任务指令中**不硬编码**具体应用包名/Bundle ID）；多屏环境下可结合 `auto_follow_display` 自动跟焦至目标应用所在显示器。
* **用户输入**：`POST /v1/sessions/{id}/tasks`，`goal = "打开本机画板应用（或在当前画布上），用鼠标一笔连续画出一个闭合的圆"`
* **预期端到端行为**：
  1. 如画板尚未打开，模型自主调用 `scan_apps` 检索本机画板/白板应用并经 `os_open` 拉起（多屏场景下自动跟焦目标屏幕）；
  2. 视频流确认画布就绪后，模型下发由 `PointerMove(起点)` + `PointerDown(Left)` + 连续多段 `PointerMove` 轨迹点（≥16 点）+ `PointerUp(Left)` 构成的纯原子路径批次；
  3. 画面稳定后确认闭合圆已绘制在画布上，返回明确终态 `task_completed`。
* **验收标准（Pass Criteria）**：
  * 未硬编码猜测不存在的画板应用导致无效重试；若涉及 `scan_apps`，`scan_apps` 结果准确回传并成功拉起目标应用；
  * 画布上真实绘制出连续闭合圆形轨迹（单笔连续路径、采样点 ≥ 16、首尾闭合缺口 `≤ 15%` 直径、宽高比 `0.75 ~ 1.35`、半径变异系数 `radius_cv ≤ 0.15`）；
  * 绘制完成后鼠标按键彻底释放（0 卡键/0 残留按住状态），SSE 按序输出完整事件并以 `task_completed` 正常结束。

**判定边界。** 必须核对画板实际收到的单笔轨迹。方形、反复描线等不符合圆形要求，不能仅凭闭合与半径统计判通过。圆度与绕行的[新增量化条件](plans/e2e-v1.2.md#e2e-18-闭合圆的形状与绕行)仍在评审。若工具仅因新增阈值拒绝，应保留原始结果，单列差异并复核轨迹，不能直接据此判定 v1.1 通过或失败。

---

### 用例组 G：交互式长会话记忆、受限上下文压缩与途中干预（Wave 7A / 7B 增补）

#### E2E-19 · 交互式长会话跨任务续接（`continue`）、显式重置（`fresh`）与实时只读状态摘要验证
* **目标平台**：全平台通用（同进程与远端 `DeviceNode` 等价）
* **前置条件**：通过 `POST /v1/sessions` 创建常驻会话，接入真实或本地兼容视觉模型端点。
* **用户操作流程**：
  1. 任务开始前调用 `GET /v1/sessions/{id}/status` 确认初始态为 `idle`（`completed_tasks = 0`）；
  2. 发起任务 1（含敏感令牌样本的 `goal`），在模型执行中途并发调用 `GET /v1/sessions/{id}/status` 查询实时状态；
  3. 任务 1 完成后，在同一会话发起任务 2（默认 `context_mode = "continue"`，依赖任务 1 的执行结论进行连续追问）；
  4. 任务 2 完成后，在同一会话发起任务 3（显式 `context_mode = "fresh"`，切换至完全无关的新主题）；
  5. 调用 `DELETE /v1/sessions/{id}` 销毁会话后再次查询状态。
* **验收标准（Pass Criteria）**：
  * 运行中 `GET /v1/sessions/{id}/status` 实时返回 `phase = "running"` 与脱敏后的 `active_goal`（**严禁**包含明文 API Key / Bearer Token 或任何 Base64 图像载荷）；
  * 任务 1、2、3 发送给模型的静态系统前缀（`SealedPrefix`）**逐字节 100% 一致**；
  * 任务 2 完整继承任务 1 的目标与 `task_outcome(completed)` 结论；任务 3 清空旧对话条目与旧截图且不受前序任务污染；
  * `DELETE` 会话后 `GET /v1/sessions/{id}/status` 返回 `404`，无状态残留。

#### E2E-20 · 受限上下文窗口（本地/云端）双水位 L1/L2 块状压缩与硬熔断验证
* **目标平台**：全平台通用（重点覆盖本地 Ollama / vLLM / SGLang 等受限上下文视觉模型及云端低预算配置）
* **前置条件**：配置 `context_window`（如 `4096`）、`max_context_images`、`compaction_mode = "deterministic"`、`compaction_trigger_ratio = 0.75`、`keep_recent_images = 1` 与 `request_timeout_secs`，并开启 `OMNI_CUA_TRACE_FILE` 观测落盘。
* **用户操作流程**：
  1. **长步数自动压实**：提交一个 4 步及以上多帧带回执的连续操作任务，观察中间轮次图片保留与触达高水位后的压缩行为；
  2. **极小窗口硬熔断**：新建会话并故意配置无法容纳静态前缀与单帧图像的极小 `context_window`（如 `512`），发起任务。
* **验收标准（Pass Criteria）**：
  * 未达水位线的中间轮次严格保持 Append-Only（不逐轮滑窗删图破坏 L2 Prefix KV Cache）；
  * 触达高水位后自动触发 L1 整批卸图及（文本仍超水位时）L2 确定性结构化账本折叠（请求体包含 `compacted_session_ledger(` 且活跃 `goal` 始终锚定），任务最终以 `task_completed` 正常完成；
  * `GET /v1/sessions/{id}/status` 报告 `compaction_count >= 1`，`OMNI_CUA_TRACE_FILE` 记录 `context_compacted` span；
  * 极小窗口场景在发出任何上游模型请求前（上游收到 **0 次**请求）立即经 SSE 返回显式 `task_failed`（明确提示 `context_window` 过小），零死循环、零静默截断。

#### E2E-21 · 途中急停改向（`steer_amend`）与紧急抢占重置（`preempt_reset`）零卡键与前缀不变性验证
* **目标平台**：全平台通用（同进程与远端 `DeviceNode` 等价；覆盖 HTTP `POST /v1/sessions/{id}/steer` 与 MCP `run_task(steer_mode)`）
* **前置条件**：通过 `POST /v1/sessions` 创建常驻会话并开启 `OMNI_CUA_TRACE_FILE` 观测落盘，接入真实或本地兼容视觉模型端点。
* **用户操作流程**：
  1. 发起任务 1，在模型流式输出或持键/拖拽原子批次执行中途调用 `POST /v1/sessions/{id}/steer`（`mode = "steer_amend"`，指令含敏感令牌样本）；
  2. 确认新轮次启动后并发查询 `GET /v1/sessions/{id}/status`，随后在途调用 `POST /v1/sessions/{id}/steer`（`mode = "preempt_reset"`），在静止桌面（无新帧到达）场景下直接切换至全新任务目标；
  3. 同步验证前置待办队列在 `preempt_reset` 提交瞬间归零，而 `preempt_reset` 之后新提交的后续指令被保留执行。
* **验收标准（Pass Criteria）**：
  * `steer_amend` 与 `preempt_reset` 均在 **`<50ms`** 内触发 `emergency_stop()` 释放全部按住键位/指针（**0 卡键**），立即中止旧模型流并重置停滞计数器；
  * 全部轮次发送给模型的静态系统前缀（`SealedPrefix`）**逐字节 100% 一致**；`steer_amend` 保留历史并追加 `user_steer`（打断原子批次时同步追加 `action_interrupted`，且 coalesce 窗口内新捕获帧不丢失）；`preempt_reset` 抹除旧对话与旧截图并立即复用当前静止帧启动新目标；
  * `GET /v1/sessions/{id}/status` 对 `steer` 指令中的敏感令牌双重脱敏，`OMNI_CUA_TRACE_FILE` 记录 `steer_applied`（含 `steer_amend` / `preempt_reset`）且零明文凭据；任务最终以 `task_completed` 显式终态结束。

#### E2E-22 · 非打断并行子目标（`add_subgoal`）与顺延排队接力（`enqueue`）零中断及取消清理验证
* **目标平台**：全平台通用（同进程与远端 `DeviceNode` 等价）
* **前置条件**：通过 `POST /v1/sessions` 创建常驻会话，接入真实或本地兼容视觉模型端点。
* **用户操作流程**：
  1. 发起任务 A，在其原子批次活跃执行期间依次调用 `POST /v1/sessions/{id}/steer` 提交 `mode = "add_subgoal"` 与 `mode = "enqueue"`（任务 B），并发查询 `GET /v1/sessions/{id}/status`；
  2. 待任务 A 完成首轮动作并输出 `done` 后，观察子目标接续与受限窗口下的 L2 压实行为，以及任务 B 的自动顺序接力；
  3. 另起任务 C 并 `enqueue` 任务 D，随后调用 `POST /v1/sessions/{id}/stop` 中止任务 C，以及在任务终态收敛期调用 `steer`。
* **验收标准（Pass Criteria）**：
  * `add_subgoal` 与 `enqueue` 期间**0 次**触发中断性 `emergency_stop()`，活跃模型流与原子批次完整执行不中断；`/status` 实时反映 `pending_queue_len == 1`；
  * 首轮 `done` 后先追加 `subtask_completed` 与 `user_subgoal` 执行并行子目标（且 `user_subgoal` 在 L2 确定性压实中保持钉选不被折叠丢失），全部完成后以 `continue` 记忆自动接力任务 B，最终以 `task_completed` 结束且 `completed_tasks == 2`、`pending_queue_len == 0`；
  * `/stop` 取消后立即返回 `task_cancelled` 且清空待办队列（任务 D 不泄漏至后续任务）；任务进入终态收敛期后任何新 `steer` 请求确定性返回 `409 Conflict`，零“返回 `200 OK` 后静默丢弃”。

---

## 3. 一期通用量化验收基准汇总

| 指标项 | 验收基准 | 对应验证用例 |
| :--- | :--- | :--- |
| 桌面端单帧采集延迟（p50） | X11 `<8ms`，macOS / Windows / Wayland `<15ms` | E2E-01 ~ 03 |
| Android `scrcpy` 单次点击注入回执 | `<30ms`（严格禁止回退到 `adb shell input`） | E2E-04 |
| 静止画面 L1 无效模型请求抑制 | 静止期 **0 次**无效帧请求 | E2E-06 |
| 多步连续操作 L2 Prefix KV Cache 命中率 | 第 2 步起平均 **≥ 75%** | E2E-07 |
| 异构 DPI / 多屏 / 旋转点击坐标误差 | 命中率 **100%**，落点偏差 **`<5px`** | E2E-09, E2E-10 |
| `emergency_stop()` 急停响应时间 | **`<50ms`** 停止输入且 **0 卡键** | E2E-13, E2E-17 |
| 移动端断连快速失败时间 | **`≤2s`** 返回 `DEVICE_DISCONNECTED`，无 Panic/泄漏 | E2E-15 |
| 连续指针路径画圆精度与收尾 | 单笔连续 ≥16 点、闭合缺口 `≤ 15%` 直径、`aspect_ratio ∈ [0.75, 1.35]`、`radius_cv ≤ 0.15`、0 卡键 | E2E-18 |
| 交互式长会话续接/重置与状态摘要 | `SealedPrefix` 跨任务逐字节一致；`status` 零图片载荷且凭据双重脱敏；`DELETE` 后 `404` | E2E-19 |
| 受限上下文 L1/L2 块状压缩与硬熔断 | 水位内 0 滑窗失效；超水位自动压实并记录 `context_compacted`；过小窗口 0 次上游请求即报 `task_failed` | E2E-20 |
| 途中急停改向与抢占重置 | `<50ms` 急停 0 卡键；`SealedPrefix` 逐字节一致；静止帧复用与 coalesce 新帧不丢失；凭据双重脱敏 | E2E-21 |
| 非打断子目标与顺延排队接力 | 活跃批次 0 次中断急停；L2 压实钉选 `user_subgoal`；顺序接力 `completed_tasks` 准确；终态/`/stop` 零静默丢弃 | E2E-22 |

# omni-cua

omni-cua 是用 Rust 构建的跨平台 Computer Use 引擎。调用方提交目标，系统在一台设备上观察界面、执行操作并核对效果，用户可随时停止或改向。

**[v2.0 总体架构](docs/01-architecture-design.md)已定稿。** 架构描述系统的设计边界。运行现有版本请查看[当前实现与使用方式](#当前实现与使用方式)，接口与验收仍遵循对应版本的契约。

## 核心特性

- **一个目标入口。** Planner 选择委派执行、只读补证或汇报结果。执行方只获得本次委派需要的能力。
- **三种执行策略。** Vision 根据画面执行物理输入，AX 根据无障碍控件树执行语义动作，Hybrid 在同一次委派中联合使用两种信息。
- **按反馈继续。** 可确定性核对的动作能连续执行。目标、窗口或授权变化时截停，已提交但效果未知的操作先核实再继续。
- **统一设备边界。** 本地和远端设备共用执行权和急停规则，设备能力、应用支持与权限共同决定可用操作。

## 整体架构速览

[![v2.0 全系统架构。Planner 负责规划和核验，SubAgent 自主执行，Runtime 管理权限、中断和终态。](docs/diagrams/omni-cua-system.svg)](docs/01-architecture-design.md#1-全系统如何完成一次任务)

## 文档索引

| 需要了解的内容 | 入口 |
|---|---|
| 总体架构与角色边界 | [v2.0 总体设计](docs/01-architecture-design.md) · [详细设计索引](docs/01-architecture-design.md#详细设计索引) |
| 当前验收要求 | [v1.1 的 22 条端到端用例](docs/02-e2e-test-plan.md) · [协议快照](contracts/protocol-v1.1.golden.json) |
| 开发与验证 | [仓库协作规则](AGENTS.md) · [工程规范](docs/03-engineering-harness.md) |
| 版本与权威层级 | [知识治理](docs/00-knowledge-governance.md) · [v1.1 架构归档](docs/archive/architecture-v1.1.md) · [待办](docs/BACKLOG.md) |

## 当前实现与使用方式

当前实现以视频观测和物理输入为主。内置采集与输入驱动已接入 macOS，支持同进程和独立设备服务。Windows、Linux、Android、iOS 的内置端点仍待接入，未接入的端点返回 `501 UNSUPPORTED_ON_PLATFORM`。

默认运行 v1.1。下文的用户端测试、`#` Playbook 命令和原生工具配置对应这个入口。HTTP、MCP 和 Rust SDK 也支持按角色配置启用 Planner，由 Runtime 统一管理委派、停止、任务接力和验收。

### 启用 Planner

为服务账号准备一个私有目录，将以下配置保存为 `models.toml`。示例使用本机 OpenAI 兼容端点，模型名须与服务实际提供的名称一致。Unix 上文件须归当前账号所有，权限设为 `600`。启动 HTTP 或 MCP 服务前，将 `OMNI_CUA_MODELS` 指向该文件的绝对路径。Rust SDK 可在创建会话时调用 `SessionBrain::with_role_models`。

```toml
[roles]
planner = "local"
vision = "local"

[models.local]
model = "qwen3-vl:8b"
provider = "openai_compatible"
base_url = "http://127.0.0.1:11434/v1"
coord_space = "normalized_1"
image_max_long_edge = 1280
stream = true
capabilities = ["text", "image", "json", "vision"]
```

- 创建会话时仍需按 v1.1 提供有效的 `model` 字段。角色模式只向本地配置指定的模型发送请求，禁止直接执行原语。远程模型必须使用 HTTPS 和 `api_key_env` 环境变量名。Planner 和视觉执行方会收到屏幕图像。只在已授权的测试环境中启用。
- 任务沿用 `goal` 和 `context_mode`。HTTP 和 MCP 只对显式传入的 `timeout_ms`、`limits.timeout_ms` 和 `max_steps` 设限。无法保证计量的硬成本限制会被拒绝。每项结果和进度可在会话状态中查看摘要，完整结果可通过 SDK 的 `administration().results()` 读取。任务流只产生一次终态。
- 本地与远端物理输入使用相同的 Vision 委派。内置 macOS 桌面节点在 `~/.omni-cua-device/identity` 保存随机生成的持久标识。远端必须提供稳定设备标识并支持执行代次撤销。无法确认设备身份时，角色模式只允许读取。
- AX 和 Hybrid 还需要设备实现 `SemanticDevice` 并授予相应模型权限，目前内置端点未提供此能力。设备不支持可靠识别用户输入时，请显式调用 `stop`。自动接管、应用级隔离和业务效果关联需要相应的设备支持。
- 同目录下的私有 `runtime-state` 保存用户偏好、任务快照和防重复操作记录。操作记录不可用时只能查询。通过 SDK 的 `administration()` 查看或逐笔确认未决操作、设置接管策略、显式交还控制权和查看已确认异常中断的快照。快照须由调用方明确选择 `resume` 或 `discard`。正常退出和未知退出均不自动接续。

隔离验证可运行 `python3 scripts/test-e2e.py regression` 和 `cargo test -p omni-cua-runtime --lib`。其中 `isolated_*` 验证受控模型输出、动作、回执和模拟画面之间的衔接。真机验收另见下节。

### 用户端测试

[v1.1 验收基线](docs/02-e2e-test-plan.md)覆盖五端。当前分支的真机套件只覆盖同一台 Mac，跨主机网络和其他平台需单独验收。

**如何读报告。** 当前分支按[验收 v1.2 评审稿](docs/plans/e2e-v1.2.md)试跑部分路径，分项计分不能直接换算为 v1.1 通过率。01 仍需整体验证探测、访问和滚动，08 仍需真实流的提前执行证据，16 仍需跨机平滑拖动。18 的圆度和绕行检查比 v1.1 的量化条件更严。

三个入口各自构建并运行真实二进制。加 `--list` 可以只列出本层测试。结果按层写入 `runs/<UTC 时间>-<层名>.json`，分母是本次选中的测试条数。未跑完的条目标为 `incomplete`，空套件或失败返回非零退出码。三层不合并计算通过率，也不代表代码行覆盖率。

| 层次 | 命令 | 验证范围 |
| --- | --- | --- |
| 工程回归 | `python3 scripts/test-e2e.py regression` | 默认黑盒套件，含模拟设备、模型响应与离线验收反例 |
| 真机动作 | `python3 scripts/test-e2e.py device` | macOS 真实键鼠、录屏、急停和断连，动作由工程代码或流式测试服务提供 |
| 真实用户路径 | `python3 scripts/test-e2e.py user --provider ollama --model qwen3-vl:8b` | macOS 真机和真实模型，逐项对照界面与 HTTP/SSE 回执 |

真机测试需要装有 Swift、已解锁且空闲的 Mac，以及录屏和辅助功能权限。请使用专用测试桌面，清空测试剪贴板并关闭敏感通知、通话浮窗和其他私人窗口。工具返回的剪贴板内容也可能进入后续模型请求和本地调用记录。真实用户路径由 Runtime 直接连接指定模型，发送产品实际采集的画面和设备信息，执行模型生成的动作。没有测试代理、额外遮罩、动作白名单或提示词改写。选择 DeepSeek 会向云端发送这些信息，密钥只从 `DEEPSEEK_API_KEY` 环境变量读取。

```bash
python3 scripts/test-e2e.py user --list
python3 scripts/test-e2e.py user --provider ollama --model qwen3-vl:8b --case 18
python3 scripts/test-e2e.py user --provider ollama --model qwen3-vl:8b --case 23
python3 scripts/test-e2e.py user --list --case 01
python3 scripts/test-e2e.py user --provider deepseek --model deepseek-flash --case 01-safari
```

省略 `--case` 会串行运行 6 个用例组下的 9 条路径。每条路径独立计分，结果文件的 `tests`、`passed` 和 `total` 反映用户任务验收，`engineering` 单列工程指标，缺少计时或对照数据时显示 `null`。脚本只在 `user` 层启用 `user-e2e`，该特性依赖 `live-device` 和 `live-model`。CI 编译检查真机路径，日常回归不启动桌面或真实模型。

- **01 浏览器**。`--case 01` 运行三项，也可单选。`01-safari` 明确要求打开 Safari，检查其前台窗口。`01-browser` 要求用系统默认浏览器打开 https://example.com，按实际 HTTPS 处理程序和辅助功能接口提供的网页地址、标题验收，不限定品牌。浏览器未提供可核实的网页信息时无法通过。`01-scroll` 用本地 WebKit 长页验证从顶部实际滚动到底部。
- **08 三行输入**。核对空白编辑器中的三行文字和三次真实回车。首动作是否输入 alpha、首条回执是否早于对应模型流结束、两者的接收时间差单独报告。若未指定 `OMNI_CUA_TRACE_DIR`，脚本为此项使用私有临时目录，退出后清理。受控流提前执行由 `device` 层验证。
- **11 计算器**。初始显示不能已有 46。模型自行探测应用，最后由 macOS 辅助功能读取前台计算器的表达式与结果。
- **16 网页滑块**。`--case 16` 分别执行 `16-local` 和 `16-remote`。起始为 20%，核对 WebKit 接收到名称“测试”和进度 80% 的真实输入，允许多次修正。单次平滑拖动、同批次轨迹以及两端事件顺序单列。远端只覆盖同机两进程回环。
- **18 画圆**。准备空白画板，按真实收到的单笔点列核对样本数、闭合、比例、半径波动和绕行情况。另要求圆度（4π × 面积 ÷ 周长²）至少为 0.95，避免把沿方形边缘采样的轨迹算作圆。只在其他应用中绘图时，本画板没有可验收的轨迹。

- **23 数字乱序（试跑）**。测试程序在本机提供[数字棋盘](tests/acceptance/fixtures/number-shuffle.html)。omni-cua 须先用浏览器打开本轮网址，再从 0 依次点击到 10，每点一次都会洗牌。核对前台网址、页面实际收到的 11 次点击、动作回执、输入释放和完成终态。报告的 `observations` 中可查看 `board.clicks`。该用例单独设置 32 步、600 秒上限。

01 至 18 的上述任务目标从[验收计划](docs/02-e2e-test-plan.md)读取，23 从 [v1.2 评审稿](docs/plans/e2e-v1.2.md)读取并填入本轮网址。另保留两条受控 Ollama 专项诊断，使用 `OMNI_CUA_OLLAMA_MODEL` 和受限的结构化输出，单独运行，不计入真实用户路径。

```bash
cargo build -p omni-cua-runtime -p omni-cua-node-server
cargo test -p omni-cua-harness-tests --features live-device,live-model --test acceptance_blackbox live_macos::vision -- --test-threads=1 --nocapture
```

### E2E 失败归因

**验收结果和原因分开记录。** 每次跑完先报告原始通过数、总数和未完成项，再逐条复核失败。模型能力问题仍计入失败，留作模型选型和复测样本，不为此修改 Runtime、增加用例特判或放宽验收。只有已证实的工程问题进入整改清单。用量漏记、越界操作或隐私风险等独立发现另列，不能因主因归为模型而忽略。

| 归因 | 判据 | 处理 |
| --- | --- | --- |
| `undetermined` 待确认 | 默认值。缺少关键证据，或模型与工程因素尚未分清。单凭超时、步数耗尽或动作回执成功无法定责 | 写明缺失证据和下一项对照检查，暂不派修 |
| `engineering` 工程问题 | 定位到影响结果的工程偏差，例如送错画面、坐标换算错误、输入未送达、验收断言与目标不符。记录可复核的对照 | 进入 `engineering_fixes`，按先复现后修复处理 |
| `model` 模型能力 | 确认原始指令、模型实际收到的画面与工具说明正确，排除相关工程偏差后，能从执行或验收模型的原始输出定位错误 | 记录能力样本，不派修 |

复核时按调用轮次串起 **用户目标 → 实际请求与图片 → 模型原始工具参数或验收结论 → 下发计划和回执 → 设备界面与终态**。例如，点位从模型输出时就在控件外、换算无偏差，属于模型选点问题。模型点位正确而下发时偏移，属于工程问题。按键有回执但数值未变，缺少焦点和控件收键证据时保留待确认。需要调用原文时，运行前按[本机调用记录](#本机调用记录)配置私有目录。

`scripts/test-e2e.py` 在原报告的 `failures` 中将失败和未完成项初始化为待确认。复核者在本地另存 JSON，`source` 填原报告文件名，`failures` 使用原报告 `tests` 中的完整测试名。以下示例只记录脱敏结论和证据位置，不粘贴原始画面、剪贴板内容或凭据。

```json
{
  "source": "run-user.json",
  "failures": {
    "live_macos::real_user::e2e_08_streaming_editor": {
      "attribution": "model",
      "reason": "验收模型把 gamma 读成 gam",
      "evidence": "第 6 轮验收响应，编辑器回读和逐行回车记录",
      "engineering_exclusion": "第 5、6 轮末图一致，验收指令正确，图中第三行与编辑器均为 gamma"
    }
  }
}
```

执行 `python3 scripts/test-e2e.py --review runs/run-user.json runs/notes.json` 离线复核。脚本校验记录格式，证据充分性由复核者判断。工程和模型归因都要给出 `reason`、`evidence`。只有真实用户层的 `FAILED` 项能归为模型，且必填 `engineering_exclusion`。未填写的项保持待确认。每次都以原报告和完整复核意见生成同目录的新 `*-review.json`，保留原始计分和退出码。命令退出码 0 表示原测试全部通过，1 表示原测试未通过，2 表示复核输入或写入错误。

### Playbook 流式命令

本节说明现有的 `#` 行命令格式。新架构的指令格式见 [Playbook JSONL](docs/01-architecture-design.md#105-playbook-jsonl-指令与边界)。两者的输入格式和结束指令不同。

创建会话时在 `model` 中设置 `"playbook": true`、`"stream": true`、`"coord_space": "pixel_resized"`，并关闭或省略 `native_tools`。Rust SDK 设定 `CoordSpace::PixelResized` 后调用 `OpenAiCompatibleTransport::with_playbook()`。旧 Playbook 配置需将 `normalized_1000` 改为 `pixel_resized`，单位冲突会在连接设备前报错。执行和视觉核验都只使用图像和文本，不向模型注册工具。

模型直接输出本轮最新截图上的整数像素坐标。运行时用发给模型的截图宽高将坐标转换为设备层的归一化坐标。以 1280 × 831 的截图为例，`#drag 396 469 739 469 800` 从图中的 (396, 469) 拖到 (739, 469)，耗时 800 毫秒。历史截图、设备分辨率和后续到达的帧都不会改变本轮坐标的含义。

模型在已聚焦的编辑器里输入两行时，可以连续输出以下内容。

```text
#type "alpha"
#press enter
#type "beta"
#press enter
#look
#end
```

每条命令以 `#` 开头，以 LF 或 CRLF 提交。空行和只含空格、制表符的行会被忽略，不占命令配额或动作步数。整轮没有命令仍会报错。运行时按顺序执行，每条设备输入命令消耗一个动作步数。`#press enter` 才会按下并释放回车键。字符串使用 JSON 转义，文本里的 `\n` 和 `#` 不会触发新命令。每轮只在末尾单独写一次 `#end`，确保上一条命令有换行。它本身不执行，后面不能再写命令。残缺行、非法命令和断流不会触发自动重放，已经执行的动作不会回滚。

| 命令 | 用法 |
|---|---|
| `#click X Y`、`#doubleclick X Y`、`#move X Y` | 左上角为 (0, 0)，向右为 X 正方向，向下为 Y 正方向。以 `frame_delta` 为准，`0 ≤ X < width`，`0 ≤ Y < height`。越界会拒绝整条命令 |
| `#scroll DX DY` | 先将指针移到目标区域。只传两个有符号整数，分别为水平、垂直滚动量。macOS 下 `#scroll 0 -600` 向下滚动 600 像素，`#scroll 0 600` 向上滚动 |
| `#drag X1 Y1 X2 Y2 MS` | 从起点直线拖到终点并松开。时长为 10 到 30000 毫秒，须为 10 的倍数。调节滑块时从滑块柄中心拖到轨道上的目标位置，观察数值是否更新 |
| `#type "文本"`、`#press enter`、`#hotkey primary+a` | 先确认焦点。方向键使用 `arrow_up`、`arrow_down`、`arrow_left`、`arrow_right`。一条命令内配对按键和释放，`primary` 对应 macOS 的 Cmd 或其他桌面系统的 Ctrl |
| `#findapps "关键词"` | 按名称、ID 或类别搜索已安装的应用。关键词不能为空。查询后自动结束本轮，下一轮从 `installed_apps` 读取匹配项的 ID |
| `#open "应用 ID"`、`#url "https://example.org"` | 用设备信息或搜索结果里的 ID 打开应用，或打开网址。打开后自动结束本轮 |
| `#history`、`#history CURSOR` | 单独读取当前会话的观测与操作索引。有更早的记录时，按返回的 `earlier` 提示翻页 |
| `#recall ID` | 单独读取索引中的数字 `id`。历史图带有明确标记，当前画面仍放在最后，旧图不能用于确认当前状态 |
| `#look`、`#done "结果"`、`#blocked "原因"` | 需要看新画面时发 `#look`，运行时会取消旧流并丢弃后续命令。操作后先观察，再单独报告完成或受阻 |

点击或拖动有回执但界面没有预期变化时，先检查焦点，在最新画面上重新定位控件的横纵坐标。避免重复同一落点或只延长拖动时间。

Playbook 不提供直接读写剪贴板、画圆或自定义轨迹的命令。输入文本用 `#type`。底层原语和 CLI 的能力保持不变。

**格式纠错**。遇到非法按键、参数或命令格式，运行时立即丢弃出错行和后续命令。只有收到正常的 SSE `[DONE]` 才请求纠错。正常结束时缺少换行的末条命令也会被丢弃，运行时不会补齐执行。

例如，`#type "alpha"` 成功后遇到 `#press end`，本轮后面的 `#type "beta"` 不会执行。下一轮会收到原有回执、最新可用画面和以下反馈，模型应从当前状态生成剩余命令。

```text
playbook_error 1/2 after step 1
ERROR: INVALID_KEY
Rejected: #press (key: end)
Executed: 1 command this turn.
Rejected line and tail not executed. Use listed keys or single ASCII letters/digits. Use arrow_up, arrow_down, arrow_left or arrow_right for arrows. Use distinct keys in a hotkey.
Continue from the current screen. Do not repeat successful actions. Send only remaining commands, then #end on its own line.
```

`Executed` 只统计本轮有成功设备回执的命令，组合键计一条。错误提示仅标明手册中的命令名和可识别的常见键名，不回显任意参数。每个任务最多纠错两次，沿用原步数和时间限制。第三次错误、断流、设备异常、非法打开目标或协议超限直接失败。取消和超时立即终止。只读核验报告独立处理。

每行最多 16 KiB（含换行），每轮最多 256 条命令。主动切断的流可能拿不到末尾的 token 用量和结束时间。需要对照协议时，可在专用 macOS 测试桌面执行 `python3 scripts/test-e2e.py user --provider deepseek --model deepseek-flash --case 08 --protocol playbook`，将 `playbook` 换成 `json` 或 `native` 即可对照。该命令会向模型发送真实屏幕并操作键鼠。

### Playbook 会话记忆与清理

Playbook 默认把交付给 Runtime 的观测截图保存在本机临时目录的 `omni-cua-memory-v1*` 私有子目录。**文件可能包含整屏敏感内容。** 如需更换位置，在启动前将 `OMNI_CUA_MEMORY_DIR` 指向已存在的私有父目录。Unix 下目录权限为 `0700`、文件为 `0600`。Windows 请限制父目录的访问权限。此目录与诊断记录分开管理。

每个会话独立使用随机目录。`history.jsonl` 记录事件顺序、接收时间 `unix_ms`、采集流内的 `frame_seq` 和相对时间 `ts_ms`，以及脱敏操作摘要。图片按回看编号保存为 `ID.img`，沿用原始编码。编号在当前会话内递增，流重启后也不会复用。索引省略输入正文、URL、应用查询词和可打印按键。模型只能按编号读取，不能指定路径。取回旧图需要至少两张图片的上下文预算。缺图、已回收或未归档时返回 `FRAME_UNAVAILABLE`。历史读取不消耗动作步数。

`continue` 可以回看前序任务。完成、失败和取消保留归档至闲置过期。`fresh` 和 `preempt_reset` 立即切换到新归档并排队清理旧目录。关闭会话默认清理。Runtime 启动时回收异常退出留下的无锁目录，跳过仍被其他进程锁定的会话。归档只供当前会话使用，不支持进程重启后恢复。

可用环境变量 `OMNI_CUA_MEMORY_CONFIG` 指向本机 TOML 策略文件，重启 Runtime 生效。默认值如下。设 `enabled = false` 可停用归档。策略文件不可读、字段无效或数值为零时停用归档。

```toml
[memory]
enabled = true
idle_ttl_minutes = 30
gc_interval_minutes = 5
max_session_size_mb = 256
max_total_size_mb = 1024
cleanup_on_startup = true
cleanup_on_close = true
```

容量按 MiB 计算。后台先回收过期和最久闲置的本进程归档，再淘汰当前会话较早的图片。初始图、当前图和纠错所需画面优先保留。已读入上下文的图像不受磁盘淘汰影响。没有可回收空间、写入队列饱和或磁盘不可用时，允许跳过归档，实时操作继续。关闭时如需保留至闲置超时，可设置 `cleanup_on_close = false`，容量和异常退出清理仍生效。

**只读核验**使用执行模型提出 `#done` 前的同一份消息和画面快照，替换系统提示，排除仅供执行方使用的纠错指令。核验方不能操作设备，每次核验最多读取三次历史。报告缺换行且流正常结束时最多要求重写一次。目标和帧号有效且还有操作预算时，`unknown` 允许执行方只读补证，`unmet` 允许执行方根据差异继续处理。每个目标版本最多再核验一次。断流、超时和设备异常不会触发回放。

### Runtime 原生工具

在创建会话的 `model` 对象中设置 `"native_tools": true`。本分支的 DeepSeek 用户回归已开启。首条消息是固定行为规则，第二条是只读的初始设备快照，第三条保留用户原文。应用和屏幕变化仅作为后续观测追加。工具坐标与 CLI 一样采用相对当前截图的 0 到 1。通过 `omni-cua commands` 和 `omni-cua skill pointer` 可检查可用操作和技能说明。

原生接口要求模型支持图片、函数调用与按 ID 回传。一次只执行一个动作批次，可同时提出多个独立查询。流式接口等待 `finish_reason=tool_calls`，拒绝执行普通文本和未封口参数。流中断后先核实设备状态，不自动重放。未开启原生工具或 Playbook 时，默认使用 JSON 文本协议。三种协议共用同一个任务循环和设备执行器。

每轮输入执行完毕后，Runtime 等待画面稳定，将最新观测和回执交给模型。画面相同时可以复用图片，缺少新采样时会说明画面可能早于操作。按 [E2E-14](docs/02-e2e-test-plan.md#e2e-14--无响应界面的动作反馈与模型判停)，由模型根据反馈判断是否受阻。`max_stagnant_steps` 默认是 3，连续重复达到阈值只提醒一次。模型可以继续观察、换策略或报告受阻。报告受阻返回 `task_stagnated`，超出动作步数或时间预算返回 `task_failed`。

原生工具和 Playbook 模式下，模型提出完成申请后，Runtime 检查目标版本、观测时效和动作回执。原生工具模式的视觉核验由同一模型在新上下文中只读核对目标、最后一帧和设备证据，包括笔画次数与移动节拍。核验不通过或证据不足会返回失败。单独设置剪贴板为指定字面值时，直接校验设备读回。演练模式不证明设备状态。视觉核验可能误判，接收端实际采样仍须外部验收。

### 本机调用记录

在启动 Runtime 前显式设置 `OMNI_CUA_TRACE_DIR="$PWD/runs/private"`。每项任务有独立目录，`events.jsonl` 按时间记录已脱敏的任务事件、动作、回执、用量和终态。`turn-001/` 等子目录保存实际发送的 `request.json`、接收的 `response.sse` 或 `response.json`。`meta.json` 记录 HTTP 状态、每块数据相对开始的微秒数与字节数、最后一块数据的接收时间（Unix 微秒），以及记录是否完整。流式请求记录到消费结束，截断或取消时只保留已收到的部分。

默认关闭。只在自有私密目录短时开启，检查后删除。内容可能包含整屏图像、应用列表、剪贴板和用户输入。Unix 任务目录权限为 0700，文件为 0600，其他平台请预先限制父目录访问。不会采集请求头或请求 URL。公开错误事件仅包含上游 HTTP 状态，隐藏错误正文。检测到密钥则不保存对应正文，标记为 `withheld`。单份正文超过 32 MiB 或响应超过 65536 块时标记为 `too_large`。普通性能日志继续由 `OMNI_CUA_TRACE_FILE` 单独控制。

## 能力边界

环境并行调度、虚拟机与容器快照重置、回归编排和补偿系统由上层平台负责。移动端连接管理、端侧独立运行与私有化增量推理属于后续探索，见[待办](docs/BACKLOG.md)。

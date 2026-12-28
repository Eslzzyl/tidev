# Computer Use（CUA）功能模块实施说明

## 结论

Computer Use 作为 tidev 的独立功能模块交付，默认关闭。用户在设置中启用后，tidev 受管下载开源的 Cua Driver，将其作为本地 stdio MCP 注册；用户关闭后，tidev 断开并注销该 MCP，终止关联 stdio 进程，之后的模型请求不再拥有 CUA 工具。

模型直接调用 CUA 当前版本通过 `tools/list` 发现的原生 MCP 工具，例如 `mcp__cua__get_window_state`、`mcp__cua__click` 和 `mcp__cua__browser_prepare`。tidev 不创建 `computer_click`、`browser_open` 等包装工具，不改写 CUA 参数，不维护一套 CUA schema 兼容层。

WebUI 必须提供完整、高质量的右侧 Computer Use 侧栏：画面、动作时间线、虚拟代理光标、点击/拖动反馈、输入和状态变化。它基于 CUA 的原始截图与动作 keyframe 由前端渲染，不传输真实视频，也绝不移动用户真实的 OS 光标。

## 产品边界

### 本地与开源

- Cua Driver 是开源依赖，运行于用户本机。
- 不使用 CUA Cloud、Fleet、远程 MCP、远程浏览器、远程桌面或云端虚拟机。
- 首次启用时的 Driver 工件下载是唯一网络步骤；下载完成后，桌面控制、浏览器 profile、截图、工具结果和侧栏渲染数据均在本机处理。
- 不下载、打包或维护独立浏览器。CUA 的 `browser_prepare` 选择本机已有的 Chrome、Edge 或 Chromium，并按 CUA 自己的策略启动隔离 profile。

### 不提供的承诺

- 不把 CUA 的 Rust 代码或浏览器静态链接进 tidev。
- 不要求用户把 CUA 当作自定义 MCP 手动配置。
- 不维护 CUA 多版本矩阵、旧工具迁移、参数转换、双版本并行或回滚机制。
- 不为没有真实图形桌面的机器启动 Xvfb、QEMU、虚拟机、远程桌面或其他伪造 computer use 的方案。
- 不自动修复 macOS 隐私权限、Linux 图形依赖、Wayland 兼容性或目标应用本身的限制。

CUA 升级造成的工具名称、参数、截图格式或行为变化，按普通 MCP 的动态发现结果生效。tidev 不为此建立兼容层。

## 用户可见的模块

在 `Settings` 增加独立的 `Computer Use` 页面，不放入普通 MCP 编辑器。

页面包含：

- 总开关；
- 当前状态：Disabled、Downloading、Verifying、Preparing、Awaiting system permission、Connecting、Connected、Failed；
- 当前受管 Driver 版本和平台；
- 下载与校验进度；
- 系统环境/权限诊断，以及可复制的脱敏错误摘要；
- 已启用时的“重新连接”按钮；
- 浏览器策略、无头机限制、系统权限和隐私说明。

用户不填写 executable 路径、参数、环境变量、端口或 MCP URL。受管 Driver 路径也不出现在普通 MCP 表单中。

TUI 增加同等的 Computer Use 设置入口，支持启用、禁用、刷新、查看状态与诊断。TUI 沿用已有 MCP 卡片和图片查看器，不试图在终端中模拟 Web 的高帧率动画侧栏。

## 配置与生命周期

### 配置

在全局 `config.toml` 增加独立配置，只持久化用户意图：

```toml
[computer_use]
enabled = false
```

下载目录、临时工件、安装元数据、渲染缓存和日志放在 tidev 数据目录，由运行时管理。它们不成为用户可编辑的 MCP command 配置。

全局开关对所有已创建 workspace 生效。每个 workspace 都有自己的 `McpManager`；启用和关闭时必须同步注册或移除内置 `cua`，防止不同项目得到不同的工具目录。

### 状态机

```text
Disabled
  -> Downloading
  -> Verifying
  -> Preparing
  -> AwaitingSystemPermission | Connecting
  -> Connected

任何阶段 -> Failed
Connected | Failed | AwaitingSystemPermission -> Disabled
```

`AwaitingSystemPermission` 仅在 CUA 的本机诊断明确显示权限缺失时使用；它不代表 MCP 已可用。无图形桌面、缺少 Linux 依赖、哈希校验失败和 MCP 初始化失败均进入 `Failed`，并保留真实诊断。

### 启用

1. 用户打开总开关，tidev 先持久化 `computer_use.enabled = true`。
2. `ComputerUseManager` 根据 tidev 内置发布清单选择当前 OS/CPU 的固定 CUA Driver 工件。
3. Driver 下载到 tidev 受管目录的 `.part` 文件；仅当 SHA-256 匹配后才解压并原子发布。
4. tidev 调用受管 Driver 的 `telemetry disable`。该步骤失败即停止接入，避免默认 telemetry 被悄悄开启。
5. `ComputerUseManager` 创建固定 stdio 规格：`<managed cua-driver> mcp`，并以保留名称 `cua` 注册到每个 `McpManager`。
6. 现有 MCP 初始化和 `tools/list` 成功后状态变为 `Connected`，原生 `mcp__cua__*` 工具在下一次模型请求出现。

### 关闭

1. 立即持久化 `computer_use.enabled = false`。
2. 停止 Web 当前标签的 Computer Use 播放状态，释放截图 blob URL、timeline 和虚拟光标状态。
3. 对每个 workspace 调用 `McpManager.remove_server("cua")`，关闭 stdio client、终止其受管 MCP 子进程、清除 MCP 工具定义。
4. 已持久化的消息、原始 tool call、tool result、截图附件仍保持原状；关闭功能不清理历史。

模块没有“自动化 session”这一层。所有普通 tidev session 都遵循普通 MCP 行为：开关生效后的下一次请求拥有或不拥有 CUA 工具。正在执行的 agent loop 使用启动时生成的工具向量，不在请求中途热插入或移除工具。

## Driver 分发和平台处理

### 受管分发

tidev 内置 `CuaDriverManifest`，每次 tidev 发布固定以下信息：

- CUA Driver 版本；
- GitHub release tag；
- OS/CPU 对应的工件名；
- 工件 SHA-256。

实现要求：

- 使用 tag 固定的 HTTPS release URL，不请求 `latest`；
- 不执行未经校验的网络安装脚本；
- 下载后先校验哈希，再安装；
- 不写系统 PATH、不注册开机自启、不请求管理员权限；
- 受管 executable 的绝对路径直接写入 stdio MCP spec，不依赖用户 shell PATH；
- tidev 不触发 CUA self-update。

该固定 manifest 是供给链边界，目的在于可验证下载，不构成 CUA API 跨版本兼容承诺。

### 平台边界

| 平台 | 前提 | tidev 行为 |
| --- | --- | --- |
| Windows | Windows 10/11 或具有交互式桌面的 Server 会话 | 使用当前用户目录中的受管 Driver。Session 0、纯服务或 SSH 无桌面环境会失败并给出诊断。 |
| macOS | macOS 14+；用户完成 Accessibility 和 Screen Recording 授权 | 保留 CUA 原始 `CuaDriver.app` bundle，不拆分、不重签名；由系统授予权限。 |
| Linux | 有活动 X11/XWayland 桌面和 AT-SPI；Wayland 行为按 CUA 当前支持范围 | 不执行 `sudo`，不安装运行库，不启动虚拟显示器。 |
| 无头主机 | 没有真实图形桌面 | 模块可保持已配置；Driver 连接或实际 desktop 操作会失败，UI 如实展示错误。 |

CUA 的后台投递路径应减少对用户焦点和真实鼠标的影响。某些目标应用和 CUA 的特定调用仍可能需要前台交互；tidev 不隐瞒该事实，侧栏显示对应原始调用和结果。

## MCP 接入与字节不变性

### MCP 归属

`ComputerUseManager` 属于 `tidev-core`，负责安装、状态、诊断和注册。MCP 协议层仍由现有 `tidev-agent::McpRegistry` 处理：

```text
ComputerUseManager
  -> McpManager.upsert_managed_server("cua", stdio spec)
  -> McpRegistry initialize + tools/list
  -> mcp__cua__* definitions
  -> existing permission, dispatch and tool-result pipeline
```

`cua` 是受管保留名称。普通 MCP CRUD 接口不得覆盖、编辑、断开或删除该名称；用户通过 Computer Use 模块开关操作它。普通用户 MCP 仍维持原有行为。

### 模型可见的工具

- CUA 的工具定义直接来自当前 Driver 的 `tools/list`。
- 模型调用的 `ToolCall.arguments` 不经 Computer Use 模块改写，原样交给 MCP registry。
- 结果继续走通用 MCP 文本、structured content 与 image attachment 转换；当 MCP 同时返回 structured content 和图片时，两者都必须被保留，不能因 structured content 优先而丢截图。
- 不额外向模型注入“如何使用 CUA”的隐式系统消息，不把侧栏状态作为工具结果追加给模型。

### 不变性约束

用户更改 CUA 开关、连接状态或 Driver 版本是工具目录改变边界：当前请求结束后，下一次请求使用新的定义。该行为与普通 MCP 保持一致。

在同一会话中，已经提交给模型的请求字节、历史 protocol message、assistant tool call、tool result 和顺序不能被 Computer Use 模块回写、重排、压缩或补充。任何渲染数据都只能从事件副本或已存在的持久化结果读取。

## Web 右侧完整渲染

### 布局

当 Computer Use 已连接时，聊天 workspace 右侧显示 `ComputerUseSidebar`：

- 它是常驻、可折叠、可拖动调整宽度的侧栏；
- 其显示/隐藏是 UI 偏好，不能改变 CUA MCP 是否已连接；
- 宽屏下与聊天区域并列；窄屏下变为从右侧展开的全高 drawer，不能将输入区挤压到不可用；
- 侧栏包含当前画布、连接/动作状态、可滚动时间线和可展开的原始 JSON 参数/结果摘要。

### 数据来源

不引入第二条“专用自动化协议”。侧栏订阅现有的 `ToolStarting` 和 `ToolCompleted` frontend event：

- 仅识别 server 为受管 `cua` 的 `mcp__cua__*` 调用；
- `ToolStarting` 生成一条按事件顺序排列的原始动作；
- `ToolCompleted` 补充结果、成功/失败、耗时以及 MCP image attachments；
- CUA `get_window_state`、`get_desktop_state` 等工具返回的 PNG 成为画布帧；
- 任何没有图像的 CUA 动作仍出现在时间线中，界面不伪造新画面。

实时 timeline 是浏览器内存 display model。它不写入 SQLite、不进入模型上下文、不修改 tool result。重新打开或刷新页面时，前端从持久化的原始 CUA tool call、tool result 和图片附件重建静态轨迹；缺少实时中间帧时不伪造动画历史。

### 光标、坐标和动作呈现

画布按 CUA screenshot 的真实像素尺寸建立坐标空间，再映射到当前 CSS 显示区域。每次缩放、contain/cover 切换或截图尺寸变化都先重算变换矩阵，再绘制光标和轨迹。

1. 对 `move_cursor`、`click`、`double_click`、`right_click` 和 `drag`，从原始 JSON arguments 读取位置、按钮、次数、范围与起止点。
2. 对窗口坐标和桌面坐标分别按对应截图来源转换。无法定位的 accessibility element action 只显示“目标元素动作”和原始参数，不猜测一个光标位置。
3. 使用 `requestAnimationFrame` 做按距离调整时长的缓入缓出移动；状态变化期间保持 60fps DOM/canvas overlay。
4. click、double-click 和 right-click 显示不同按钮形态、按下态、同心波纹及准确次数；drag 显示起点、路径和终点。
5. 新截图使用短 cross-fade，并在尺寸变化时维持上一帧坐标映射，避免光标跳跃。
6. `get_agent_cursor_state` 若被当前 CUA Driver 提供，可作为原始补充观测，校正 theme、position、visibility 和 motion；缺失时仍用原始动作参数完成所有可定位动作的渲染。
7. 遵循 `prefers-reduced-motion`：保留截图、最终光标位置、动作类别和 timeline，但关闭插值和波纹动画。

这个光标是 Web 侧的虚拟代理光标。它完全不调用 OS 输入 API，因此没有移动、抢占或干扰用户真实鼠标的能力。

### 呈现质量验收

- 不使用低清缩略图当作主画面；侧栏默认显示原始截图的高质量 contain 视图，可放大查看。
- 帧更新、截图淡入、光标移动和点击反馈应形成一个连续操作体验，而非静态图片列表。
- 时间线保持原始 tool name 和原始 JSON，可审查所有自动化行为。
- 失败、丢帧、无坐标、无屏幕或断开时明确呈现限制，不用“成功画面”遮盖错误。

## TUI

- TUI 有 Computer Use 的独立状态和开关入口，可查看下载、验证、权限、连接和失败诊断。
- `/mcp` 继续列出受管 `cua` 的连接状态、工具数量和原始工具卡。
- 图片附件走现有 `ImageViewer`：支持终端图像协议时显示截图；不支持时回退为文件名、MIME 与尺寸信息。
- TUI 不实现 Web 侧连续画面与虚拟光标动画，避免交付低质量的伪实现。

## API、模块与文件切分

### Rust

- `crates/tidev-config`
  - 新增 `ComputerUseConfig { enabled }`，默认关闭，旧配置自动兼容。
- `crates/tidev-core/src/computer_use.rs`
  - `ComputerUseManager`、受管 manifest、平台工件选择、下载、SHA-256 校验、原子安装、telemetry disable、状态机和本机诊断。
- `crates/tidev-core/src/mcp.rs`
  - 增加受管 server 注册/注销入口和 `cua` 保留名称保护；通用 MCP 执行模型不改造。
- `crates/tidev-core/src/runtime.rs`
  - 持有 manager；启动恢复已启用配置；对所有已创建 workspace 同步注册/注销。
- `crates/tidev-agent/src/mcp.rs`
  - 修复通用 result 转换，使 structured content、文本和 image attachment 可以同时被保留。
- `crates/tidev-web/src/api.rs`
  - `GET /api/computer-use`；`POST /api/computer-use/enable`、`disable`、`refresh`。请求返回实际状态或安全错误。

### Web

- `web/src/components/settings/ComputerUseSection.tsx`
  - 独立配置页面；不复用普通 MCP command 编辑器。
- `web/src/components/computer-use/ComputerUseSidebar.tsx`
  - 右侧画布、状态、时间线和原始信息抽屉。
- `web/src/components/computer-use/AgentCursorOverlay.tsx`
  - 坐标映射、动画、点击波纹、drag 路径和 reduced-motion。
- `web/src/hooks/useChatRuntime.ts`
  - 从已有 BackendEvent 复制 `cua` 调用到纯 display state；不能改变现有聊天流和持久化行为。
- 新增专用样式文件或组件局部样式。
  - 不触碰用户当前未提交的 `web/src/components/renderers/ToolCallRow.tsx` 与 `web/src/styles.css` 改动。

## 实现顺序

1. 落实配置、状态 DTO、`ComputerUseManager` 和 API；先能安全启用、失败、重连、关闭与注销。
2. 接入全 workspace 的受管 `cua` MCP 注册，保护保留名称，验证普通 MCP 不受影响。
3. 完成通用 MCP image + structured content 的无损结果转换。
4. 完成 Computer Use 设置页与状态/诊断 UI。
5. 完成右侧 sidebar、原始 timeline、截图画布、虚拟光标和 reduced-motion。
6. 完成 TUI 开关/状态入口与文档。
7. 在真实三平台桌面环境执行人工集成验证。

## 验证计划

本说明本身不授权下载、安装 Driver、构建、测试或浏览器手工验证。实施完成后按以下分层验收：

1. 单元测试：配置向后兼容、platform manifest、哈希失败、原子安装、状态转移、`cua` 保留名称、关闭注销、MCP 多内容结果、坐标换算、timeline 顺序和 reduced-motion。
2. MCP 回归：普通 stdio/HTTP/SSE MCP 的编辑、连接、失败、断开与工具结果附件行为不回归。
3. 协议回归：切换 Computer Use 前后，验证已发送模型请求、历史 assistant tool call、tool result 的字节和顺序始终不变。
4. Web 人工验证：真实截图、右侧高质量画面、光标移动、点击/拖动、无坐标动作、断开、侧栏收起、刷新后的静态轨迹恢复。
5. TUI 人工验证：状态入口、原始 MCP 卡片、图片查看器和无图片协议回退。
6. 平台人工验证：Windows、macOS、Linux 的首次下载、校验、权限、`tools/list`、浏览器准备、关闭注销；无头机只验证清晰失败，不允许启动虚拟显示器。

## 最终验收标准

- 默认安装不下载、不启动 Driver、不注册 `cua`，模型不拥有任何 CUA 工具。
- 开启后用户无需填写 MCP 配置，tidev 可完成受管下载、校验、telemetry disable、stdio MCP 注册和工具发现。
- 关闭后 `cua` 从所有 MCP manager 移除，关联 stdio 进程和当前 Web 渲染状态释放，之后的模型请求没有 CUA 工具。
- 模型只使用 CUA 原生 `mcp__cua__*` 工具；无 tidev facade、schema 改写或跨版本兼容层。
- Web 右侧侧栏完整呈现原始截图、动作时间线、虚拟代理光标、点击/拖动反馈和状态变化，且不传输视频、不操作用户真实鼠标。
- 渲染数据不污染模型上下文或历史消息；所有既有 LLM 请求字节、tool result 字节和消息顺序保持不变。
- Windows、macOS、Linux 和无头环境都给出诚实、可诊断的结果，tidev 不进行隐式提权或桌面伪造。

# ACP、MCP、Skills、Hooks 与插件

## ACP

`kkagent acp` 在 stdin/stdout 上运行 newline-delimited JSON-RPC（Agent Client Protocol v1），供编辑器、IDE 与上层宿主进程启动为子进程：

```bash
kkagent --config ~/.kkagent/config.toml acp
kkagent --config ~/.kkagent/config.toml acp --role reviewer --no-plugins
```

### 标准 ACP v1

- `initialize`：返回 `protocolVersion: 1`（客户端请求更高版本时回落到 1）、`agentInfo`、`authMethods` 与 `agentCapabilities`（`loadSession`、`promptCapabilities`、`mcpCapabilities`、`sessionCapabilities.{list,resume,close}`）。`clientInfo` / `clientCapabilities` 会被保存。
- 会话管理：`session/new`（`cwd`、`mcpServers`、可选 `initialMessage`）返回 `sessionId`、`modes: {currentModeId, availableModes}` 与标准 `configOptions`（覆盖 `mode`、`model`、`thought_level` 三类 `select` 配置项）；`session/load` 恢复历史会话并按 `user_message_chunk` / `agent_message_chunk` 回放（自己保存对话的宿主可在 `_meta["kkagent/host"]` 里带 `"replay": false` 跳过回放，会话照常加载）；`session/resume` 只重新附着、不回放；`session/list`（可按 `cwd` 过滤）；`session/close` 停止当前工作并释放运行时资源，会话仍可恢复；`session/set_mode`（`modeId`）、`session/set_model`（`modelId`）与标准 `session/set_config_option`（`{sessionId, configId, value}`，返回刷新后的 `{configOptions}` 并推送 `config_option_update`）。未知会话统一返回 `-32002`。
- `session/prompt` 接受官方 content block 数组（`text` 与 `image`：`image` 块 `{type: "image", data: <base64>, mimeType}` 作为图片随这条用户消息交给模型，数据与大小按其他用户图片的方式规整，不可用的图片让这个 turn 失败而不是被悄悄丢掉；`initialize` 里 `promptCapabilities.image` 为 `true`，模型能不能看图由所选模型的 `image_in` 能力与 provider 决定），turn 期间用 `session/update` 流式推送 `agent_message_chunk`、`agent_thought_chunk`、`tool_call`（`title` / `kind` / `status` / `rawInput`）、`tool_call_update`（`status` 为 `in_progress` / `completed` / `failed`；结束的更新**总是同时**带两处结果：`content` 里恰好一个 `{type: "content", content: {type: "text", text}}` 块，和等值的字符串 `rawOutput`，空输出时二者都是空串，宿主读哪一处都一样；`in_progress` 更新不带结果）、`plan`、`current_mode_update`、`session_info_update`、`usage_update` 与 `available_commands_update`。**一个 turn 的所有更新都先于它的 `session/prompt` 响应送达。** 响应为 `{stopReason}`：`end_turn` / `max_tokens` / `max_turn_requests`（本轮用完 `max_steps_per_turn`）/ `refusal` / `cancelled`。
- 取消：`session/cancel` 是通知（无响应）；正在进行的 `session/prompt` 以 `stopReason: "cancelled"` 结束，并同时放弃它等待中的 `session/request_permission` / `session/request_input`（客户端会收到 `$/cancel_request`）。`$/cancel_request` 作用于 `session/prompt` 时同样走协作取消；作用于其他请求时立即以 `-32800` 应答。在没有 turn 运行时发出的取消不会影响下一个 turn。
- 工具批准映射为 agent→client 请求 `session/request_permission`：`toolCall`（`toolCallId` / `title` / `kind` / `status` / `rawInput`）、`options`（`optionId` 为 `allow_once` / `allow_always` / `reject_once` / `reject_always`，`name`，`kind`），客户端以 `{outcome: {outcome: "selected", optionId}}` 或 `{outcome: {outcome: "cancelled"}}` 响应。请求没有超时：用户可以慢慢决定，`session/cancel` 或连接断开会终止等待。`cancelled` 不授予任何权限，也不会被记住。
- 用户提问映射为 `session/request_input`（kkagent 扩展：text 或 select，多选遵循 `multiSelect`），响应为 `{content: [...]}` 或 `{canceled: true}`。
- Slash command：`available_commands_update` 通告的命令（`/help`、`/status`、`/version` …）可直接写在 prompt 文本里（`/status`），由 kkagent 本地回答，不经过模型。

`model/list`、`fs/*`、`terminal/*`、`mcp/list`、`commands/list` 与旧 `approval/*` 接口保持可用。为兼容旧客户端，部分非标准字段仍与标准字段并列输出（`tool_call` 的 `toolKind` / `toolName`、权限选项的 `optionKind`、权限请求顶层的 `kind`），客户端响应里的旧写法 `{outcomeKind: ...}` 也仍被接受。

#### 非标准的 `session/update` 与 `_meta`

标准 v1 没有 token 记账、重试、压缩、通知与技能启用的更新。这些内容以**加法**形式发出，只读标准字段的客户端看到的与以前完全一样：

| `sessionUpdate` | 何时发 | 关键字段 |
|---|---|---|
| `usage_update` | 每次模型调用后 | 标准字段 `used`（上下文已占用）/ `size`（窗口大小，未知时为 `0`）；`_meta` 里是 `usage`（这一次调用的 `input_tokens`、`output_tokens`、`cache_read_input_tokens`、`cache_creation_input_tokens`、`input_includes_cache`）、`model`（实际运行的模型）、`contextWindow`（≥1 时才有）、`steps`、`turns`、`byModel` |
| `kkagent_notice` | turn 内的非终止警告（如跨会话文件冲突） | `level`（目前恒为 `info`）、`message` |
| `kkagent_retry` | 模型请求将重试 | `retryNumber`、`reason`、`waitSeconds`、`remainingSeconds`；**每次重试只发一条**（`initial` 恒为 `true`），倒计时由客户端自己算 |
| `kkagent_compaction` | 转录被压缩（`/compact` 或自动压缩） | `kind`（`auto` / `manual`）、`removed`、`archiveSessionId?`、`error?` |
| `kkagent_skill_activated` | 技能被载入本轮 | `skillName`、`trigger`（`user-slash` / `model-tool` / `nested-skill`） |

`tool_call_update` / `tool_call` 的 `content` 里除文本外还可能有 `{type: "diff", path, oldText?, newText}`（编辑类工具），文本块仍然是**第一个**，`rawOutput` 仍是同样的字符串，所以只读文本的宿主行为不变。

这些都写在 `initialize` 响应的 `_meta.kkagent` 里：`sessionUpdates` 列出会发的非标准 `sessionUpdate` 取值，`usageMeta: true` 表示 `usage_update._meta` 带记账。

ACP 进程的 stdout 是协议通道，不能混入普通日志；诊断信息应读取 stderr。[VS Code 扩展](../apps/vscode/README.md) 是实现了流式更新、权限/输入请求与取消的 ACP 客户端示例。

### 宿主扩展（`_kkagent/*`）

上层宿主（例如驱动多个 kkagent worker 的 supervisor 进程）可以在同一条 stdio 通道上使用标准 ACP 加一组 `_kkagent/*` 扩展方法。能力在 `initialize` 的 `_meta["kkagent/host"]` 中协商；**不发送该字段的客户端行为与以前完全一致**，agent 也不会在 `_meta` 里回应它。

```jsonc
// initialize 请求
{"_meta": {"kkagent/host": {"protocolVersion": 1, "tools": true, "toolReview": true, "llm": true, "store": {"sessions": true, "events": true}}}}
// initialize 响应（只对说了这个扩展的客户端）
{"_meta": {"kkagent/host": {"protocolVersion": 1, "tools": true, "llm": true, "store": {"sessions": false, "events": false}}}}
```

按会话的设置放在 `session/new`、`session/load`、`session/resume` 的 `_meta["kkagent/host"]`；未知字段（包括 `hostTools` 条目、`extensions`、`toolReview` 里的拼写错误）会以 `-32602` 拒绝，而不是静默丢掉一条限制：

| 字段 | 含义 |
| --- | --- |
| `role` | 使用 `[agent_roles.NAME]`（只来自用户级可信配置） |
| `toolAllowlist` | 本会话的额外白名单，与角色、进程上限取**交集**，只能收窄 |
| `hostTools` | 宿主注入的工具（见下） |
| `extensions` | `loadProjectInstructions` / `loadHooks` / `loadPlugins`，只能关闭 |
| `permissionMode` | 初始权限模式 `manual` / `yolo` / `auto` |
| `toolReview` | `{mode: "off"｜"mutating"｜"all", timeoutSecs?}`：放行前先问宿主（见下），只能收紧 |
| `replay` | 仅 `session/load`：`false` 不回放历史（默认 `true`） |

**严格白名单会话不解析斜杠命令。** 会话处于严格工具白名单（角色或 `toolAllowlist` 生效）时，`session/prompt` 的文本一律原样交给模型：以 `/help`、`/status`、`/compact` 等开头的用户消息不会被 agent 自己当命令回答（它们是交互式编辑器的界面，宿主的用户并不在那里）。`fs/*`、`terminal/*` 在同样条件下已按“方法不存在”拒绝。

**宿主工具。** `hostTools: [{name, description, inputSchema, readOnly, approval, timeoutSecs}]`。宿主必须在 `initialize` 声明 `tools: true`。工具名只能是 `[A-Za-z0-9_-]{1,64}`，不能与内置、插件或 MCP 工具同名（不允许遮蔽），`mcp__` 前缀保留。它们是普通工具：受白名单过滤，出现在模型的工具列表中。模型调用时，kkagent 向宿主发请求 `_kkagent/tool/call`：

```jsonc
// agent → host
{"method": "_kkagent/tool/call", "params": {"sessionId": "…", "toolCallId": "…", "name": "host_ping", "input": {…}, "cwd": "…"}}
// host → agent：字符串、{content: "…"}、content block 数组均可；isError: true 表示失败
{"result": {"content": "pong"}}
```

宿主工具结果可以带图片：content block 数组里的 `{type: "image", data: <base64>, mimeType}` 会作为图片块交给模型（按与其他工具图片相同的方式规整；单张解码后最大 10 MiB，一次结果最多 8 张，被拒绝的图片在文本里留下一行 `[image N omitted: 原因]`，其余内容照常保留）。

`approval: "host"`（默认）表示宿主自行决定是否执行，kkagent 不再询问；`"ask"` 先走 kkagent 的权限链（`session/request_permission`）。Plan 模式拒绝非只读的宿主工具。取消 turn 时 kkagent 对该请求发 `$/cancel_request`，并发通知 `_kkagent/tool/cancel {sessionId, toolCallId}`；超过 `timeoutSecs`（默认 600）同样取消。

**放行前通知宿主（`toolReview`）。** `yolo` / `auto` 模式下工具不经审批直接运行，宿主因此看不到、也拦不住调用。想要“自动放行但每次通知宿主、宿主可否决”的宿主，在 `initialize` 声明 `toolReview: true`，并在会话参数里设置 `toolReview: {mode}`：`mutating` 只审查非只读工具，`all` 审查全部（含 `Read` 等），`off`（默认）不审查。每个被审查的调用在执行前发出一个 agent→client 请求：

```jsonc
{"method": "_kkagent/tool/review", "params": {"sessionId": "…", "toolCallId": "…", "name": "Bash", "input": {…}, "cwd": "…", "readOnly": false}}
// host → agent
{"result": {"decision": "allow"}}                       // 放行
{"result": {"decision": "deny", "reason": "写入 /etc 被策略禁止"}}   // 否决：reason 作为错误结果交给模型
```

审查发生在白名单、PreToolCall hook 与参数校验**之后**、真正执行**之前**，所以宿主看到的就是即将执行的输入，且 yolo 也绕不过。**关闭失败**：宿主没有声明能力、请求出错、超时（`timeoutSecs`，默认 300 秒，最大 24 小时）或回复无法解析都按否决处理。子 Agent 沿用同一审查；无法逐次审查的路径（`acp:` 外部 Agent 模型别名、外部 ACP 子 Agent、goal judge 的工具循环）在启用审查的会话里被禁用。未设置 `toolReview` 的会话行为不变。

**会话与事件存储。** `[storage] backend = "host"`（或 `kkagent acp --storage host`）让宿主成为会话、消息和事件的唯一存储。宿主必须声明 `store.sessions: true`（否则 `initialize` 报 `-32602`），本地 SQLite 不会写入任何会话内容；宿主没有连接或请求失败时**关闭失败**（turn 报错），绝不回退到本地库。kkagent 通过 agent→client 请求访问存储：

`_kkagent/store/session/{create,get,list,update,delete,fork}`、`_kkagent/store/messages/{append,replace,load}`、`_kkagent/store/toolResult/record`，以及（声明 `store.events` 时）`_kkagent/store/events/{append,since,latestSeq}`。错误码 `-32002` 表示不存在，`-32003` 表示已存在。事件写入失败只记录警告；消息写入失败会让 turn 失败。Rust 宿主可以直接使用 `kkagent_core::storage::handle_store_request` 实现宿主侧。

**协议版本。** 宿主可在 `initialize` 里带 `protocolVersion`（整数，当前为 `1`）；与 agent 不一致时 `initialize` 报错，而不是各按各的理解运行。不带则不检查。agent 总在回应里给出自己的版本。`_kkagent/*` 的方法或字段有不兼容改动时才增加它。

**由宿主调用模型（`llm`）。** 宿主在 `initialize` 声明 `llm: true`，并在配置里把模型的 provider 写成 `type = "host"`（不带 `api_key` / `api_key_env` / `base_url` / `custom_headers` / `oauth`，带了就在配置校验时被拒绝）：这个 provider 的每一次模型调用都不出 worker，而是请求宿主，凭据、网络出口、限流和计费都在宿主那一侧；worker 手里没有任何密钥。流是拉取式的，和其他 `_kkagent/*` 一样走 agent→client 请求，不引入 client→agent 的推送：

```jsonc
// agent → host：开始一次调用，立刻返回 streamId（messages / tools 是 kkagent-llm 的 ChatMessage / ToolDef 原样的 JSON）
{"method": "_kkagent/llm/start", "params": {"model": "<配置里的上游模型名>", "system": "…", "messages": [{"role": "user", "content": [{"type": "text", "text": "…"}, {"type": "image", "media_type": "image/png", "data": "<base64>"}]}, {"role": "assistant", "content": [{"type": "tool_use", "id": "…", "name": "…", "input": {…}}]}, {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "…", "content": "…", "is_error": false}]}], "tools": [{"name": "…", "description": "…", "input_schema": {…}}], "maxTokens": 4096, "thinking": {"budgetTokens": 2048, "adaptive": false, "effort": "high"}, "promptCacheKey": "…"}}
{"result": {"streamId": "s1"}}
// agent → host：长轮询（waitMs 内有事件就返回），events 按顺序，done 表示流结束
{"method": "_kkagent/llm/next", "params": {"streamId": "s1", "waitMs": 20000}}
{"result": {"events": [{"type": "text_delta", "text": "你"}, …], "done": false}}
// agent → host：取消（通知，不等回复；agent 丢弃流时也会发）
{"method": "_kkagent/llm/cancel", "params": {"streamId": "s1"}}
```

事件为 `text_delta`、`thinking_delta`、`tool_use_start {id, name}`、`tool_use_input_delta {id, delta}`、`tool_use_end {id}`、`message_end {usage, stopReason}`、`rate_limited {message, retryAfterMs}`、`error {message}`。`message_end.usage` 是 `{inputTokens, outputTokens, cacheCreationInputTokens, cacheReadInputTokens, inputIncludesCache?}`，`stopReason` 为空表示正常结束。流在 `message_end` 或 `error` 之前结束算错误。宿主没有声明 `llm`、请求出错或宿主断开都**关闭失败**（turn 报错），不会回退到别的 provider。`type = "host"` 的 provider 只在 `kkagent acp` 下可用。

**会话级 MCP。** 标准 `mcpServers`（stdio / http / sse）在会话创建时启动，随会话结束而停止，不与用户配置或插件中的同名服务器冲突。严格白名单永远不可能放行 `mcp__<server>__*` 时，该服务器根本不会启动。

完整的安全边界见[安全说明](security.md#宿主与严格角色)。

### 作为库依赖

上层宿主要说这套协议、或者要用 kkagent 的模型客户端，不必把整个 kkagent 拉进来。两个库各自是叶子（`crates/kkagent-host/tests/stays_a_leaf.rs` 钉住这一点）：

| crate | 内容 | 依赖 |
|---|---|---|
| `kkagent-host` | `_kkagent/*` 宿主扩展的线上类型：`initialize` 协商、宿主工具、工具审查、宿主存储、宿主 LLM 的请求与事件 | 只有 `serde` / `serde_json` |
| `kkagent-llm` | 模型客户端：Provider 抽象、Anthropic / OpenAI（chat、responses）/ Kimi / Google 的流解析、用量 | 只有 crates.io 的库，不依赖任何 `kkagent-*` |

不需要把仓库放在某个固定目录。两种取法（`kkagent` 二进制和这两个库来自同一个提交才保证协议一致，所以**固定到同一个 `rev`**）：

```toml
# Cargo.toml：git 依赖。cargo 会在仓库里按名字找到 workspace 成员
kkagent-host = { git = "https://github.com/Ken-u/kkagent", rev = "<提交>" }
kkagent-llm  = { git = "https://github.com/Ken-u/kkagent", rev = "<提交>" }
```

或者把本仓库加成宿主仓库的 git submodule（例如 `third_party/kkagent`），再用路径依赖；宿主的 `[workspace]` 要写 `exclude = ["third_party/kkagent"]`，否则 cargo 会把路径依赖当成宿主 workspace 的成员，与 kkagent 自己的 workspace 冲突。worker 二进制同样从这份检出里构建：`cargo build -p kkagent`（宿主可用 `CARGO_TARGET_DIR` 把产物放到自己的 `target/` 下，不弄脏 submodule）。

宿主怎么找到二进制是宿主的事（kkagent 不假定任何目录）。宿主在 `initialize` 里带上 `HOST_PROTOCOL_VERSION` 和它提供的能力，agent 回显它支持的部分；一个不回显宿主能力的二进制是旧版本或不对的二进制，宿主应当在握手时就拒绝它，而不是等到某个 turn 中间才以奇怪的方式失败。

### 官方多语言 ACP 宿主 SDK

仓库 `sdk/` 目录下提供了 4 种语言的官方双向 ACP 宿主 SDK，均实现完整的 ACP v1 + `_kkagent/*`（宿主工具、放行前审查、宿主存储、宿主 LLM）协议与 **每活跃会话独立 Worker 进程管理器**（`AcpWorkerManager` / `WorkerManager`：独立工作区隔离、并发上限、空闲回收、重启后 `session/load` 自动恢复），且全部自带对接真实 `kkagent acp` 二进制的端到端兼容性测试：

| 语言 | 路径 | 依赖 | 运行兼容性测试 |
|---|---|---|---|
| Python (3.9+) | `sdk/python`（`kkagent-acp`） | 零外部依赖（纯标准库 `asyncio`） | `cd sdk/python && KKAGENT_BIN=../../target/debug/kkagent python3 -m unittest discover -s tests -v` |
| TypeScript / Node.js | `sdk/node`（`@kkagent/sdk`） | 零运行时依赖（Node `child_process`） | `cd sdk/node && KKAGENT_BIN=../../target/debug/kkagent npm test` |
| Go (1.22+) | `sdk/go`（`github.com/Ken-u/kkagent/sdk/go`） | 零外部依赖（纯标准库） | `cd sdk/go && KKAGENT_BIN=../../target/debug/kkagent go test -v ./...` |
| Rust | `sdk/rust`（`kkagent-host-sdk`） | 基于叶子 crate `kkagent-host` + `tokio` | `cargo test -p kkagent-host-sdk` |

多用户多会话部署时，建议每个活跃会话由宿主拉起独立的 `kkagent acp --storage host` worker 进程，并配合 `[tools] path_guard_mode = "strict"`、`[sandbox] mode = "workspace"`（Linux `bwrap`）与 `[extensions]` 关闭项目级指令/Hook/插件，实现 OS 进程级 + 挂载命名空间级双重隔离。

## MCP Client

kkagent 可把外部 MCP Server 的工具动态注册给模型。支持：

- stdio 子进程；
- SSE；
- HTTP / Streamable HTTP；
- 远程 OAuth 配置。

配置见[配置参考](configuration.md)。启动后通过 `/mcp` 检查连接和工具。给不可信 MCP Server 的权限应按远程代码执行能力对待：它可以看到传入参数，也可能访问网络或本机文件。

这些 MCP 工具只注册给**主会话**：内置 `explore` / `coder` / `general` 子 Agent 拿不到它们（只用各自 profile 的核心工具集，见[配置参考 · 内置 profile 的工具集](configuration.md#内置-profile-的工具集)）。要让子 Agent 用 MCP 工具，用插件声明的 `internal` 子 Agent，它挂的是插件自己声明的 MCP Server（见下节[插件外部子 Agent](#插件外部子-agentacp-与-internal)）。

## MCP Server

`kkagent mcp serve` 把 kkagent 本身暴露为一个 MCP Server——一个异步编码任务监督/委派 API，供外部编排方（网页 ChatGPT、Codex、另一个 agent）决策与规划、kkagent 执行：

### 本地工具

默认 stdio 和 `--http` 提供 `delegate`、`wait_tasks`、`continue_task`、`get_result`、`list_tasks`、`cancel`（精简为 6 个工具；`get_progress` 仅保留给 `--tunnel` 模式）。Codex 在 `delegate.prompt` 中给出目标、限制、测试命令和验收标准。

公共说明集中在 `initialize` 响应的 `instructions` 里：任务生命周期（派工 → 轮询 → 决策/追问 → 取结果 → 取消）、`wait_ms` 应短于客户端工具超时、`waiting_input` / `waiting_permission` 用 `continue_task` 解决而不要另开任务、验收要对着 `get_result` 给出的 `head`/`snapshot`，以及默认工作区。各工具描述只保留本工具特有的关键提示，不重复这套流程，也不会各写一份而逐渐不一致。

六个本地工具都带 `outputSchema`，与实际返回的可选字段和类型一致（`get_result` 含 `review_status`、`reviewed_snapshot`、`head`/`base`/`snapshot`、`completion_*`、`workspace_changed_since_completion` 等审查字段）。本地模式会省略 tunnel 专属字段和空字段，因此这些字段不出现在本地 schema 里；声明与实际返回之间的对应关系由测试锁住。

stdio 模式下，kkagent 启动时检查当前目录。启动目录位于 Git 检出内，或含有 `Cargo.toml`、`package.json`、`pyproject.toml`、`go.mod` 等项目文件或 `.kk/config.toml` 时，`delegate` 和 `list_tasks` 可省略 `workspace`，默认使用启动目录。家目录、文件系统根目录和无法识别的目录要求显式传入绝对工作区路径。本地 HTTP 调用也需要提供该路径。

项目级 AI 文件也可用于识别启动目录，包括 `AGENTS.md`、`CLAUDE.md`、`CLAUDE.local.md`、`.claude/CLAUDE.md`、`.claude/settings.json`、`.claude/settings.local.json`、`.codex/config.toml` 和 `.agents/mcp_config.json`。这些文件只在启动目录下查找，用户级 AI 配置目录要求显式指定工作区。

模型通过 `api_key_env` 取密钥时，Codex 的 stdio 配置需要显式转发自定义变量。参见[环境变量转发与后台服务重启](troubleshooting.md#模型密钥环境变量)。

Codex 的 stdio 配置省略 `cwd` 时，会从各线程的工作目录启动 MCP。如果客户端在同一个 MCP 进程上切换项目，切换后的调用需要传入新项目的绝对路径。初始化时记录的客户端名称和版本用于诊断。

`delegate` 会按 `trusted_workspaces` 检查目标目录。多个项目共享同一个 kkagent 后端时，可在 kkagent 配置中一次性列出所有受信项目。派工回执提供 `task_id`、项目目录 `workspace` 和实际执行目录 `run_dir`。新任务的 `task_id` 形如 `<目录名>-<5位随机字符>`（例如 `kkagent-k3x9a`），目录名只保留小写字母、数字和连字符，最长 12 个字符；旧版 UUID 形式的任务仍可使用。轮询、追问、返工、记录审查结果和取消均使用 `task_id`。Codex 直接在共享文件系统的 `run_dir` 中读取文件和审查 diff。

调用方丢失 `task_id`（例如上下文被压缩）时，可用 `list_tasks` 找回。它只返回目标目录的任务，按最近活动倒序，默认 5 条，可用 `limit`（最多 50）和 `status` 过滤；每条包含 `task_id`、`status`、`review`、距上次活动的秒数和简短描述。早于该列存在的旧记录没有时间戳，`updated_seconds_ago` 会省略（文本里显示 `time unknown`），不会折算成 1970 年之后的“57 年前”。该工具仅本地模式提供。

任务时间与会话耗时由 `delegate` 记录并持久化：`get_progress` 与 `get_result` 返回 `created_at` / `finished_at`（RFC 3339 UTC，未知时省略）与 `progress.elapsed_seconds`（实际执行秒数，跨 turn 累加，重启后从持久化值继续，不归零）。同一条记录如果早于这套计时存在，时间为空，不伪造。

本地模式的 `get_result` 只返回 agent 的最终报告、验收需要的 `head`、`base`、`snapshot`、`review_status`、`run_dir`、产物路径和警告，不列改动文件和 diff：调用方直接在 `run_dir` 中用 `git status`、`git diff` 审查（未跟踪文件只出现在 `git status` 中）。没有值的字段和 tunnel 专用字段（`session_id`、`plan_*`、`description` 等）会省略。

`get_result.images` 只列**本任务新增或修改**的图片：候选来自会话记录的改动文件与 `git status`（未跟踪、已改、已暂存、重命名）的交集，因此仓库里本来就有的 `docs/output.gif`、测试 fixture 不会被当成任务产物，也不会为了找图片每次扫描整棵工作区。只有非 Git 工作区（没有任何改动追踪）才退化为有界扫描，并只保留任务开始之后修改过的文件。图片内容从不出现在结果里，用 `inspect` 读取。

`completion_head` / `completion_snapshot` 是任务最近一次进入终态时捕获的 `head` 与变更快照，随任务记录持久化；`workspace_changed_since_completion` 用它们与当前工作区比较，回答"完成之后代码有没有再动过"。这个判断在进程重启后依然成立，因为比较的是持久化的检查点而不是内存标志：

- `false` — 与完成时一致；`true` — 完成之后又有改动（提交、未提交修改或新增未跟踪文件），记录验收前应重新审查当前 `head`/`snapshot`；
- 字段省略 — 没有可用检查点（旧记录、非 Git 工作区、或从未进入终态），此时是"未知"，绝不当作"未改动"。

`continue_task` 让任务离开终态时会清掉检查点（新的执行使旧的完成状态失效）；验收校验不变：`continue_task({review:{accepted, head, snapshot}})` 仍要求传入的 `head` 与 `snapshot` 和当前工作区完全一致，代码变过就拒绝旧审查结果。

长任务可用 `get_progress({task_id, wait_ms: 1800000})` 一次等待最多 30 分钟。任务结束、提出问题、请求审批或开始取消时会提前返回。本地模式下 `wake_on_todo` 默认是 `false`，待办更新不会唤醒等待；传 `true` 才会在待办更新时提前返回（tunnel 模式默认仍为 `true`）。省略 `wait_ms` 或传 `0` 会立即返回状态，tunnel 模式的等待上限为 10 秒。

待办列表用客户端游标增量返回：`todos.todo_version` 是当前版本号，下次轮询把它作为 `after_todo_version` 传回，`todos.items` 就只列该版本之后**新增或变化**的条目，`unchanged_omitted` 计数未变化的条目。**删除**无法从当前条目推断，所以用 `todos.removed_ids` 单独给出。不传 `after_todo_version` 返回全量列表（首次调用不需要任何本地状态）。游标是客户端自己携带的值，服务端不按客户端记录状态，因此多个客户端轮询同一个任务互不影响，同一游标重复查询结果稳定。游标早于保留窗口（64 个版本）时不会给出残缺增量，而是返回 `todos_lost: true` 加当前全量列表。计数（`total` / 各状态）始终描述整个列表，不受增量影响。`after_event` 的语义与原来一致。

`include_result: true` 让**已经进入终态**的任务在同一次响应里直接带上 `get_result` 的内容（`result` 字段与文本正文），省掉完成后再调一次 `get_result` 的往返。默认 `false`：不传时不会做任何与结果相关的计算，轮询开销不变。任务仍在运行时该参数被忽略（不会报错），继续按普通进度轮询。

本地模式统一使用 `wait_tasks({task_ids?, workspace?, wait_ms?, include_result?})` 等待任务完成或需要决策：

- 不传 `task_ids` 时，自动等待本工作区（省略 `workspace` 则用默认启动目录）下所有**未结束**的任务（历史已结束任务不会混入，最多 20 个，超出时返回 `truncated: true`）；没有活跃任务时立即返回 `{ timed_out: false, message: "No active tasks.", ready: [], running: [] }`。
- 传入 `task_ids` 时，只等待指定任务（也可用于直接拉取已结束任务的结果）。
- 返回结构极简，不带 `recent_events`、`todos`、`thinking_chars` 等冗余字段：
  - `timed_out`：超时且没有任务需要处理时为 `true`；
  - `ready`：已结束（默认 `include_result: true`，直接带 `result`）、提问（`pending_question`）、审批（`pending_approval`）或取消中的任务；
  - `running`：仍在运行的任务，仅含 `task_id`、`status`、`elapsed_s`（实际执行秒数）、`idle_s`（距上次活动的秒数）。

本地模式可传 `--progress-wait-ms <ms>`（例如 `kkagent mcp serve --progress-wait-ms 240000`）由服务端强制长轮询时长：不管调用方传入多小的 `wait_ms`（包括 `0`），都按该值等待，且 `initialize` 说明与工具 schema 会提示调用方省略 `wait_ms`；任务结束、提问、请求审批或开始取消仍会立即返回。该值应小于客户端的 `tool_timeout_sec`（tunnel 模式忽略此参数，维持 10 秒上限）。

等待时间应短于客户端工具调用超时。Codex 默认工具超时为 60 秒。要等待 30 分钟，在 `~/.codex/config.toml` 中找到该服务已有的 `[mcp_servers.<注册名>]` 配置段，加上 `tool_timeout_sec = 1860`。如果某次等待超时，继续使用原来的 `task_id` 查询。 [Codex MCP 配置](https://learn.chatgpt.com/docs/extend/mcp#other-configuration-options)

### Tunnel 完整工具

`--tunnel` 启用完整工具和历史计划、会话协作能力。以下是完整模式的工具：

- `list_workspaces` / `get_context` — 发现工作区（自动注册自 kkagent 会话历史 + 配置的 trusted_workspaces）与项目监督级状态；
- `inspect` / `Glob` / `Grep` — 只读查阅源码、日志、git diff、图片与任务产物，不跑 agent；Glob/Grep 复用内置搜索工具和路径策略；
- `write_plan` / `get_plan` — 持久化编排方撰写的执行计划（markdown），返回 `plan_id` / `plan_version`；修订产生新版本，历史正文仍可读取；
- `delegate` — 启动异步编码任务并立即返回 `task_id`；可传 `plan_id`，计划会安装到 session 的 `plan_file_path`，prompt 只引用路径。模型、工具、worktree 隔离均由 kkagent 自行决定；
- `get_progress` / `continue_task` / `get_result` / `cancel` — 轮询状态（queued / running / waiting_input / waiting_permission / completed / failed / cancelled）、回答提问、审批动作、追加指令、取审查摘要、取消任务；
- `worktrees`（`action: "list"` 默认 / `"discard"`）— 列出本 Server 各任务占用的 worktree（`task_id`、`branch`、`path`、`workspace`、`status`、`review`，含已结束任务的持久记录）或丢弃其中一个；
- `get_session_context`（`{session_id, offset?, limit?}`）— 分页读取某会话最近的用户/助手正文，用于补历史背景（不含 thinking 或全量工具 transcript）。

### Tunnel 客户端与 worker 协作

推荐流程：`get_context` → `Glob/Grep/inspect` → `write_plan` → `delegate` → `get_progress` → `get_result/inspect` → `continue_task`。这条流程与 `wait_ms` 超时约定同样写在 `initialize` 的 `instructions` 里；各工具描述只说明本工具的用途与参数。

- 新任务：`delegate({workspace, prompt, plan_id?, plan_version?, request_id?})`。返回 `task_id`、`session_id` 和实际 `run_dir`；审查或搜索隔离任务的代码时使用这个 `run_dir`。
- 历史会话：`continue_task({session_id, instruction})`，session_id 支持唯一前缀；恢复原会话消息、模型、fallback、工作目录和 core 保存的检查点/计划状态。与 `task_id` 互斥；已有 MCP task 会被复用，返回 task_id 后使用它轮询、回答问题和审批。
- 接续计划：`continue_task({task_id, plan_id, plan_version, instruction?})`。省略版本使用最新版本；仅编辑 `write_plan` 不会影响正在执行的任务。
- 审查交接：执行状态 `completed` 与 `review_status: awaiting_review` 分开。`get_result` 返回 base/head、包含未提交及未跟踪修改的 snapshot、工作区状态、worker 报告及产物路径。验收使用 `continue_task({task_id, review:{accepted:true, head, snapshot}})`；传 false 记录需修改，然后另发 instruction。代码快照不匹配时拒绝旧审查结果。验收不会自动提交或发布；继续执行时需明确指令和验证范围。快照要求 Git 仓库至少已有一个 commit；非 Git 工作区仍可执行、查阅和继续任务。
- 指令重试：`delegate`、`continue_task`、`write_plan`、`cancel` 支持 `request_id`，相同工具及相同参数重试返回保存的回执；不同参数复用同一个 ID 会报错。它防止正常网络重试重复派工，不承诺进程恰在动作与回执落盘之间崩溃时的 exactly-once；崩溃后先查任务状态再决定是否重发。
- 增量进度：`get_progress({task_id, after_event})` 返回 `event_cursor` 和较新的 recent_events；`events_lost` 表示已超出有限保留窗口。需要历史背景时用 `get_session_context({session_id, offset?, limit?})` 分页获取最近用户/助手正文，不返回 thinking 或全量工具 transcript。

任务、计划版本和重试回执复用 transcript SQLite 连接持久化；会话消息由原有 AgentLoop 持久化。服务重启后不会自动执行未完成任务，而是标记失败并提示显式继续；已经完成的报告和审查记录仍可查询。重启前尚未消费的指令及交互回答不会自动重放，客户端应核对历史后重新给出需要执行的指令。历史 CLI/TUI session 的恢复面向已经停止执行的会话，不用于接管另一个进程中仍在运行的 turn。

搜索参数保留 `workspace`、`pattern`、`path`、`limit`；Grep 另有 `glob`、`case_insensitive`、`context` 和 `offset`，返回匹配行号。Glob 被截断时可缩小 pattern/path 或提高 limit（最大 2000）；Grep 依赖本机 `rg`。只读搜索限制在指定 workspace 内，并沿用敏感路径和忽略规则。

Diff 示例：

```json
{"kind":"diff","workspace":"/path/to/repo","base":"HEAD~1","head":"HEAD","format":"files"}
{"kind":"diff","workspace":"/path/to/repo","base":"main","head":"feature","merge_base":true,"path":"src/main.rs","offset":0,"limit":400}
```

`base/head` 都不传时对比 HEAD 与当前工作区（含已暂存修改）；只传 base 时对比该版本与工作区；head 必须与 base 一起传。`format` 为 `patch`（默认）、`stat` 或 `files`，通过 `next_offset` 继续分页。未跟踪文件不在 git diff 内，应按 `get_result.working_tree_status` 用 inspect 读取。`reviewed_snapshot` 记录已验收的快照，后续代码变化后应重新审查当前 snapshot。

### 传输方式

```bash
# stdio（默认）：MCP 客户端以子进程方式拉起,协议走 stdin/stdout
kkagent mcp serve

# Streamable HTTP(本地端口,方便远程/网页客户端连接)
kkagent mcp serve --http                    # 默认 127.0.0.1:8788
kkagent mcp serve --http 0.0.0.0:9000 --http-token <token>

# 后台运行(与 `kkagent server` 相同的 daemon 模式)
kkagent mcp serve --daemon --http           # 立即返回,日志在 ~/.kkagent/mcp-http-daemon.log
kkagent mcp status                          # 查看状态(pid/地址/tunnel)
kkagent mcp status --json                   # 机器可读
kkagent mcp stop                            # 停止(SIGTERM,会一并停掉 tunnel-client)
```

HTTP 模式下 MCP 客户端 `POST http://<addr>/mcp`（JSON-RPC,响应为 `application/json`；通知返回 `202`）,`GET /healthz` 免认证探活。Bearer 认证必须：`--http-token` > `KKAGENT_MCP_HTTP_TOKEN` 环境变量 > 复用 `~/.kkagent/http_token`（与 `kkagent server --http` 共用,0600 权限）。HTTP 端口能被路由到的任何进程访问——kkagent mcp 可执行任意委派编码任务,因此未配置 token 时拒绝启动；绑定非回环地址前请确认网络边界。浏览器带 `Origin` 的请求仅接受 loopback；无 Origin 的非浏览器客户端（含 tunnel-client）不受影响。

`kkagent mcp serve` 启动时会连接（或自动拉起）本机 standalone `kkagent server`（与 TUI 相同的 UDS）。`delegate` 在该 server 上创建 session 并跑 AgentLoop，因此可用 TUI `--resume <session_id>` **直播**同一会话；turn 进行中 TUI 侧再发 prompt 会因 busy 被拒绝。协议版本协商支持 `2024-11-05` / `2025-03-26` / `2025-06-18`（故意保持兼容，不强制更新 transport）。

`write_plan` 将计划正文落盘为 markdown（`~/.kkagent/mcp-plans/`）。`delegate` 经 `sessions.create` 拿到真实的 `plan_file_path` 后拷到该确切路径；Agent 侧 `Read` 仅对该路径做只读特例（不放开整个 session 目录），对齐默认 Plan 模式；**不会**把全文灌进首条 user message。

### OpenAI Secure MCP Tunnel（接入 ChatGPT）

Secure MCP Tunnel 让 **ChatGPT / Codex / Responses API** 调用你本机的 `kkagent mcp serve`，**不需要**把 MCP 端口暴露到公网：本机只出站访问 `api.openai.com:443`，OpenAI 产品走托管的 tunnel 端点，由 `tunnel-client` 把请求转到本地 HTTP MCP。

官方总览：[Secure MCP Tunnel](https://developers.openai.com/api/docs/guides/secure-mcp-tunnels)；操作细节也可对照 [tunnel-client end-user guide](https://github.com/openai/tunnel-client/blob/master/docs/end-user-guide.md)。

#### 1. 准备权限与三个值

| 值 | 从哪里拿 | 用途 |
| --- | --- | --- |
| `tunnel_id`（形如 `tunnel_` + 32 位 hex） | [Platform → Tunnels](https://platform.openai.com/settings/organization/tunnels)，或 `tunnel-client admin tunnels create` | ChatGPT 与 `tunnel-client` / `kkagent --tunnel` 必须用**同一个** id |
| `CONTROL_PLANE_API_KEY`（`sk-...`） | [Platform → API keys（Runtime）](https://platform.openai.com/settings/organization/api-keys) | 长期守护进程鉴权（`tunnel-client run` / `kkagent --tunnel`） |
| `OPENAI_ADMIN_KEY`（可选） | [Platform → Admin keys](https://platform.openai.com/settings/organization/admin-keys) | **仅**用于 CLI 创建/改/删 tunnel，**不要**塞进长期 daemon |

权限拆分（Platform **组织级**，不是 project 级）：

- **创建 / 编辑 tunnel**：Tunnels **Read + Manage**
- **跑 tunnel-client / 在 ChatGPT 里选 tunnel**：Tunnels **Read + Use**
- 建 Runtime key 时选 **Restricted**，勾选 Tunnels **Read + Use**；不要用 Admin key 或 “All” 当长期密钥
- ChatGPT **开发者模式**是另一套 workspace 权限：Enterprise/Edu 需 workspace 管理员开通，用户再在 Settings → Security and login 里打开（见 OpenAI Help Center 的 developer mode 说明）

角色 / 组： [Organization roles](https://platform.openai.com/settings/organization/people/roles)、[groups](https://platform.openai.com/settings/organization/people/groups)。新角色生效可能需要最多约 30 分钟。

#### 2. 申请（创建）tunnel，并挂上 ChatGPT workspace

1. 打开 [Platform tunnel settings](https://platform.openai.com/settings/organization/tunnels)，选中正确的 Platform organization。
2. **Create tunnel**，填名称 / 描述。
3. **关联（association）**——这一步决定 ChatGPT 里能不能看到它：
   - 勾选（或添加）**管理该 tunnel 的 Platform organization**；
   - 勾选（或添加）**要用它的 ChatGPT workspace**（Business / Enterprise / Edu 等）；
   - 若 Codex / Responses API 会从**另一个** Platform org 调用，也把那个 org 加进去。
4. 保存后复制 `tunnel_id`。

也可用 Admin key 脚本化创建（需已有 org / workspace id）：

```bash
export OPENAI_ADMIN_KEY=...
tunnel-client admin tunnels create \
  --name "kkagent local" \
  --description "Routes ChatGPT to local kkagent mcp serve" \
  --organization-id <ORG_ID> \
  --workspace-id <CHATGPT_WORKSPACE_ID>
```

注意：

- 只关联个人 Platform org、**没有**目标 ChatGPT workspace 时，Enterprise/Edu 的 workspace 选择器里通常**不会**出现该 tunnel。
- Platform org 与 ChatGPT workspace 需能被 OpenAI 校验为同一实体；企业侧自动关联失败时，需联系 OpenAI account team 做人工 mapping（客户侧无法强制绑定）。

#### 3. 创建 Runtime API key

1. 打开 [Runtime API keys](https://platform.openai.com/settings/organization/api-keys)。
2. Create → **Restricted** → Tunnels **Read** + **Use**。
3. 复制 `sk-...`，仅放进环境变量 / secret store，不要写进 argv 或 git。

#### 4. 安装 tunnel-client

```bash
# macOS
brew install openai/tools/tunnel-client

# 其他平台：Platform Tunnels 页的下载链接，或
# https://github.com/openai/tunnel-client/releases/latest
tunnel-client --version
tunnel-client help quickstart   # 可选自检路径
```

本机还需能出站访问 `api.openai.com:443`（若配置 control-plane mTLS 则为 `mtls.api.openai.com:443`），并访问本地 kkagent HTTP MCP。

#### 5. 启动 kkagent（推荐一条命令）

先确保本机已有可用的 kkagent 配置（`~/.kkagent/config.toml`）、trusted workspace，以及 HTTP bearer token（`--http-token` / `KKAGENT_MCP_HTTP_TOKEN` / 默认 `~/.kkagent/http_token`）。

```bash
export CONTROL_PLANE_API_KEY=sk-...          # 上一步的 Runtime key
kkagent mcp serve --tunnel tunnel_xxxxxxxxxxxx  # 隐含 --http，默认 127.0.0.1:8788
```

可选：

```bash
# 指定 tunnel-client 路径 / 监听地址 / token
kkagent mcp serve --tunnel tunnel_xxx \
  --tunnel-client /path/to/tunnel-client \
  --http 127.0.0.1:8788 \
  --http-token "$(cat ~/.kkagent/http_token)"

# 后台（日志 ~/.kkagent/mcp-http-daemon.log）
kkagent mcp serve --daemon --tunnel tunnel_xxx
kkagent mcp status
kkagent mcp stop    # 会一并停掉 tunnel-client
```

kkagent 会：

1. 先起本地 Streamable HTTP MCP（`/mcp` + `/healthz`）；
2. 再以子进程跑 `tunnel-client`，把本地 `http://127.0.0.1:<port>/mcp` 挂到该 `tunnel_id`；
3. 自动注入 `MCP_EXTRA_HEADERS` / `MCP_DISCOVERY_EXTRA_HEADERS`（Bearer）与 `CONTROL_PLANE_POLL_CHANNELS=main`。

启动失败（缺 API key、找不到 binary、tunnel-client 启动窗口内退出）会让整个 `mcp serve` 失败；运行中断线仅警告，本地 HTTP 仍可用。

手动跑 tunnel-client 时，以下示例会转发默认本地工具集。使用 `kkagent mcp serve --tunnel` 启用完整工具集。

```bash
export CONTROL_PLANE_API_KEY=sk-...
export KKAGENT_MCP_HTTP_AUTH="Bearer $(cat ~/.kkagent/http_token)"
# 先单独起：kkagent mcp serve --http
tunnel-client run \
  --control-plane.tunnel-id tunnel_xxx \
  --mcp-server-url http://127.0.0.1:8788/mcp
# 仍需自行设置 MCP_EXTRA_HEADERS / MCP_DISCOVERY_EXTRA_HEADERS；
# env: 引用必须是整个 header 值，例如 Authorization: env:KKAGENT_MCP_HTTP_AUTH
```

#### 6. 把 tunnel 挂到 ChatGPT

在 **`kkagent mcp serve --tunnel ...` 保持运行**（`/healthz` 正常）的前提下：

1. 用目标 workspace 登录 [ChatGPT](https://chatgpt.com)。
2. 确认账号已开 **developer mode**（Settings → Security and login；企业需管理员授权）。
3. 打开连接器 / 插件设置之一：
   - [Connectors](https://chatgpt.com/#settings/Connectors)，或
   - ChatGPT Plugins → **+** 新建 developer-mode app。
4. **Connection** 选 **Tunnel**。
5. 在列表中选中你的 tunnel，或粘贴同一个 `tunnel_id`。
6. 保存后，在对话里启用该 connector / app，即可调用 kkagent 暴露的工具（`write_plan`、`delegate`、`get_progress` 等）。

创建或发现 connector 时 tunnel-client **必须在线**；停掉 `kkagent mcp serve` 后工具调用会失败。

Codex / Responses API：在 MCP tool 定义里传 `tunnel_id`（不要把 OpenAI 托管 tunnel URL 填进 `server_url`）。示例见 [官方 Secure MCP Tunnel 文档](https://developers.openai.com/api/docs/guides/secure-mcp-tunnels)。

#### 7. 建议验收顺序

1. 本机：`curl -sS -H "Authorization: Bearer <token>" http://127.0.0.1:8788/healthz`
2. （若单独跑 tunnel-client）打开其 `/readyz` 与 `/ui`，确认 healthy / ready / connected
3. ChatGPT：Connectors 里能看到并选中 tunnel → 对话里能 `list_workspaces` / `get_context`
4. 完整链路：`write_plan` → `delegate` → `get_progress` → `get_result`；可用 TUI `kkagent --resume <session_id>` 直播同一 session

#### 8. 常见问题

| 现象 | 排查 |
| --- | --- |
| Platform 提示 “Tunnels access required” | 组织选错，或角色缺 Read/Manage/Use；等角色传播后再试 |
| Platform 有 tunnel，ChatGPT 列表没有 | tunnel 未关联目标 **ChatGPT workspace**；操作者缺 Tunnels **Use**；daemon 未 ready；新建后稍等传播 |
| ChatGPT 能选 tunnel 但工具 401 / discover 失败 | 检查 kkagent bearer token；缺 `MCP_DISCOVERY_EXTRA_HEADERS`（kkagent 托管模式已自动设） |
| `kkagent mcp serve --tunnel` 立刻退出 | `CONTROL_PLANE_API_KEY`、tunnel id、出站 `api.openai.com:443`、`tunnel-client doctor` / 日志 |
| 企业 workspace 无法关联 Platform org | 联系 OpenAI account team 做人工 association，客户无法自助强制绑定 |

#### 相关链接

- [Platform Tunnels](https://platform.openai.com/settings/organization/tunnels)
- [Runtime API keys](https://platform.openai.com/settings/organization/api-keys)
- [ChatGPT Connectors](https://chatgpt.com/#settings/Connectors)
- [openai/tunnel-client](https://github.com/openai/tunnel-client) / [Releases](https://github.com/openai/tunnel-client/releases/latest)
- [OpenAI Secure MCP Tunnel guide](https://developers.openai.com/api/docs/guides/secure-mcp-tunnels)

## Skills

Skill 是一个目录中的 `SKILL.md`。发现顺序包括：

1. `~/.kkagent/skills/<name>/SKILL.md`；
2. `.kkagent/skills/<name>/SKILL.md`；
3. 兼容目录 `.agents/skills/` 和 `.kimi/skills/`；
4. 工程根目录 `AGENTS.md` 和 `.kkagent/AGENTS.md` 作为项目指令。

在工程目录运行 `kkagent --dump-system-prompt` 可确认 Skill 目录段和项目指令是否被注入。

最小示例：

```markdown
# rust-review

当用户要求审查 Rust 代码时，先运行 cargo fmt --check 和 cargo clippy，
再按正确性、安全性、跨平台和测试覆盖率输出问题。
```

Skill 可使用简单 frontmatter：

```markdown
---
name: rust-review
description: Review Rust changes before release
version: 1.0.0
triggers: [review, release]
---

按 references/checklist.md 执行检查。
```

Skill 目录**不会**经符号链接加载：skills 根目录下作为符号链接的子目录会被跳过（日志里有一条警告），请把目录本身放进去；这与手工放置的插件目录不同（见[插件](#插件)）。

Skill 名只能包含 ASCII 字母、数字、`-`、`_`。`SKILL.md` 最大 256 KiB；目录中的资源会被列给模型，`Skill` 工具可用 `resource` 参数读取最大 1 MiB 的 UTF-8 文本资源，并阻止绝对路径、`..` 和符号链接逃逸。每次列出或加载都会重新扫描，因此编辑无需重启。

同名优先级为项目 `.kkagent` > 项目 `.agents` > 项目 `.kimi` > 插件市场安装的 Skill（`~/.kkagent/plugins/skills/`）> `extra_skill_dirs` > 用户目录。独立 Server 会按每个 Session workspace 单独发现。Skill 不会绕过工具权限；`merge_all_available_skills = true` 会增加初始上下文占用。

## Hooks

除 TOML 配置外，还会发现：

- `~/.kkagent/hooks.json`；
- `<workspace>/.kkagent/hooks.json`。

JSON 示例：

```json
[
  {
    "event": "pre_tool_call",
    "command": "/absolute/path/to/policy-check",
    "args": ["--strict"],
    "timeout_ms": 5000
  }
]
```

Hook 进程工作目录是当前 workspace，并收到 `KKAGENT_HOOK_EVENT` 和 `KKAGENT_HOOK_CONTEXT`。stdout 可返回 JSON：

```json
{"block": true, "reason": "production deploy is disabled"}
```

或返回 `{"rewrite": {...}}` 改写上下文。TOML、用户 JSON 和项目 JSON 会合并；项目 Hook 按 Session workspace 动态读取。`matcher` 支持 `Bash`、`mcp_*` 等模式。`pre_tool_call` 启动失败、非零退出或超时会阻断工具；stdout/stderr 会持续排空并各限制为 64 KiB，timeout 最大 300 秒。Hook 本身是本机可执行代码，项目 Hook 只应在可信仓库中启用。

## 插件

> 面向插件作者的上手指南与 manifest 字段参考见[插件开发指南](plugin-development.md)；
> 本节是机制原理参考。

插件从 `~/.kkagent/plugins/<directory>/` 发现，也兼容
`~/.kkagent/plugins/managed/<id>/` 布局。手工放置的插件目录**会跟随符号链接**（方便把开发中的插件链接进来），无论有没有 `installed.json`；`managed/` 下的目录在存在 `installed.json` 时必须解析到 `managed/` 内部，指向外部的符号链接会被忽略（并记录警告）。市场安装的 ZIP 里的符号链接一律拒绝。对比：Skill 目录从不跟随符号链接。Manifest 按以下优先级读取：

1. `kk.plugin.json`；
2. `.kk-plugin/plugin.json`；
3. 旧版 kkagent `plugin.json`。

KK plugin 使用 `mcpServers` 字段声明工具服务。最小示例：

```json
{
  "name": "code-search",
  "version": "0.1.0",
  "description": "Remote source search",
  "systemPrompt": "Use CodeSearch to locate remote source before reading local files.",
  "mcpServers": {
    "search": {
      "transport": "stdio",
      "command": "python3",
      "args": ["./scripts/mcp_server.py"],
      "cwd": "./"
    }
  }
}
```

stdio `command` 必须是 PATH 中的命令，或以 `./` 开头、位于插件根目录内的文件；
`cwd` 同样必须以 `./` 开头且不能通过 `..` 或符号链接逃逸插件目录。未填写
`cwd` 时默认使用插件根目录。运行时会注入 `KKAGENT_HOME` 和
`KKAGENT_PLUGIN_ROOT`。

Plugin MCP server 使用 `plugin-<plugin-id>:<server-name>` 作为运行时名称，避免与
`config.toml` 中的 MCP server 冲突。kkagent 启动时自动连接；每个 Agent turn 构建工具
注册表时都会读取当前 MCP 工具集，因此新 session 自动获得插件工具。修改或安装插件后
执行 `/plugins reload`，会重新扫描 manifest、重启 MCP 连接，并让后续 turn 使用新的工具。

暴露给模型的工具名使用缩短的命名空间：单 server 插件为 `mcp__<plugin-id>__<tool>`，
多 server 插件为 `mcp__<plugin-id>_<server-name>__<tool>`（例如
`mcp__rk-codesearch__CodeSearch`）。命名空间超过 32 字符或不同插件产生相同命名空间时，
会追加稳定的短哈希后缀消歧。运行时名称（`/mcp`、`disabled.toml`、OAuth 凭据存储）
不受影响，仍使用完整形式。

旧版 `prompt_append` 仍兼容，等价于 `systemPrompt`。插件 MCP 可通过 `/mcp` 以其运行时
名称启用或禁用，状态保存在 `~/.kkagent/disabled.toml`。插件进程是本机可执行代码，只应
安装可信插件；损坏的 MCP 声明会作为 `/plugins` diagnostics 展示，并且不会阻止其他插件加载。

### 插件 Override

插件可以覆盖内置工具和替换基础系统提示词，用于深度定制（如把 `Web` 换成 Tavily
MCP、发行版自定义 persona）：

```json
{
  "name": "kk-web-tavily",
  "version": "1.0.0",
  "description": "Replace built-in Web with Tavily MCP",
  "systemPrompt": "You are MyAgent...",
  "replaceSystemPrompt": true,
  "toolOverrides": {
    "Web": "tavily.tavily_search"
  },
  "mcpServers": {
    "tavily": { "command": "npx", "args": ["-y", "tavily-mcp"] }
  }
}
```

- **`toolOverrides`**：`内置工具名 → "<server>.<tool>"`（server 必须属于本插件的
  `mcpServers`）。应用时机是工具注册表构建的最后一步：桥接后的 MCP 工具会以内置
  工具的原始名字（如 `Web`）注册，内置实现被完全替换，对模型不可见。替换采用**身份继承**语义：wire 名、渐进
  披露（Inline/Deferred）、只读判定、审批规则与被覆盖工具完全一致，只有描述、参数
  schema 与执行逻辑来自替换者。**生效范围只有主会话**：内置 `explore` / `coder` /
  `general` 子 Agent 自己构造工具注册表，既不调用 `apply_plugin_tool_overrides`、
  也不注册插件 MCP，所以它们拿到的仍是内置实现（唯一例外是 `Web` —— 子 Agent 从
  父会话共享的 `WebServicesConfig` 构造，因此 `services` 段的后端覆盖对子 Agent 同样
  生效）。需要子 Agent 使用插件实现时，可声明 `internal` 子 Agent 并显式接入插件私有 MCP 工具（它不会自动继承主会话的 `toolOverrides`）。
- **`services`**：服务后端覆盖（免 MCP）。`webSearch`/`webFetch` 字段与 `config.toml`
  的 `[services.web_search]`/`[services.web_fetch]` 同构，启用即整体替换用户配置。
  适合"只换搜索 provider"这类场景：不换工具实例，schema/权限/披露零变化，不拉起
  任何进程。多插件声明同一服务按插件名字典序取第一个。详见
  [插件开发指南](plugin-development.md#服务覆盖免-mcp)。
- **`replaceSystemPrompt`**：`systemPrompt` 从「追加」变为「替换基础 persona」。
  workspace 注入（AGENTS.md）、skills、其他插件的追加段仍然叠加在后面。主会话与
  子代理统一生效。多个插件声明替换时按插件名字典序取第一个，其余记入日志警告。

**策略边界**（`kkagent-config/src/plugin_policy.rs`）。内置工具共 21 个（`config::KNOWN_TOOL_NAMES`），全部列出：

**永不可覆盖（4 个）**——权限/计划模式守卫按工具名硬编码，替换会绕过安全检查，即使写入 `extra_overridable_tools` 也会被拒绝：

| 工具 | 原因 |
|---|---|
| `AskUserQuestion` | auto 模式强制 deny 守卫（防止无人值守会话卡在提问） |
| `EnterPlanMode` | 计划模式入口守卫 |
| `ExitPlanMode` | 计划模式审批出口守卫 |
| `Goal` | 目标生命周期与预算守卫 |

**默认可覆盖（5 个）**——低风险/纯数据面工具，manifest 声明即可替换：

| 工具 | 说明 |
|---|---|
| `Web` | web search/fetch（最常见的 override 目标） |
| `TaskOutput` | 后台任务/子代理结果查询 |
| `Skill` | skill 加载 |
| `Cron` | 定时任务管理 |
| `ReadMediaFile` | 媒体文件读取 |

**需配置显式开启（12 个）**——文件写入、命令执行、代理与内部机制类工具，须在 `config.toml` 中 opt-in：

```toml
[plugins]
extra_overridable_tools = ["Bash"]  # 可列多项
```

| 工具 | 风险点 |
|---|---|
| `Bash` | 绕过沙箱/shell AST 安全检查/path policy |
| `Edit` | 绕过路径守卫与文件冲突检测 |
| `Write` | 同上 |
| `Read` | 绕过敏感文件检查与工作区边界（只读，风险较低） |
| `Grep` / `Glob` | 绕过工作区路径边界 |
| `TodoList` | 低风险，但与 TUI 状态展示联动 |
| `Agent` | 子代理启动（权限模式随宿主，但描述/协议可能被替换） |
| `AgentSwarm` | 同上，批量并发扇出 |
| `WritePlan` | 计划模式配套（覆盖后计划文件写入流程失效） |
| `SelectTools` | 延迟工具加载机制（覆盖可能破坏 MCP 工具发现） |
| `GenerateImage` | 生图后端调用（写出图片到工作区，绕过路径审批） |

MCP 工具（`mcp__*` 命名空间）不属于内置工具：`toolOverrides` 的目标是内置工具名，对
`mcp__*` 名字默认同样被策略拒绝，如确需替换另一插件的 MCP 工具也要走
`extra_overridable_tools` 显式 opt-in。

被策略拒绝或源工具不可用（server 未连接/被禁用）的 override 会**自动回退**到内置实现，
并在日志中输出诊断，不会让工具消失。

### 插件 Slash 命令

`slashCommands` 支持完整命令定义，TUI 中以 `/plugin:<name>` 形式补全和执行：

```json
"slashCommands": [
  {
    "name": "search",
    "description": "Search the web",
    "argumentHint": "<query>",
    "promptTemplate": "Search the web for {{args}} and summarize the top results."
  }
]
```

执行时模板中的 `{{args}}`（全部参数）和 `{{arg0}}`、`{{arg1}}`…（逐词）展开为用户
输入，渲染结果作为普通用户消息提交给 agent。旧版纯命令名列表仍兼容，仅出现在补全中。

### 插件外部子 Agent（ACP 与 internal）

`subagents` 字段把外部能力注册为新的子 Agent 类型，kkagent 两种执行方式：
`transport: "acp"`（外部 agent 进程，典型 Cursor CLI 的 `agent acp` 模式，stdio
JSON-RPC 驱动）与 `transport: "internal"`（进程内 kk agent loop：kk 模型 + 工具
allowlist + 插件私有 MCP，委派时懒加载、主会话零上下文成本，适合接入工具很多的
wiki/知识库）。类型以限定名 `<plugin-id>.<name>` 进入 `Agent` 工具的 profile 枚举，
同步委派、后台运行 + `TaskOutput` 轮询、取消均与内建子 agent 一致，事件镜像一致。
字段参考与完整示例见
[插件开发指南](plugin-development.md#外部子-agentacp-与-internal)、
`plugins/official/kk-cursor-agent/`（acp）与 `plugins/official/kk-wiki-agent/`
（internal）。

`transport: "acp"` 的子 Agent 还会自动出现在 `/model` 里（别名
`acp:<plugin-id>.<name>`，如 `acp:kk-cursor-agent.cursor`，无需任何配置）：选中后
整个会话改由外部 agent 执行，kkagent 的 TUI 负责渲染文本、思考、工具卡片和 Todo，
并把外部 agent 的权限请求、`ask_question`、`create_plan` 转给用户；外部 agent 用的模型
由它自己决定，TUI 只显示它汇报的模型与思考等级，`/effort` 可调整思考等级；会话转录保持
普通结构，随时可以切回普通模型接管，`/export-md` 照常可用。与委派用法的差异（
`autoApprove` / `promptPrefix` 不生效、空闲超时、steer 排队、`/undo` 不回退外部
改动等）见[插件开发指南 · 作为会话后端使用](plugin-development.md#作为会话后端使用model)。


### 插件市场

顶层 `plugin_marketplace` 配置默认市场（本地路径、`file://` 或 HTTP(S) URL），
`KKAGENT_PLUGIN_MARKETPLACE_URL` 只覆盖这一项。多个市场用 `plugin_marketplaces`：

```toml
plugin_marketplace = "https://plugins.example.com/marketplace.json"
plugin_marketplaces = [
  "http://10.10.10.205:8091/bjc/kk-plugins",
  { name = "team", source = "/data/kk-plugins/marketplace.json" },
]
```

两者都未设置时，如果 `~/.kkagent/plugins/marketplace.json` 存在则自动使用。
通过 `/plugins` 弹窗添加的市场仍保存在 `~/.kkagent/plugins/marketplaces.json`。
Marketplace JSON 至少包含 `id` 和 `source`：

```json
{
  "version": "1",
  "plugins": [
    {
      "id": "code-search",
      "type": "plugin",
      "tier": "curated",
      "displayName": "Code Search",
      "version": "1.2.0",
      "description": "Search remote source indexes",
      "keywords": ["code-search"],
      "source": "./code-search"
    },
    {
      "id": "release-notes",
      "type": "skill",
      "tier": "curated",
      "displayName": "Release Notes",
      "version": "1.0.0",
      "description": "Draft release notes from the git history",
      "keywords": ["skill", "changelog"],
      "source": "./release-notes"
    }
  ]
}
```

`type` 省略时按 `plugin` 处理，只接受 `plugin` 与 `skill` 两种。

本地 marketplace 的 `source` 支持相对目录或 ZIP、绝对路径和 `file://`；远程
marketplace 的相对 `source` 应指向 ZIP。也支持普通 HTTP(S) ZIP，以及 GitHub /
GitBucket 等 GitHub 兼容 forge 的仓库、`tree/<ref>`、`tree/<ref>/<subdir>`、
release tag 和 commit URL。多插件单体仓库用 `tree/<branch>/<plugin-dir>` 指向子目录；
安装时下载 `{repo}/archive/<ref>.zip`（GitHub 走 `codeload.github.com`）并只取该子目录。
若 marketplace 配置的是仓库首页（HTML），会自动尝试
`raw/main/marketplace.json` 与 `raw/master/marketplace.json`。安装内容先进入临时目录，
验证 `kk.plugin.json` 后复制到 `~/.kkagent/plugins/managed/<id>/`，再原子更新
`~/.kkagent/plugins/installed.json`；失败时恢复原版本。ZIP 下载限制为 64 MiB、解压后
限制为 256 MiB/10000 个文件，并拒绝路径逃逸与符号链接。

`type = "skill"` 的条目安装的是 Skill 包而不是插件：源目录（或 ZIP、forge 子目录）
必须带 `SKILL.md`，其中的 `name` 必须等于条目 `id`，`version` 用作已安装版本号。
安装位置是 `~/.kkagent/plugins/skills/<id>/`，Server 会把该目录追加到 Skill 搜索
路径（位于用户 `~/.kkagent/skills/` 之后、项目 `.kkagent/skills/` 之前，因此项目内
同名 Skill 会覆盖市场安装的版本）。同一份 `installed.json` 用 `kind` 字段区分两类
记录；禁用记录只写在本条 `enabled` 上，因此移除市场安装的 Skill 会连同目录一起删除
（插件的目录会保留）。未显式声明 `type` 时，直接安装（`/plugins install <源>`）按
包内容自动判断：有 `kk.plugin.json` 装成插件，否则有 `SKILL.md` 装成 Skill。

直接执行 `/plugins` 会打开多级管理弹窗：首页可进入已安装插件、插件市场，也可添加
marketplace、从本地目录/ZIP/GitHub 来源安装或重新加载。选择 marketplace 后会先显示
插件列表，再进入插件详情执行安装或更新；已安装插件详情支持启用、禁用、更新和带确认
的移除。通过弹窗添加的 marketplace 会验证后保存到
`~/.kkagent/plugins/marketplaces.json`，下次启动仍然可用。配置文件中的
`plugin_marketplace` / `plugin_marketplaces` 以及环境变量指定的默认 marketplace
也会显示在同一列表中（配置来源不可从弹窗删除）。

```text
/plugins marketplace [source]
/plugins install <marketplace-id-or-source>
/plugins update <id>
/plugins enable <id>
/plugins disable <id>
/plugins remove <id>
/plugins info <id>
/plugins reload
```

这些子命令保留用于脚本和快速操作；不带参数的 `/plugins` 是推荐的交互入口。

`remove` 删除安装记录但保留托管副本，重新安装即可恢复。安装和更新会执行插件声明的
本机程序，因此只能使用可信 marketplace 和插件源。

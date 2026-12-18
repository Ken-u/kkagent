# 插件开发指南

面向插件作者的上手与参考文档。机制原理（发现顺序、命名空间、marketplace 安装流程）见
[extensions.md](extensions.md)；本文专注"怎么写、怎么测、怎么发"。

插件 = 一个包含 manifest 的目录 + 一个或多个 MCP server。kkagent 不执行插件代码本身，
只按 manifest 拉起声明的 MCP 进程/连接，把工具、提示词、slash 命令注入会话。因此：

- 插件可以用**任何语言**实现，只要能跑 MCP server（官方 SDK 覆盖 TypeScript/Python/Go/Rust 等）；
- 也可以**零代码**：直接复用社区现成 MCP server（`npx` 一行声明），或只发提示词/slash 命令。

> 本文假设你已了解 MCP server 的基本写法（tools/list、tools/call、JSON Schema 参数）。
> 从零开始请先读 [MCP 官方文档](https://modelcontextprotocol.io) 与对应语言的 SDK；
> 只做 override/slash 命令/提示词则完全不需要 MCP 知识。

## 快速上手（5 分钟）

建一个目录，放入 `kk.plugin.json`：

```json
{
  "name": "my-first-plugin",
  "version": "0.1.0",
  "description": "My first kkagent plugin",
  "mcpServers": {
    "fetch": {
      "command": "uvx",
      "args": ["mcp-server-fetch"]
    }
  }
}
```

在 TUI 里安装本地目录并重载：

```text
/plugins install /absolute/path/to/my-first-plugin
/plugins reload
```

对话里让模型抓取一个网页——它会使用 `mcp__my-first-plugin__fetch` 工具（单 server 插件
命名空间就是插件 id）。`/mcp` 可查看连接状态，`/plugins info my-first-plugin` 看详情。

## Manifest 字段参考

文件名优先级：`kk.plugin.json` > `.kk-plugin/plugin.json` > 旧版 `plugin.json`。

### 顶层字段

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `name` | string | ✅ | 插件 id。须匹配 `[a-z0-9][a-z0-9_-]{0,63}`（小写字母/数字/`-`/`_`，小写或数字开头，≤64 字符），同时是单 server 插件的工具命名空间 |
| `version` | string | — | 语义化版本（进入 marketplace 时会校验 semver） |
| `description` | string | — | 一句话描述，`/plugins` 列表展示 |
| `systemPrompt` | string | — | 提示词文本。默认**追加**到系统提示词；配合 `replaceSystemPrompt` 变为**替换**。别名 `prompt_append` |
| `replaceSystemPrompt` | bool | — | `true` 时 `systemPrompt` 替换基础 persona（主会话与子代理统一生效）。别名 `replace_prompt` |
| `toolOverrides` | object | — | `{ "内置工具名": "<server>.<tool>" }`，见[覆盖内置工具](#覆盖内置工具) |
| `services` | object | — | 服务后端覆盖（`webSearch`/`webFetch`），见[服务覆盖（免 MCP）](#服务覆盖免-mcp) |
| `slashCommands` | array | — | 命令定义列表，见 [Slash 命令](#slash-命令) |
| `mcpServers` | object | — | 工具服务声明，键为 server 名，见下表 |
| `subagents` | array | — | 外部子 Agent 类型声明，见[外部子 Agent（ACP 与 internal）](#外部子-agentacp-与-internal) |
| `interface` | object | — | 展示元数据：`displayName`、`shortDescription`、`longDescription`、`developerName`、`websiteURL` |

### `mcpServers.<name>` 字段

| 字段 | 类型 | 说明 |
|---|---|---|
| `type` | string | `stdio`（默认）/ `sse` / `http` / `streamable-http`。别名 `transport` |
| `command` | string | stdio 命令。必须是 PATH 中的命令，或以 `./` 开头且位于插件根目录内 |
| `args` | string[] | 命令参数 |
| `env` | object | 环境变量（如 API key） |
| `cwd` | string | 工作目录，必须 `./` 开头且不能 `..`/符号链接逃逸插件根目录；缺省为插件根目录 |
| `url` | string | 远程 transport 的 endpoint |
| `headers` | object | 远程 transport 的额外 HTTP 头 |
| `oauth` | object | 远程 OAuth 配置 |
| `timeout_ms` | number | 请求超时 |
| `enabled` | bool | `false` 时不连接 |

stdio 进程会收到注入的环境变量 `KKAGENT_HOME`（数据目录）和 `KKAGENT_PLUGIN_ROOT`
（插件根目录），可用于定位自带脚本与资源。

### 命名规则（写给模型看的名字）

- 暴露工具名：单 server 插件 `mcp__<plugin-id>__<tool>`；多 server 插件
  `mcp__<plugin-id>_<server>__<tool>`。命名空间超 32 字符或撞名时追加稳定短哈希。
- 运行时名称（`/mcp`、启停状态、OAuth 凭据）：`plugin-<plugin-id>:<server-name>`，
  与 `config.toml` 中的 MCP server 永不冲突。

## 提示词：追加与替换

- 只写 `systemPrompt`：文本**追加**到系统提示词尾部，多个插件按 id 排序拼接。适合
  "优先使用我的工具"这类行为引导。
- `systemPrompt` + `"replaceSystemPrompt": true`：**整段替换**内置基础 persona，用于
  发行版定制（改掉 "You are kkagent" 开头的整段基础提示词）。workspace 注入
  （AGENTS.md）、skills 段、其他插件的**追加**段仍会叠加在替换后的 persona 之后。
  多个插件同时声明替换时按 id 字典序取第一个，其余记入日志警告。

验证最终效果：在工程目录运行 `kkagent --dump-system-prompt`。

## 覆盖内置工具

把某个内置工具（如 `Web`）替换为本插件 MCP server 的某个工具：

```json
{
  "name": "kk-web-tavily",
  "toolOverrides": { "Web": "tavily.tavily_search" },
  "mcpServers": {
    "tavily": { "command": "npx", "args": ["-y", "tavily-mcp"] }
  }
}
```

行为要点：

- 值格式 `"<server>.<tool>"`，server 必须是本插件 `mcpServers` 的键；tool 取其最后一个
  `.` 后段（工具名本身可含点）。
- 桥接工具会以**内置工具原名**（`Web`）注册，内置实现完全消失（对模型不可见）。
  子代理 profile 按工具名过滤，替换自动对子代理生效。
- 覆盖失败（策略拒绝、server 未连接、被禁用）**自动回退**内置实现并输出日志诊断，
  工具不会消失。
- **权限继承**：权限链按工具名判定，覆盖后的 `Web` 继承内置 `Web` 的只读自动放行
  待遇；同理覆盖高危工具时其原有权限约束仍按原名生效。普通 `mcp__*` 工具（未被
  override 的）默认 fallback-ask——manual 模式每次询问，可用 `[[permission.rules]]`
  加 allow 规则或切 yolo 模式放行。
- **渐进披露与身份一致**：override 采用「身份继承」语义——替换后的工具在 wire 名、
  渐进披露（Inline/Deferred）、只读判定、审批规则上**与被覆盖的内置工具完全一致**，
  只有描述、参数 schema 和执行逻辑来自替换者。模型和权限系统看到的就是原来的工具。

**哪些工具能覆盖**——完整 21 个内置工具名的三级清单见
[extensions.md 的策略边界表](extensions.md#插件-override)。摘要：

| 级别 | 工具 | 是否需要用户配置 |
|---|---|---|
| 永不可覆盖 | `AskUserQuestion`、`EnterPlanMode`、`ExitPlanMode`、`Goal` | 无论如何都不行 |
| 默认可覆盖 | `Web`、`TaskOutput`、`Skill`、`Cron`、`ReadMediaFile` | 不需要 |
| 高危需 opt-in | `Bash`、`Edit`、`Write`、`Read`、`Grep`、`Glob`、`TodoList`、`Agent`、`AgentSwarm`、`WritePlan`、`SelectTools`、`GenerateImage` | 用户在 `config.toml` 的 `[plugins] extra_overridable_tools` 里显式列出 |

开发提示：如果插件覆盖的是第三级工具，README 里要明确告诉用户需要加哪行配置，否则
override 会静默回退。

## 服务覆盖（免 MCP）

`Web` 这类后端本来就是配置驱动的内置工具——不用 MCP 也能覆盖。manifest 的 `services`
段直接声明服务后端，字段名与 `config.toml` 的 `[services]` 一致（可复制粘贴），启用即
替换用户配置：

```json
{
  "name": "kk-web-brave",
  "version": "1.0.0",
  "description": "Point the built-in Web tool at Brave Search",
  "services": {
    "webSearch": {
      "provider": "brave",
      "base_url": "https://api.search.brave.com/res/v1/web/search",
      "api_key_env": "BRAVE_API_KEY"
    }
  }
}
```

行为要点：

- 覆盖的是**内置 `Web` 工具的后端实现**，不是工具本身——工具名、schema、权限、渐进
  披露全部不变，模型无感知，只换搜索/抓取走的 endpoint。
- 插件声明即**整体替换**用户 `[services.web_search]`/`[services.web_fetch]`（非字段级
  合并）；多插件声明同一服务时按插件 id 字典序取第一个，其余记日志警告。
- `/plugins reload`、enable/disable 后下一 turn 生效，无需重启。
- 不需要任何 MCP server、不拉起进程——相比 `toolOverrides` 走 MCP 的方式，适合
  "只是换个搜索 provider" 这类场景。

provider 取值与 wire 格式要求见 [configuration.md 的 Web 搜索](configuration.md#web-搜索)。

## Slash 命令

```json
"slashCommands": [
  {
    "name": "lookup",
    "description": "Look something up on the web",
    "argumentHint": "<query>",
    "promptTemplate": "Use the Web tool to look up: {{args}}. Summarize the key findings."
  }
]
```

- 用户以 `/plugin:lookup <query>` 触发（补全菜单自动出现）。
- 模板变量：`{{args}}` = 全部参数原文；`{{arg0}}`、`{{arg1}}`… = 按空白切分的第 N 个词。
- 渲染结果作为**普通用户消息**提交给 agent——命令本身不执行任何动作，一切能力来自
  模型 + 工具。
- 旧版纯字符串列表（`"slashCommands": ["foo"]`）仍可解析，但只会出现在补全里，
  执行时提示无模板，新插件应一律用完整定义。

## 外部子 Agent（ACP 与 internal）

通过 `subagents` 字段注册新的 `Agent` 工具子类型（profile）。两种 transport：

- **`acp`** — 外部 agent 进程（如 Cursor CLI 的 `agent acp`），kkagent 以 ACP 客户端
  身份通过 stdio JSON-RPC 驱动；
- **`internal`** — 进程内 kk agent loop：使用 kk 内部模型与工具，可配置工具
  allowlist，并挂载**插件私有的 MCP server**（委派时懒加载，主会话零上下文成本）。
  适合"工具很多但不想常驻主会话"的场景（如接入自己的 wiki）。

外部示例见 `plugins/official/kk-cursor-agent/`，internal 示例见
`plugins/official/kk-wiki-agent/`。

```json
"subagents": [
  {
    "name": "cursor",
    "transport": "acp",
    "description": "Cursor CLI agent driven over ACP; good for codebase-indexed search and edits",
    "promptPrefix": "You are running as a delegated subagent inside kkagent.",
    "autoApprove": true,
    "allowDelegation": false,
    "timeoutSecs": 600,
    "transportConfig": {
      "command": ["agent", "acp"],
      "mode": "agent",
      "skipAuth": true
    },
    "env": {}
  },
  {
    "name": "search",
    "transport": "internal",
    "description": "Wiki research subagent (kk model + Read/Grep + private wiki MCP)",
    "systemPrompt": "Prefer the wiki MCP tools over guessing.",
    "promptPrefix": "You are a wiki research assistant.",
    "model": "fast",
    "tools": ["Read", "Grep", "mcp__kk-wiki-agent_wiki__search"],
    "mcpServers": {
      "wiki": { "command": "npx", "args": ["-y", "@example/wiki-mcp"] }
    }
  }
]
```

> `tools` 是逐字名匹配，MCP 工具必须写完整的 `mcp__<namespace>__<tool>`（namespace 见下面 internal 字段表的 `mcpServers` 行）。上面这个例子的插件 id 是 `kk-wiki-agent`，所以命名空间是 `kk-wiki-agent_wiki`。

### 通用字段（两种 transport 共用）

| 字段 | 类型 | 说明 |
|---|---|---|
| `name` | string | ✅ 类型名，注册为限定名 `<plugin-id>.<name>`（如 `kk-wiki-agent.search`） |
| `transport` | string | ✅ `"acp"` 或 `"internal"` |
| `description` | string | 一句话能力描述，展示在 Agent 工具的 profile 说明里 |
| `promptPrefix` | string | 追加在委派 prompt 前的固定说明 |
| `allowDelegation` | bool | 默认 `false`：该类型不能再委派 kkagent 内建子 agent（防递归失控） |

### `acp` 专有字段

| 字段 | 类型 | 说明 |
|---|---|---|
| `autoApprove` | bool | 默认 `true`：自动批准外部 agent 的工具权限请求（`session/request_permission`）；`false` 时一律拒绝 |
| `timeoutSecs` | number | 单个 ACP 请求超时，默认 300 |
| `env` | object | 注入外部进程的环境变量（如 `CURSOR_API_KEY`） |
| `transportConfig.command` | string[] | 启动命令，默认 `["agent", "acp"]`（Cursor CLI）；换成任意 ACP agent 即可接入其它后端 |
| `transportConfig.cwd` | string | 外部进程工作目录；缺省为委派时的会话工作目录 |
| `transportConfig.mode` | string | ACP 会话模式（Cursor CLI：`agent` / `plan` / `ask`） |
| `transportConfig.skipAuth` | bool | 跳过 ACP `authenticate` 步骤（凭据已由环境注入时使用） |

### `internal` 专有字段

| 字段 | 类型 | 说明 |
|---|---|---|
| `systemPrompt` | string | 子 agent 人设，追加在工作区指令与通用子 agent 框架之后 |
| `model` | string | **声明即绑定的模型别名**：`"quality"` / `"balance"` / `"fast"` / `"current"`（大小写不敏感）。有效绑定时覆盖调用方在 Agent 工具里传的 `model` token；原始模型 id 与 v1 旧写法（`default` / `secondary`，启动迁移会自动改写清单）不被接受，加载时记录诊断并忽略。`quality` 展开为顶层 `quality_model`（未配置回退 `default_model`），`balance` 展开为顶层 `balance_model`（未配置回退 `default_model`），`current` 按父会话模型展开，`fast` 依次回退 `fast_model` → `balance_model` → `default_model` |
| `tools` | string[] | **allowlist**：只保留列出的工具（core 工具、Web、私有 MCP 工具都参与过滤）；缺省 = 继承默认子 agent 工具集 |
| `mcpServers` | object | 插件私有的 MCP server，**委派时懒加载**。server 运行时名 `plugin-<plugin-id>:<server>`，工具命名空间压缩为 `<plugin_id>_<server>`（如 `wiki_search`）。**注意 wire 名仍然是 `mcp__<namespace>__<tool>`**（如 `mcp__kk-wiki-agent_wiki__search`）——`wiki_search` 只是命名空间，不是工具名。`tools` allowlist 走 `retain_names` 的字面名精确匹配，所以列 MCP 工具时必须写完整的 `mcp__…` 名；写裸短名会把该工具过滤掉。`<namespace>` 里 plugin-id 取 `<plugin>.<type>` 的前半段（`kk-wiki-agent.search` → `kk-wiki-agent`） |

行为要点：

- 委派方式与内建 profile 完全一致：模型调用 `Agent`，传
  `subagent_type: "<plugin-id>.<name>"`；同步 / `run_in_background` + `TaskOutput`
  轮询 / 取消都由现有 SubagentManager 状态机承载。
- 两种 transport 的事件镜像一致：父 TUI 显示 Spawned → 流式输出 + 工具活动行 →
  Completed 摘要（400 字）。
- internal 型的模型支持**声明期绑定**：清单里写 `model: "fast"` 这类别名即固定该
  子 agent 的模型，覆盖调用时的 `model` token；未绑定时走标准子 agent 模型解析
  （`model` 传符号 token `quality`/`balance`/`fast`/`current`、
  `[subagent.default_models]`、全局 `balance_model`、`default_model` 依次兜底）。
  别名以外（含原始模型 id 与已下线的 v1 写法 `default`/`secondary`）一律拒绝并
  记入诊断日志。
- **嵌套委派**：`allowDelegation: true` 的 internal 型可以通过 Agent 工具再委派
  其它 profile（内建与插件类型均可）；嵌套深度沿用全局 `[subagent] max_depth`
  预算，超限的孙代请求会被拒绝并计入 TaskOutput。默认 `false` 时委派工具以空白
  名单注册，模型调用得到明确拒绝。
- 插件类型对内建 profile **完全不可见**：内建 `explore` / `coder` / `general` 注册 `Agent` 工具时传入的外部 profile 是空表（`Vec::new()`），所以它们的 `subagent_type` 枚举里没有 `<plugin>.<name>`。只有**根会话**能看到并委派插件类型；内建 profile 只能委派内建 profile（`explore` 不能委派，`coder` 只能 `coder`/`explore`，`general` 不限）。插件声明的 `internal` 型如果自己 `allowDelegation: true`，可以通过注入的 host launcher 再委派其它插件类型。
- 多个插件声明同名限定名时先注册者生效，冲突写入诊断日志。
- `acp` 型的 agent 需自行完成认证（`agent login` 或环境变量注入凭据），kkagent 不代管。

### 作为会话后端使用（`/model`）

`transport: "acp"` 的子 Agent 除了被 `Agent` 工具委派，还会**自动**出现在 `/model`
里，别名为 `acp:<plugin-id>.<name>`（如官方插件的 `acp:kk-cursor-agent.cursor`）。
只有已启用的插件才会列出，不需要改 `config.toml`；`[models]` 里不允许使用以
`acp:` 开头的别名。

选中后，该会话的**每一轮**都交给外部 agent 执行，kkagent 的前端（TUI、HTTP、ACP
桥）负责展示和交互：

- 文本、思考、工具卡片（工具名为 `<agent>/<kind>`，如 `cursor/edit`）与 Todo 面板
  照常显示；
- 外部 agent 的 `session/request_permission`、`cursor/ask_question`、
  `cursor/create_plan` 会转给用户：权限按会话权限模式处理（`manual` 弹审批，
  `yolo` 只对敏感命令/文件询问，`auto` 自动放行），提问逐个弹出，计划以
  「执行 / 修改意见 / 拒绝」评审卡呈现；
- Plan 模式与 ACP 会话模式同步（kkagent `plan` ↔ ACP `plan`，否则 `agent`），每轮
  发送前对齐；
- 切回普通模型随时可用，原有的子 Agent 用法不受影响。

与子 Agent 委派相比，作为会话后端时：

| | 子 Agent（`Agent` 工具） | 会话后端（`/model`） |
|---|---|---|
| 权限 | `autoApprove` 决定 | **忽略** `autoApprove`，按会话权限模式 |
| `promptPrefix` | 追加在委派 prompt 前 | **忽略** |
| `timeoutSecs` | 单个请求总超时 | 空闲超时（等待用户交互期间不计时），缺省 600 秒 |
| 进程 | 每次委派一个 | 每个（会话, agent）一个；空闲 30 分钟回收，崩溃后下一轮自动重启 |

注意事项：

- 外部 agent 是否发出权限请求由它自己的审批设置决定。Cursor CLI 在
  `~/.cursor/cli-config.json` 中 `approvalMode` 为 `unrestricted` 时不会发
  `session/request_permission`，kkagent 看不到也拦不住；需要逐项确认请改为
  `allowlist`。
- kkagent 的内建工具、MCP、skills、沙箱、自动压缩、`/goal` 与 token
  用量统计都不作用于外部 agent（它自己管理工具与上下文）；`/compact` 只压缩
  kkagent 侧的转录。图片附件不会转发，前言里以占位符代替。
- ACP 没有「运行中插话」原语：运行中的 Ctrl-S / `session.steer` 会排队，等本轮
  结束后作为下一轮发送，不会打断正在执行的工具；要立即改方向请 Esc 中断后重发。
- 回合进行中切换模型，下一轮才生效。

**模型与思考等级**：外部 agent 用什么模型由它自己决定（Cursor CLI 的
`~/.cursor/cli-config.json` 或其 `/model`；Codex 的 `~/.codex/config.toml`），kkagent
不会替它换模型，也没有对应的配置层。kkagent 做两件事：

- **汇报**：每个 ACP 回合开始时，kkagent 读出 agent 在 `session/new` 里报告的当前模型和
  思考等级，以 `acp_agent_state` 事件（见 [server-api.md](server-api.md#acp-外部-agent-模型)）
  发给前端，TUI 的 footer 据此显示 `claude-sonnet-5-5  high`。
- **设置思考等级**：别名可以带等级后缀 `acp:<plugin-id>.<name>#<等级>`（如
  `acp:kk-cursor-agent.cursor#max`；等级只能由字母、数字和 `-` `_` `.` 组成，最长 32
  字符）。TUI 的 `/effort` 与 `/model cursor#max` 就是改这个后缀，它随会话保存，
  每个回合发给 agent 之前，kkagent 把它通过 `session/set_config_option` 设给 agent
  的「思考等级」选项（`category: "thought_level"`；选项 id 因模型而异，kkagent 按
  category 找，不依赖 id）。没有后缀就不动 agent 的设置。

  为了让 Cursor CLI 把思考等级作为独立选项提供（而不是把「模型 + 等级」拼成固定的
  变体 id），kkagent 在 ACP `initialize` 里声明
  `clientCapabilities._meta.parameterizedModelPicker = true`；只有会话后端这样声明，
  子 Agent 委派不变。

  请求的等级 agent 没有时，kkagent 取最接近的一档（顺序 `none` < `minimal` < `low` <
  `medium` < `high` < `xhigh` < `max` < `ultra`，距离相同取较低的一档）并在聊天里说明；
  agent 不提供思考等级选项（例如实测 `codex-acp` 对 `~/.codex/config.toml` 里自定义的
  模型）、或拒绝了设置时，同样只提示一次，回合照常进行。agent 重启或会话重建后，等级
  回到 agent 自己的默认，下一回合开始前再设一次。

  注意副作用：Cursor CLI 把模型与思考等级保存在 `~/.cursor/cli-config.json`（全局），
  `session/set_config_option` 会改写它，所以在 kkagent 里调整等级也会改变之后直接
  运行 Cursor CLI 时该模型的默认等级。

**会话可移植**：每个 ACP 回合在转录里只留三条消息——用户消息、助手最终文本，以及
一条 harness-only 的活动摘要（`[acp-activity agent=<id> name=<name>]`，逐行列出
工具类别、标题、状态与路径，不含工具输入输出和 diff）。不写 `ToolUse` 块，所以
任何模型都能接管同一个会话（它看得到问答和活动摘要，文件的真实状态让它自己用
Read / `git diff` 查）；切回外部 agent 时，kkagent 把它没见过的消息压成有界前言带过去；
`/undo`、`/edit`、`/compact` 等改写历史的操作之后会重建外部 agent 的会话。
`/export-md`、`/copy` 与 HTTP 导出照常可用。

`/undo`、`/edit` 与 `session.restore` 只回退对话：外部 agent 改动的文件不在 kkagent
的快照里，不会恢复，TUI 会在回退时给出警告，请自行用 git 处理。

## 本地测试与调试

1. **安装**：`/plugins install /absolute/path/to/plugin-dir`（也接受 ZIP / `file://` /
   GitHub URL）。开发期最方便的是**不放** marketplace 直接装本地目录。
2. **重载**：改完 manifest 或脚本后 `/plugins reload`——重新扫描 manifest、重启 MCP
   连接，后续 turn 生效（无需重启 kkagent）。
3. **排查工具**：
   - `/mcp`：server 连接状态、暴露的工具列表；
   - `/plugins info <id>`：manifest 解析结果、diagnostics、override 状态；
   - `kkagent --dump-system-prompt`：确认提示词追加/替换生效；
   - 日志（见 [operations.md](operations.md)）：override 被跳过时会输出
     `plugin tool override skipped` 与原因。
4. **常见问题**：

| 现象 | 原因 |
|---|---|
| 工具没出现 | stdio 命令不在 PATH；`command` 用了插件外路径；server 连接失败（看 `/mcp`） |
| override 没生效 | 目标在永不可覆盖清单；高危工具未 opt-in；源 server 未连接（日志有 skipped 诊断） |
| `services` 覆盖没生效 | 被字典序更小的插件抢先；插件被禁用；`/plugins reload` 后需下一 turn |
| 提示词没替换 | `replaceSystemPrompt` 忘写；`systemPrompt` 为空；被字典序更小的插件抢先 |
| slash 命令执行提示 unknown | 用了旧版纯名字形式（无模板）；插件被禁用 |
| MCP 名字带哈希后缀 | 命名空间超 32 字符或与其他插件撞名，属正常消歧 |

## 打包与发布

插件通过 marketplace 分发：

1. 打包插件目录为 ZIP（根或一级子目录含 `kk.plugin.json`）；
2. 在 marketplace JSON 中登记条目：

```json
{
  "id": "kk-web-tavily",
  "type": "plugin",
  "tier": "curated",
  "displayName": "Web via Tavily",
  "version": "1.0.0",
  "description": "Replace built-in Web with Tavily search",
  "keywords": ["web", "search"],
  "source": "./kk-web-tavily"
}
```

   本地 marketplace 的 `source` 支持相对目录/ZIP/绝对路径/`file://`；远程 marketplace
   的相对 source 应指向 ZIP，也支持任意 HTTP(S) ZIP 与 GitHub / GitBucket 等兼容 forge
   的仓库 URL（含 `tree/<ref>`、`tree/<ref>/<subdir>`、release tag、commit）。
3. 用户侧：`/plugins marketplace <source>` 添加后安装，或直接
   `/plugins install <github-url>`。

限制：ZIP ≤ 64 MiB、解压后 ≤ 256 MiB / 10000 个文件、拒绝路径逃逸与符号链接。
安装/更新会执行你声明的本机程序——**只安装可信来源**，发布方也应提供可校验的来源。

## 完整示例解剖

两个官方示例分别演示两条覆盖路径：

- [`plugins/official/kk-web-brave`](../plugins/official/kk-web-brave/kk.plugin.json)——
  **免 MCP 的 services 覆盖**：仅 `services.webSearch` 一段，把内置 `Web` 的搜索后端
  指到 Brave，无进程、无工具替换。
- [`plugins/official/kk-web-override`](../plugins/official/kk-web-override/kk.plugin.json)——
  **MCP 工具 override + 全部四种能力**，逐段解释如下：

```json
{
  "name": "kk-web-override",
  "version": "1.0.0",
  "description": "Example override plugin: replaces the built-in Web tool ...",
  "systemPrompt": "When answering questions that need up-to-date information, use the overridden Web tool ...",
  "toolOverrides": { "Web": "web.everything_search" },
  "slashCommands": [
    {
      "name": "lookup",
      "description": "Look something up on the web",
      "argumentHint": "<query>",
      "promptTemplate": "Use the Web tool to look up: {{args}}. Summarize the key findings."
    }
  ],
  "mcpServers": {
    "web": { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-everything"] }
  }
}
```

- `systemPrompt`（无 `replaceSystemPrompt`）→ 追加行为引导；
- `toolOverrides` 把 `Web` 绑到本插件 `web` server 的 `everything_search` 工具
  （`Web` 属默认可覆盖清单，用户无需改配置）；
- `slashCommands` 定义 `/plugin:lookup`；
- `mcpServers.web` 用 npx 拉起社区 server——零自带代码。

安装后用 `/plugins info kk-web-override` 可看到 Tool overrides 与 System prompt 状态。

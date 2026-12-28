# CLI 与 TUI

不带子命令时启动 TUI；配合 `--prompt` 时执行一轮非交互任务。

## 全局参数

| 参数 | 说明 |
|---|---|
| `--config <path>` | 指定 TOML 配置。 |
| `-y, --yolo` | 以 `yolo` 权限模式开始，与 `--auto` 冲突。 |
| `--auto` | 以 `auto` 权限模式开始。 |
| `--plan` | 以 Plan 模式开始。 |
| `-p, --prompt <text>` | 执行任务并把最终文本写到 stdout。 |
| `--output-format <text\|json\|stream-json>` | `-p` 模式的输出格式（需配合 `-p`）。 |
| `--input-format <text\|stream-json>` | `-p` 模式的输入格式；`stream-json` 从 stdin 读 NDJSON（需配合 `-p`）。 |
| `--max-turns <n>` | headless 单轮的最大 Agent 步数，超限以退出码 3 结束（需配合 `-p`）。 |
| `-r, --resume [<id-or-prefix>]` | 恢复已有会话；不带 id 时打开会话选择器。 |
| `--continue` | 继续最近的会话（需配合 `-p`）。 |
| `--connect <endpoint>` | 连接独立 Server，仅用于 TUI 或 prompt 模式。 |
| `--no-alt-screen` | 保留终端主屏（原生 scrollback），跳过备用屏。 |
| `--dump-system-prompt` | 按当前工作区合成系统提示词，并在末尾追加已注册的工具清单（名称 + 描述 + 是否 deferred），打印到 stdout 后退出；不请求模型，不落盘会话。不能与子命令或 `--prompt` 组合。 |
| `--disable-sandbox` | 仅在当前进程完全关闭 Bash OS 沙箱和资源限制，不修改配置；仅建议用于受控容器或 VM。 |

## 子命令

```bash
kkagent server [--listen <path>] [--http <addr>] [--http-token <token>] \
  [--allow-terminal-api] [--allow-fs-write-api] \
  [--http-rate-limit <requests-per-minute>] [--http-audit-log <path>]
kkagent server stop|status [--json]
kkagent acp [--role <name>] [--no-project-instructions] [--no-hooks] [--no-plugins] \
  [--storage sqlite|host]
kkagent bridge --stdio [--listen <endpoint>]
kkagent ssh <host> [path] [-P <port>]
kkagent mcp serve [--http [<addr>]] [--http-token <token>] \
  [--tunnel <tunnel_id>] [--tunnel-client <path>] [--daemon] [--progress-wait-ms <ms>]
kkagent mcp stop|status
kkagent auth login [--oauth-host <url>] [--base-url <url>]
kkagent auth logout
kkagent auth status
kkagent init [--preset safe|default|full-auto] [--provider <name>] [--model <id>] \
  [--base-url <url>] [--force] [--non-interactive]
kkagent config show
kkagent config get <dotted-key>
kkagent config set <dotted-key> <toml-value>
kkagent config preset <safe|default|full-auto>
kkagent config migrate [--apply]
kkagent config repair [--apply]
kkagent doctor [--json] [--live] [--bundle]
kkagent migrate --from <legacy-root> [--apply] [--json]
kkagent completions <bash|zsh|fish|powershell>
kkagent export-session <session-id> [--output <dir>] [--json]
```

`server` 运行独立服务（`stop` 在有 active turn 时拒绝执行，`status --json` 给出 `alive`/`active_turns`/`client_count`/`uptime_secs`/`pid`）；`acp` 在 stdin/stdout 上运行 ACP NDJSON 桥；`bridge` 把 stdin/stdout 上的 NDJSON 帧转给本地 Server 的 endpoint（`kk ssh` 的远端侧用到）；`ssh` 打开远端工作区（配置见[配置参考](configuration.md)的「远程工作区（`[remote]` / `[servers.NAME]`）」一节）；`mcp serve` 把 kkagent 暴露为 MCP Server（默认 stdio，`--http` 走 Streamable HTTP，`--daemon` 后台运行并配合 `mcp stop` / `mcp status` 管理；`--tunnel <id>` 隐含 HTTP 并拉起 OpenAI `tunnel-client`，详见[扩展文档 · Secure MCP Tunnel](extensions.md#openai-secure-mcp-tunnel接入-chatgpt)）；`auth` 管理 Kimi 托管凭据。`init` 创建最小配置且默认不覆盖已有文件（`--force` 覆盖，`--non-interactive` 下缺必填项直接报错）；`config show/get` 会隐藏密钥，`config set` 写入前会对完整配置重新校验，`config migrate [--apply]` 预览并应用 schema 迁移（默认 dry-run，`--apply` 才写入），`config repair` 检查并修复（`--apply`）transcript DB 完整性；`doctor` 检查配置、凭据、工作区、持久化目录、常用工具与系统隔离，`--live` 才会访问模型服务，`--bundle` 打印不含密钥/transcript 的支持包清单；`migrate` 把旧 `~/.kimi` 的会话导入 transcript DB（默认 dry-run，`--apply` 才写入）；`export-session` 导出自包含的诊断包目录（默认在 `~/.kkagent/exports/` 下）。发现阻断问题时 `doctor` 返回非零退出码。

## 非交互模式

```bash
kkagent --config ~/.kkagent/config.toml -p "只输出当前目录名"
answer=$(kkagent -p "总结 README" 2>kkagent.err)
```

最终回答写到 stdout，诊断日志写到 stderr。有写入需求时按风险显式选择 `-y`；无人值守脚本不应默认使用 `--auto`。

`-p` 的退出码（`kkagent/src/headless.rs` 的 `exit_codes`）：

| 退出码 | 含义 |
|---:|---|
| `0` | 本轮完成，没有错误，也没有被拒绝的审批。 |
| `1` | Provider / Agent 错误，或事件流提前关闭。 |
| `2` | `--input-format stream-json` 的输入行格式错误。 |
| `3` | 达到 `--max-turns` 的轮数上限。 |
| `4` | 至少有一次工具审批被拒绝。 |

### 结构化输出（`--output-format`）

- `text`（默认）：只把最终文本写到 stdout，会话提示写到 stderr。
- `json`：整轮结束后一次性打印一个 pretty 的 `result` 对象，带 `type`、`subtype`（`success` / `max_turns` / `permission_denied` / `error` / `usage_error`）、`exit_code`、`session_id`、`resumed`、`duration_ms`、`rounds`、`turns`、`usage`、`message`、`denied_approvals`、`tool_calls`（每项含 `tool_call_id` / `tool_name` / `input` / `output` / `is_error`）与 `error`。
- `stream-json`：逐行 NDJSON，`result` 之外的中间事件按出现顺序流出：`session`、`system`、`turn_start`、`message`（flush 后的助手正文）、`tool_call`、`tool_result`、`usage`、`llm_retry`、`approval_requested`、`approval_result`、`question_asked`、`question_result`、`turn_end`、`error`。最后一行永远是 `result`（形状同上，但不含 `tool_calls`）。

`usage` 用的是 `cache_creation_input_tokens` / `cache_read_input_tokens` 两个长名（与事件一致，和 session JSON 的短名不同，见 [Server API](server-api.md#会话与事件字段)）。

### 结构化输入（`--input-format stream-json`）

从 stdin 读 NDJSON，每行一个对象，按 `type` 分派（`snake_case`）：

| `type` | 载荷 | 作用 |
|---|---|---|
| `user` | `{text}` | 开始新一轮用户输入；本轮正在跑时等同于 steer。 |
| `steer` | `{text}` | `user` 的别名，引导运行中的 turn。 |
| `interrupt` | — | 中断当前 turn。 |
| `quit` | — | 当前轮结束后退出（没有运行中的轮则立即退出）。 |
| `approval` | `{decision: "approve"\|"reject", scope?, feedback?}` | 回答待决的审批请求。 |
| `question` | `{selected_option_ids?, free_text?}` | 回答待决的提问。 |
| `question_cancel` | — | 取消待决的提问。 |

给定状态机配 `--output-format stream-json` 就是一套完整的无人值守协议：读 `approval_requested` / `question_asked`，写回 `approval` / `question`，直到 `result` 或 `quit`。

**没开 `--input-format stream-json` 时的交互行为**（`text` / `json` 输出都是这样）——没有人能回答，所以一律按最保守的方向自动处理：审批请求**当场拒绝**（计入 `denied_approvals`，最终退出码 `4`、`subtype: "permission_denied"`），提问**当场取消**。因此想让 `-p` 跑通需要写盘或执行命令的任务，要么加 `-y` / `--auto`，要么走 `--input-format stream-json` 显式审批；否则任务会静默走不通。

当模型未显式设置 `experimental_retry_partial_stream_errors` 时，`-p` 会在流式响应已有部分内容后遇到断连时继续按 `max_attempts_per_step` 重试；可在模型配置中设为 `false` 关闭。

## 调试系统提示词

```bash
kkagent --dump-system-prompt
kkagent --config ~/.kkagent/config.toml --dump-system-prompt > system-prompt.txt
```

按当前目录合成完整的系统提示词并打印后退出：包括基础指令、Workspace 段、`AGENTS.md` / `.kkagent/AGENTS.md` 项目指令、Skill 目录段和插件追加段。合成走真实 Session 相同的代码路径，可用于确认项目指令或 Skill 是否注入；不请求模型，不创建、不落盘会话。不能与子命令或 `--prompt` 组合。

排障时可用 `kkagent --disable-sandbox` 临时覆盖 `[sandbox].mode`。该参数不写回配置，也不能与 `--connect` 同时使用；连接独立 Server 时必须在 Server 启动参数或 Server 配置中决定沙箱模式。

Footer 第二行在 `context` 左侧显示当前有效沙箱模式：绿色 `● sandbox:workspace` 表示工作区文件系统隔离，黄色 `● sandbox:process` 表示仅有进程/资源限制，红色 `● sandbox:off` 表示沙箱及资源限制均已关闭。配置为 `auto` 时显示当前平台解析后的实际模式。

Footer 第一行的模型槽位跟随当前视图：切进子 agent 视图（`/agents` 选中后 `Enter`，或点击 footer 的 `agents 当前运行数/总数` 聚合入口再选）时显示该子 agent 实际运行的模型（内建/internal 型为解析后的别名，ACP 插件型为外部 agent 名字），`Esc` 返回主会话后恢复主会话模型。

## TUI 快捷键

| 按键 | 作用 |
|---|---|
| `Enter` | 发送输入；当前 turn 运行中时排队到下一 turn。 |
| 运行中 `Ctrl+S` | 注入 steer，引导模型在下一个模型步骤响应；已有 next-turn 队列时会按队列顺序与当前草稿一并注入。如果此刻有前台 `Bash` 命令在跑，命令会在约 1.5 秒宽限期后被转入后台（成为带 `<task-notification>` 的普通后台任务），turn 立刻继续处理你的输入，不必等命令自己结束。steer 不杀进程；要停掉命令请用 `Esc`（本轮中断并杀掉前台命令）或 `/tasks`（列表里按 `x` 停止；模型侧对应 `TaskOutput{action:"stop"}`）。 |
| `Shift+Enter` | 插入换行；不再用于 steer，避免不同终端无法区分它和普通 Enter。 |
| `Ctrl+J` | 插入换行（有 goal 时同时是 judge 面板开关，见下）。 |
| `Esc` | 先关闭当前菜单/浮层；无浮层且 turn 运行中时中断生成（留在 TUI）：只中断本轮，不会杀掉已经在跑的后台 Bash 任务（dev server、watcher 等，要停请用 `/tasks` 或让模型调用 `TaskOutput{action:"stop"}`）；已排队的下一轮消息会暂停发送（队列标题显示 paused），按空输入 `Enter` 继续发送，或直接输入新消息。普通工具审批弹窗里 `Esc` 等同于「中断本轮」（要只拒绝这一次工具调用、让模型继续，请选 reject 选项）；Plan 评审弹窗里 `Esc` 仍只折叠弹窗。空闲下连按两次可选择历史提示分叉编辑。 |
| `Ctrl+B` | 后台化：退出 TUI，standalone server 与进行中的 turn 继续跑；再次 `kk` 自动 resume。有菜单/浮层时只关闭浮层；Plan 模式或 in-process 模式下忽略。 |
| `Ctrl+C` | 输入非空时清空输入。空输入时第一次请求确认退出；第二次：无 turn 则退出并保留 server；有 turn 时弹窗可选 Terminate / Background / Cancel。不会在第一次按键时中断 turn。 |
| 空输入时 `Ctrl+D` | 关闭当前会话标签，或在无可关标签时确认退出。 |
| `Shift+Tab` | 切换 Plan 模式。写入计划后滚动锁定在完整计划内；`ExitPlanMode` 后底部可选「执行 / 修改意见 / 拒绝」。 |
| 空输入时输入 `!` | Shell 输入模式。 |
| `Ctrl+O` | 全局切换展开/收起模式：展开所有折叠组、已完成的 thinking，以及最近 5 个 turn 的工具输出；点击折叠组头、thinking 摘要行或工具提示行只切换那一层，且该项不再跟随全局模式。 |
| `PgUp` / `PgDn` | 滚动对话记录（Plan 聚焦时仅滚动计划全文）。 |
| 鼠标滚轮 | 滚动对话；贴底时快速连滑一次会跳到本轮提问起点。Plan 模式下有计划时，滚动只限于全篇计划。 |
| 鼠标点选拖拽 | 点击后暂时放开鼠标捕获以便选中复制；任意按键后恢复滚轮滚动。 |
| `↑` / `↓` | 输入历史（多行编辑时先在输入框内移动）。 |
| `Ctrl+P` / `Ctrl+N` | 输入历史。 |
| 大段粘贴 | 超过约 1000 字符或 15 行时折叠为 `[Pasted text #n]` 概览，发送时自动展开。 |
| `Ctrl+F` | 打开对话记录检索（`/` 内的 find 面板）。 |
| `Ctrl+G` | 显示/隐藏 BTW 侧边问答（不触碰待审批的弹窗）。 |

上表里带修饰键、且只做一件事的快捷键可以用 `[ui.keybindings]` 改键（见[配置](configuration.md)的 TUI 一节）：`动作 = "和弦"`，必须带修饰键（`shift-tab` 是弹窗的返回导航，只能写回 `plan_toggle` 自己），`interrupt` / `submit` / `escape` 是保留项不可改；被迁移走的默认键位会失效，不会留下两个键都触发同一动作。`/reload` 会重建这张表，不用重启 TUI。

能改的只有这 23 个动作：`submit` `interrupt` `escape` `steer` `plan_toggle` `previous_session` `next_session` `search` `btw` `fold` `judge` `background_detach` `close_session` `kill_line` `kill_word` `yank` `undo` `redo` `clear_line` `word_left` `word_right` `page_up` `page_down`。**上表里其余按键改不了**：`Ctrl+P` / `Ctrl+N`（输入历史）、鼠标滚轮与拖拽都不在 `ACTIONS` 里；`Shift+Enter` / `Ctrl+J`、`↑`/`↓`、`Tab`、`Home`/`End` 这类一个键两种行为的也不在——「动作 → 和弦」的一对一模型表达不了它们，写进 `[ui.keybindings]` 会被校验拒绝并给出告警。改 `close_session`（默认 `Ctrl+D`）只是挪走那个和弦，它依旧只在输入框为空时才生效。

**折叠显示（多级）**：对话记录里「可折叠的内容」——已完成的 thinking、工具调用、回合工具历史概览——只要彼此相邻（中间没有助手正文），就会自动折叠到同一个**折叠组**里，一个组只占一行；组可以跨相邻的助手消息。不同层级各自独立展开：

```text
默认（折叠组，一行）：
• ▸ 3 thoughts · 8 tools · 45s — Read×3 Edit×2 Bash×3  ctrl+o / click to expand

点击组头后（成员缩进一级，各自仍是一行摘要）：
• ▾ 3 thoughts · 8 tools · 45s  ctrl+o / click to collapse
  • ▸ thinking · 12s · 13 lines — Reading the failing test › Planning the fix
  • … 8 tool calls, took 45s, used 3.2k tokens (ctrl+o to expand)

再展开工具概览 → 每个工具一行；再展开某个工具 → 完整输出：
  • … 8 tool calls, took 45s, used 3.2k tokens (ctrl+o to collapse)
    ✓ Read
    … (24 more lines, ctrl+o to expand)
```

对话记录每行的行首标记是 `•`（U+2022），不是 `●`（U+25CF）：后者在多数等宽字体里是个又黑又重的实心圆，一列排下来很扎眼。footer 的沙箱指示灯（`● sandbox:workspace`）、Todo 的进行中标记以及 `/plugins`、`/mcp` 里的开关标记仍用实心圆，因为它们是状态灯、要和 `○` 区分，不是行首项目符号。

- **一级（组头）**：依次显示 thinking 次数、工具次数、耗时，以及用了哪些工具（`Read×3` 表示调用 3 次，没有工具时显示 thinking 标题）。点击组头展开，成员缩进显示在下面。
- **成员**：thinking 摘要行显示耗时、非空行数和标题（优先取 `**标题**` / `# 标题` 行并用 `›` 连接，没有标题取第一行；从磁盘恢复的历史没有耗时），点击展开完整思考；工具历史概览展开后每个工具占一行，点击每个工具可再看完整输出。只有一个可折叠项、或被正文隔开的内容不会成组，保持原样。
- **自动折叠时机**：模型思考流式输出时仍在底部实时滚动显示；正在增长的组（回合进行中且还没被助手正文截断）默认展开，保持工具实时可见；一旦正文开始输出或回合结束，组自动折叠成一行。终端较窄时优先保留统计和标题，展开提示按需省略。
- **操作**：`Ctrl+O` 全局展开/收起全部层级；点击只切换被点的那一层，之后该项不再跟随全局 `Ctrl+O`。

## 斜杠命令

- 会话：`/new`（别名 `/clear`）、`/sessions`（别名 `/resume`）、`/compact`、`/undo`、`/timeline`（`/tl`）、`/edit`（`/rerun`）、`/title`、`/status`、`/usage`、`/context`、`/changes`。
- 模式：`/permission`、`/yolo`、`/auto`、`/plan`、`/model`、`/effort`（`/thinking`）、`/provider`。
- `/plan`：无参数切换 Plan 模式（也保留已有计划供之后执行）；`/plan clear` 退出 Plan 模式并让 Server 删除已保存的计划文件（`session.set_plan_mode{clear_plan:true}`，同时清 `planId`/`pendingPlanReview` 与旧的 `<workspace>/.kkagent/plans/` 副本），所以重连或切换会话后计划不会复活。RPC 失败时本地计划不丢。
- `/effort [off|on|none|minimal|low|medium|high|xhigh|max]`：查看或设置思考强度。带参数直接生效（`on` 等价 `high`）；无参数打开选择器，优先展示当前模型 `support_efforts` 声明的等级。写的是**当前会话**的覆盖值（`session.set_thinking`，随会话保存），优先级最高：会话覆盖 > 模型级 `default_effort` > 全局 `[thinking].effort`，见[配置](configuration.md#thinking)。`/effort off` 让该会话这轮不请求 thinking。会话运行在外部 ACP agent 上时，`/effort` 改的是外部 agent 的思考等级，见[ACP 外部 agent 会话](#acp-外部-agent-会话)。
- **思考强度指示**：等级只显示在 footer（直接是等级本身，如 `max`），思考流式输出时底部实时行只显示 `• ⠋ thinking`（不重复等级）。等级是**服务端**按会话解析出的当前生效等级（会话覆盖 > 模型 `default_effort` > 全局 `[thinking].effort`），随 `session.set_thinking`、`/model`、`/reload` 更新，TUI 不自行推导——这样指示器不会和实际发出的请求不一致。`/effort off` 时 footer 不显示等级。
- 扩展：`/mcp`、`/skills`、`/plugins`（多级弹窗管理已安装插件、marketplace 与安装来源）、`/plugins marketplace [source]`、`/plugins install <id-or-source>`、`/plugins update|enable|disable|remove|info <id>`、`/plugins reload`、`/tasks`（`/task`）、`/ps`、`/cron`（浏览/删除定时任务；也支持 `/cron list`、`/cron delete <id>`）、`/agents`（`/agent`，子 agent 状态与活动日志；正文不再灌入子 agent 输出）、`/goal`、`/swarm`、`/web`、`/prompts`、`/experimental-flags`（`/flags`）。
- `/goal <objective>`：创建目标；`/goal status|pause|resume|cancel` 管理状态；`/goal budget <turns|tokens|milliseconds|seconds|minutes|hours> <正整数|off>` 调整或清除单项硬预算。
- 工具：`/init`、`/config`、`/auth`、`/doctor`（运行 Server 侧诊断）、`/reload`（同步热重载 TUI + server 配置，含新增模型；MCP/hooks 仍可能需重启）、`/add-dir`、`/btw`、`/fork`、`/search`、`/copy`、`/export`（把诊断包打成 zip，默认在系统临时目录）、`/export-md`（导出 Markdown）。
- `/btw <question>`：打开全屏 BTW 侧问（不写入主会话）。BTW 不再常驻 footer，只有回答还在后台流式生成时，第一行（`git:<branch>` 所在行）才显示 `btw:answering (ctrl+g)`；空闲的 BTW 用 `Ctrl+G` 呼出，不作为 session 标签。`Ctrl+G` 隐藏或再次呼出 BTW，回答会在后台继续；再次执行带问题的 `/btw` 会删除旧 BTW，并从命令执行时的当前主 session 创建新的上下文快照。BTW 与主窗口共用 Markdown 和 thinking 折叠样式；空输入时按 `Ctrl+D` 可取消并彻底删除 BTW。
- `/fork [title]`：派生当前会话副本，仍停留在原会话；仅当存在 fork 族时，footer context 栏显示可切换会话，空输入下 `Tab` / `←` / `→` 循环切换。
- `/undo [轮数]`：无参数时打开历史提示选择器（分叉编辑，不破坏性回滚）；带正整数执行 `N` 轮破坏性撤销。`/edit` 把上一条用户输入载回输入框重发（`/edit fork` 提示先 `/fork` 再继续）。
- **上下文指示**：footer 右侧显示 `context: 12% (60k/500k)`（窄屏 `ctx:12% 60k/500k`）。分母是该会话模型的窗口，由服务端上报（`sessions.create` / `session.resume` 的 `context_window`、`usage_update`、`session.set_model` 回复），服务端没报时回退到本地配置里该模型的 `max_context_size`，都没有才显示 `context: —`。分子只来自 provider 的 usage：新会话、`/compact`、`/undo` 之后没有测量值就显示 `0/500k`（TUI 不估算 token）。`/model` 换模型会立刻换成分母为新模型的窗口。
- `/sessions`：仅列出当前 workspace 中有内容的会话（正在查看的空会话仍可见）；离开空会话会自动丢弃记录。
- Footer session 条按 TUI 启动时的 workspace 稳定分组，该 workspace 的 session 始终排在其他 workspace 前面；子 agent 只占一个 `agents 当前运行数/总数` 聚合入口，点击后在 `/agents` 中选择具体 transcript。
- `/agents` 面板里嵌套委派的子 agent 按层级缩进显示在启动它的那一项下面（`SubagentChildEvent` 里层层包裹的嵌套生命周期事件会被递归展开），选中项下面一行是 `status=… · Enter for log`，`Enter` 进入该子 agent 的完整 transcript（`Esc` 返回主会话，提交新输入也会自动退出该视图）。这一视图只读：`Ctrl+O` 全局展开/收起仍然可用，但工具提示行不能点击展开（与 `/sessions` 预览一致）。
- footer 第一行在有后台 Bash 在跑时多一个 `⠹ bg N` 计数 chip，正常宽度下点击它直接打开 `/tasks`（窄屏并入状态段仅显示计数，不支持点击）；没有推送时就靠一次 `ps.list` 读回种子，所以附着前启动的任务也能看到。
- `/sessions` 删除：`Ctrl+D` 后 ↑↓ 选 No/Yes（默认 No），Enter 确认。`/tasks` 列表里 `x` / `s` 停止所选任务，`r` 刷新，`Enter` 进详情（详情里再按 `x` 直接停止）。
- `/model [名称]`：切换会话主模型；无参数打开选择器。若选中的模型等于顶层 `fallback_model`，会继续弹出选择框，可为本次会话禁用 fallback，或另选一个不同的 fallback 模型。已启用插件里声明了 `transport: "acp"` 的外部 agent（如官方 `kk-cursor-agent`）会自动作为 `acp:<插件>.<名称>` 出现在列表里，详见下文[ACP 外部 agent 会话](#acp-外部-agent-会话)。参数按「配置别名 → 完整 `acp:` 别名 → 插件 id → 唯一匹配的 agent 短名（如 `/model cursor`）」解析，短名有歧义时会列出完整别名；agent 后面可以接 `#等级`（如 `/model cursor#max`）同时指定外部 agent 的思考等级。
- 帮助与退出：`/help`（`/h`、`/?`）、`/info`、`/version`、`/exit`（`/quit`、`/q`）。

部分命令仅展示状态或排队执行；输入 `/help` 可查看当前版本的参数提示。

## ACP 外部 agent 会话

在 `/model` 里选中 `acp:` 项（例如 `/model cursor`）后，这个会话的每一轮都由外部 ACP agent（如 Cursor CLI 的 `agent acp`）执行，TUI 只作为前端：

- 文本、思考、工具卡片（工具名形如 `cursor/execute`）和 Todo 面板照常显示；外部 agent 发来的权限请求、`ask_question` 提问和 `create_plan` 计划评审会弹成与普通会话相同的卡片，答案回传给它。权限按当前权限模式处理（`manual` 弹审批，`yolo` 只询问敏感命令/文件，`auto` 自动放行）；外部 agent 自己不发请求的操作（如 Cursor CLI 配置为 `approvalMode: unrestricted` 时）kkagent 无从拦截。
- 外部 agent 自己管理工具、沙箱、MCP 和上下文，所以 footer 显示 `cursor · ACP`、`● sandbox:external` 和 `context: external`，不再显示上下文百分比；kkagent 的内建工具、skills、`/goal` 与自动压缩对它不生效。
- **模型与思考等级由外部 agent 决定**：kkagent 不能替它换模型，也不会读写 `config.toml` 里的 `[models]`、`[thinking]`。第一条消息发出后，footer 会在 `cursor · ACP` 后显示 agent 实际在用的模型和思考等级（如 `claude-sonnet-5-5  high`，窄屏为 `claude-sonnet-5-5 · high`），数据来自 agent 自己的汇报。要换模型请在 agent 一侧改（Cursor CLI 里的 `/model`，或 `~/.cursor/cli-config.json`；Codex 里的 `~/.codex/config.toml`）。
- **`/effort` 控制外部 agent 的思考等级**：`/effort`（选择器，列出 agent 提供的等级）或 `/effort max`；等价于 `/model cursor#max`。等级写进会话的模型别名（`acp:kk-cursor-agent.cursor#max`），随会话保存，下一条消息发送前由 kkagent 通过 ACP 的 `session/set_config_option` 设给 agent。agent 提供的等级不含你选的那一档时，已汇报过等级的会话会直接拒绝并列出可选项；尚未汇报时会就近取最接近的一档并说明（如 `minimal` → `low`）。`/effort off` 等于 `none`，多数 agent 没有这一档。
- 并非所有外部 agent 都允许客户端选择思考等级：Cursor CLI 需要它提供的 `thought_level` 选项（kkagent 在 `initialize` 里声明 `parameterizedModelPicker` 后即会提供），Codex 的 `codex-acp`（实测 1.10.0）对 `~/.codex/config.toml` 里自定义的模型不提供，此时 `/effort` 只会提示「该 agent 不允许客户端选择思考等级」，等级请在 agent 自己的配置里改。
- 副作用：Cursor CLI 把「模型 + 思考等级」保存在 `~/.cursor/cli-config.json`（全局），所以在 kkagent 里改等级也会改变你之后直接使用 Cursor CLI 时该模型的默认等级。
- Plan 模式（`Shift+Tab`）与外部 agent 的 plan 模式同步；计划被接受后退出 Plan 模式，随后的消息按普通模式执行。
- 外部 agent 没有「运行中插话」：运行中 `Enter` 与 `Ctrl+S` 都只是排队，本轮结束后作为下一条消息发送（TUI 提示「已排队」）；`Esc` 会先发 `session/cancel`，8 秒内没有响应则回收该进程，保留已输出的部分文本，下一轮自动重启。
- 会话转录保持普通结构（用户消息、助手文本，外加一条对 UI 隐藏的活动摘要），可随时 `/model` 切回普通模型接管同一会话，也可再切回外部 agent；`/export-md`、`/copy`、`/fork` 照常可用。
- `/undo`（含带参破坏性撤销与无参分叉选择器）及历史恢复在真正执行回退时会按 checkpoint 回写 kkagent 自己 Write/Edit 改过的文件（`/undo` 会列出恢复的文件，`/edit` 仅把上一条用户消息载回输入框、不会回滚文件）；外部 ACP agent、子 Agent（`Agent`/`AgentSwarm`）、`Bash` 和 MCP 工具可能产生未被撤销的副作用，TUI 会在回退后按不同工具名去重追加警告（警告不表示已确认发生文件改动），请自行用 git 处理。`Bash` 只在命令可能写盘时才警告（只读命令如 `pwd` 不会）。
- 图片附件不会转发给外部 agent；`/btw` 在这类会话里回退到默认模型。

## 连接独立 Server

```bash
# 终端 A
kkagent server

# 终端 B
kkagent --connect ~/.kkagent/server.sock
kkagent --connect ~/.kkagent/server.sock -p "检查当前工程"
```

Unix endpoint 是 Unix domain socket；Windows 上同一路径保存仅指向本机 loopback 随机端口的端点信息。默认 `kkagent` 使用进程内 transport，不会自动连接残留 socket。

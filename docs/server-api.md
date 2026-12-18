# Agent Server API

Agent Server 让 TUI、Node.js、编辑器或自动化程序复用同一后台。它同时提供本地 RPC endpoint 和可选的 HTTP/WebSocket API。

## 启动

```bash
export KKAGENT_HTTP_TOKEN="replace-with-a-long-random-token"
kkagent server --listen ~/.kkagent/server.sock --http 127.0.0.1:8787
```

也可用 `--http-token` 传 token。两者都未提供时，Server 会复用（首次则生成并持久化）`~/.kkagent/http_token` 里的高熵 token 并打印到 stderr——所以重启后 token 不变，已登录的浏览器无需重输。HTTP/WS 不应在无反向代理、TLS 和网络访问控制的情况下监听公网地址。

本地客户端连接：

```bash
kkagent --connect ~/.kkagent/server.sock
```

`POST /api/v1/fs` 和 terminal API 默认关闭。确实需要时显式启用：

```bash
kkagent server --http 127.0.0.1:8787 \
  --allow-fs-write-api \
  --allow-terminal-api \
  --http-rate-limit 600
```

## 配置热加载

`POST /api/v1/config/reload` 与 TUI 的 `/reload`（本地 JSON-RPC `config.reload`）是同一个操作：从磁盘重新读取配置，整体替换运行中的 `AppConfig`。

- **立即对新的请求生效：** `trusted_workspaces`（文件接口与创建会话）、沙箱设置（对之后启动的 Bash 命令）、模型与 provider、默认权限模式、停用的技能。对已经在执行的 turn 的影响没有逐项核对。
- **仍需重启：** MCP 连接与 Hook 进程的新定义、插件（只在进程启动时读取）、`HTTP_PROXY` 等进程环境变量、监听地址与 token。
- 与受信目录相关的两点：`trusted_workspaces` 里解析不了的条目（目录不存在）被跳过并写一条警告日志，不会让文件接口整体报错；全部条目都解析不了时没有任何受信目录，**不会**退回 Server 的当前目录。

## 认证

主 token 拥有 `admin` scope：

```http
Authorization: Bearer <token>
```

也兼容 `?token=<token>`，主要用于不方便设置 Header 的 WebSocket 客户端。查询参数可能进入日志和代理记录，普通 HTTP 请求应优先使用 Header。

还可用环境变量配置最小权限 token：

| 环境变量 | scope |
|---|---|
| `KKAGENT_HTTP_READ_TOKEN` | GET、WebSocket、health、metrics。 |
| `KKAGENT_HTTP_WRITE_TOKEN` | read + Session、消息、批准和直接文件写等非 terminal 写操作。 |
| `KKAGENT_HTTP_TERMINAL_TOKEN` | read + terminal；不能创建 Agent Session。 |

`POST /api/v1/config/reload` 只有主 token（`admin`）能调用，read / write / terminal token 得到 `403`。

每个 token 默认每分钟最多 600 个请求；`--http-rate-limit 0` 可关闭。请求会获得 `x-request-id`，脱敏 token 指纹、方法、路径、状态码和 request ID 默认写入 `~/.kkagent/http-audit.jsonl`。

## 最小流程

```bash
API=http://127.0.0.1:8787/api/v1
AUTH="Authorization: Bearer $KKAGENT_HTTP_TOKEN"

curl -sS -H "$AUTH" "$API/meta"

curl -sS -H "$AUTH" -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: session-20260809-001' \
  -d '{"workspace":"/absolute/path/to/project","title":"review"}' \
  "$API/sessions"

curl -sS -H "$AUTH" -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: job-20260809-001' \
  -d '{"text":"运行测试并总结失败"}' \
  "$API/sessions/<session-id>/messages"
```

发送消息先把 turn 原子写入 SQLite，再返回稳定的 `task_id`。相同 Session、相同 `Idempotency-Key` 和相同正文会返回原任务；同 key 不同正文返回 `409`。最终回答、工具调用、批准请求和状态变化通过 WebSocket 事件流返回。

### 创建会话的幂等性

`POST /sessions` 同样接受 `Idempotency-Key`（最长 256 字节）。网络超时后用同一个 key、同样的 `{workspace, title}` 重试，得到的是第一次创建的那个会话（响应里 `replayed: true`），不会多出一个孤儿会话；第一次调用的响应则带 `replayed: false`。同 key 不同参数返回 `409`；同 key 的另一次调用还在创建中也返回 `409`（稍后重试即可）。创建失败不占用 key；key 对应的会话已被删除时，重试会新建一个。key 保留 7 天。不带 key 的请求行为不变（响应没有 `replayed` 字段）。

### 按会话的沙箱覆盖

默认所有会话共用 Server 配置里的 `[sandbox]`（联网与否、额外可读/可写目录）。多个会话需要不同设置时（例如某个会话要读 SDK 目录、要联网装依赖），创建会话时可以带一个 `sandbox` 对象，只影响这个会话里的命令（能力 `sessionSandbox`）：

```bash
curl -sS -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"workspace":"/srv/app","sandbox":{"network":false,"extra_read_paths":["/data/android-sdk"]}}' \
  "$API/sessions"
```

| 字段 | 含义 |
|---|---|
| `network` | 本会话的命令能否联网。省略 = 用 Server 的值。 |
| `extra_read_paths` | 本会话额外可读的目录，**替换** Server 的 `extra_read_paths`；省略 = 沿用，空数组 = 本会话不要额外目录。 |
| `extra_write_paths` | 同上，额外可写。 |

- **只有配置文件能放开上限。** 必须先在 Server 的配置里写 `[sandbox.session_override]`（见 [配置参考](configuration.md)）；没有这张表时带 `sandbox` 创建会话返回 `400`（`per-session sandbox overrides are not enabled …`）。API 没有任何入口能提高上限。
- **需要 `admin` token**（它扩大会话里命令能做的事，与 `config/reload` 同级）；其他 token 带 `sandbox` 得到 `403`。没有配置任何 token 的 Server 不区分调用者，按开放处理，上限仍然生效。
- **超出上限一律拒绝，不静默裁剪：** 返回 `400`，`error` 列出所有问题（网络不允许、路径不存在、不是绝对路径、落在 HOME 或凭据目录、不在任何上限目录之内、每类最多 16 个）。拒绝时不创建会话。收窄（关网络、减少目录）总是允许的。
- 路径按服务器上的真实目录（解析符号链接后）核对；可写路径必须落在 `write_roots` 或 Server 自己的 `extra_write_paths` 内，可读路径落在 `read_roots`、`write_roots` 或 Server 自己的两类目录内。
- 只在 `workspace` 沙箱模式下可用：`process` / `disabled` 模式做不到按会话限制网络或目录，请求返回 `400`，不假装生效。`GET /health` 的 `sandbox.session_override` 给出 `{enabled, allow_network, read_roots, write_roots}`，客户端可据此判断能要什么。
- 覆盖随会话保存（存在事务库里，`GET /sessions/{id}` 的 `sandbox` 字段返回创建时校验后的值），fork 出的会话继承它；会话删除时一并删除。**每个 turn 开始时都会按当前上限重新核对**：配置热加载降低了上限（或去掉了 `[sandbox.session_override]`）后，已有会话里不再符合的部分被丢弃（网络回到关闭、目录被去掉），只会收窄、不会变宽，并写一条警告日志。读不出已保存的覆盖时，启用了该功能的 Server 用最小策略（不联网、没有额外目录）。
- `Idempotency-Key` 把 `sandbox` 算进请求身份：同 key 不同的 `sandbox`（或有无）返回 `409`；没带 `sandbox` 的请求身份与之前完全一致。
- 不支持按会话设置环境变量：Server 级工具链仍在 `[toolchain]`（见配置参考）。

### 服务实例标识

`GET /meta` 返回：

| 字段 | 含义 |
|---|---|
| `instance_id` | 这份数据（SQLite 数据库）的标识：创建数据库时生成，**跨重启不变**。换了一个 server 或数据库被清空，它就变了。 |
| `boot_id` | 本次进程启动的标识，**每次启动都变**。 |
| `started_at` | 本次进程启动时间（RFC 3339）。 |
| `latest_event_seq` | 当前最新事件序号。 |

宿主缓存 `instance_id`：`boot_id` 变而 `instance_id` 不变是普通重启，事件游标、`task_id`、审批 ID 仍然有效；`instance_id` 变了则本地缓存的 session、游标和任务都应视为失效。没有持久化数据库时 `instance_id` 等于 `boot_id`。

### 步骤事件与任务终态

事件流里的 `error` 表示本轮已经终止（随后是 `status_update: idle` 与 `turn_end`）；`notice` 是不终止本轮的人类可读警告（例如跨会话文件冲突），客户端只需展示，不应据此判定 turn 结束。旧客户端遇到未知事件类型时可直接忽略 `notice`。

**`turn_start` / `turn_end` 是模型步骤边界，不是任务边界。** 一个任务（一次 `POST …/messages`）内每一轮模型调用都会发 `turn_start`，目标模式下 `turn_end` 也可能出现多次。判断任务是否真正结束，等的是任务终态事件：

```json
{"type": "task_finished", "task_id": "…", "session_id": "…", "state": "completed", "error": null,
 "event_seq": 1234, "emitted_at": "…"}
```

`state` 是持久化的任务终态：`completed`、`failed` 或 `cancelled`（`failed` 时 `error` 给出原因）。它在该任务的所有其他事件（含 `turn_end`、`turn_committed`）之后发出，并且每个带 `task_id` 的任务恰好一次，进程重启后恢复执行的任务同样会发。`GET /turns/{task-id}` 返回同样的 `state`；`waiting_approval` / `running` 之类是中间状态。

### 审批事件与取消

`approval_requested` 事件带 `session_id` 与 `request.approval_id`；`POST /approvals/{id}` 的回执事件（`approval`）和取消事件（`turn_cancelled`）也都带 `session_id`，所以只订阅了某个会话（`?session_id=`）的 WebSocket 同样看得到它们。

`POST /approvals/{id}` 只投递给**正在等这个审批的那一个会话**。已经回答过、超时、被中断或从未存在的审批 ID 返回 `404`（响应说明 `expired or is no longer pending`），不再返回 `200`。成功响应里有 `session_id`。

审批 ID 在持久化任务内是稳定的：它由任务 ID、该任务内的审批序号、工具名和输入派生（`apr_…`），所以重启后恢复执行的同一个任务如果再次请求同一个审批，会得到**同一个** ID，宿主对重启前审批的回答仍然有效。没有持久化任务的路径（本地会话等）使用随机 UUID。

审批默认等待 900 秒，到期按拒绝处理；`[background] approval_timeout_s` 可调（上限 86400），`0` 表示一直等。

### 取消与后台命令

`DELETE /turns/{task-id}` 取消排队/运行/待审批的 turn。返回前会等 turn 真正放开会话（最多 3 秒），响应里说明实际结果：

```json
{"ok": true, "task_id": "…", "session_id": "…", "state": "cancelled",
 "turn_stopped": true, "cancel_background": false,
 "background": {"requested": [], "stopped": [], "still_running": ["bash-3"]}}
```

- `turn_stopped`：turn 是否已在等待窗口内释放会话（`false` 表示还在收尾，随后会发 `task_finished`）。
- 默认只取消 turn，**不**杀会话已有的后台 Bash 任务，`background.still_running` 列出仍在运行的任务 ID，由宿主决定。
- `DELETE /turns/{id}?cancel_background=true` 同时取消它们并等待最多 3 秒：`requested` 是收到取消请求的任务，`stopped` 是确认已停止的，`still_running` 是窗口结束时仍在运行的（比如杀不掉的远端任务）。**只有出现在 `stopped` 里的任务才算已被证明停止。**
- 不存在的任务返回 `404`，已结束的任务返回 `409`。

`session.interrupt`（本地 RPC）与 TUI 的 `Esc` 同语义，默认只中断当前 turn，不会杀掉会话已有的后台 Bash 任务；本地 RPC 需要同时结束它们时可在参数里带 `"cancel_background": true`，响应里回显该值并附带同样结构的 `background` 报告。HTTP 端点 `POST /api/v1/sessions/{id}/interrupt` 仅中断当前 turn（不接受 `cancel_background`）；需要通过 HTTP 同时取消后台任务时请使用 `DELETE /api/v1/turns/{task-id}?cancel_background=true`。用户中断后，后台任务的完成通知不会自动唤醒模型，而是留到该会话的下一次输入。

### 空闲退出

独立 Server 在空闲 `[server].idle_timeout_secs`（默认 1800）后自动退出，退出会中止后台任务。下列情况默认**不会**触发空闲退出，每一类都能在 `[server]` 里关闭：

| 配置 | 持有条件 |
|---|---|
| `idle_hold_for_turns`（默认 `true`） | 有进行中的 turn |
| `idle_hold_for_approvals`（默认 `true`） | 有待决的审批或提问 |
| `idle_hold_for_background_tasks`（默认 `true`） | 有运行中的后台 Bash 或子 Agent |

另外，只要有本地客户端连接或打开着 HTTP WebSocket 事件流就不退出；**每个 HTTP 请求**都会重置空闲计时，所以只靠 HTTP 轮询的宿主不会被误判为空闲。需要由外部管理生命周期时把 `idle_timeout_secs` 设为 `0`。

## HTTP 路由

| 方法与路径 | 说明 |
|---|---|
| `GET /api/v1/meta` | 名称、版本、API、capability，以及 `instance_id` / `boot_id` / `started_at`。 |
| `GET /api/v1/health` | 存活、持久化状态、uptime 和 Session 数。 |
| `GET /api/v1/ready` | 可接流量时返回 200；降级或持久化失败返回 503。 |
| `GET /api/v1/metrics` | Prometheus 文本指标。 |
| `GET /api/v1/usage/tokens?days=` | 这台 Server 自己的用量历史（默认 30 天，范围 1 到 365）：`by_day`、`by_model`、`by_location`、`by_session`。口径见[用量历史的口径](#用量历史的口径)。 |
| `GET /api/v1/events?since=&session_id=&limit=` | 从 SQLite 回放持久事件；单次最多 10000 条。 |
| `GET /api/v1/turns/{task-id}` | 查询持久 turn 状态；也兼容 Session ID 查询最近一项。 |
| `DELETE /api/v1/turns/{task-id}?cancel_background=` | 取消排队/运行/待审批 turn，并中断对应 Session；响应含 `turn_stopped` 与后台任务清理报告。 |
| `GET /api/v1/sessions` | 列出会话。 |
| `POST /api/v1/sessions` | 创建会话；body 为 `{workspace, title?, sandbox?}`，`workspace` 必填；`sandbox` 见[按会话的沙箱覆盖](#按会话的沙箱覆盖)（`admin` token，能力 `sessionSandbox`）；支持 `Idempotency-Key`。失败时返回 `400`，body 为 `{"error": "…", "code": "bad_request"}`，`error` 是原因（工作区不在 `trusted_workspaces` 内、没有配置默认模型、路径无效等），用状态码无法区分这些情况。 |
| `GET /api/v1/sessions/{id}` | 读取会话，含 `model` 与 `context_window`（该模型的有效窗口；不知道就省略），见[会话与事件字段](#会话与事件字段)。 |
| `PATCH /api/v1/sessions/{id}` | 改会话属性：body 可给 `{title?, permission_mode?, plan_mode?, model?}`，至少一项否则 `400`。成功返回更新后的会话 JSON，并发 `session.updated`（带 `title`）与 `session_config_changed`。 |
| `DELETE /api/v1/sessions/{id}` | 删除会话。 |
| `POST /api/v1/sessions/{id}/messages` | 提交 `{text}`。 |
| `POST /api/v1/sessions/{id}/fork` | 派生该会话的副本。 |
| `POST /api/v1/sessions/{id}/btw`、`…/btw/cancel` | 开始 / 取消一次 BTW 侧问（不写入主会话）。 |
| `POST /api/v1/sessions/{id}/interrupt` | 中断当前 turn（仅中断当前轮；需同时取消后台任务请用 `DELETE /api/v1/turns/{task-id}?cancel_background=true`）。 |
| `POST /api/v1/sessions/{id}/compact` | 触发历史压缩。 |
| `POST /api/v1/sessions/{id}/undo`、`…/restore` | 撤销最后一轮 / 保留指定轮及之前的历史并撤销其后轮次（指定最后一轮时 `restored: false`）；响应可带 `restored_files` 与 `warnings`。 |
| `POST /api/v1/sessions/{id}/archive` | 归档会话。 |
| `GET /api/v1/sessions/{id}/export` | 导出 JSON 会话。 |
| `GET /api/v1/sessions/{id}/timeline` | 会话时间线与 `summary`，见[会话与事件字段](#会话与事件字段)中的「会话时间线」。 |
| `GET /api/v1/plugins`、`POST /api/v1/plugins/install`、`PATCH / DELETE / POST /api/v1/plugins/{id}`、`GET / POST /api/v1/plugins/marketplaces`、`DELETE /api/v1/plugins/marketplaces/{id}`、`GET /api/v1/plugins/marketplace` | 插件列表、安装、启停 / 删除 / 更新、marketplace 增删与浏览。 |
| `POST /api/v1/approvals/{id}` | 提交 `{decision, feedback?, selected_label?, scope?}`；ID 不再待决时 `404`。 |
| `GET /api/v1/questions` | 列出待回答问题。 |
| `POST /api/v1/questions/{id}` | 提交问题响应 JSON。 |
| `GET /api/v1/tools`、`/api/v1/tasks`、`/api/v1/skills` | 静态核心工具清单（13 个内置核心工具）、后台任务（`/tasks` 返回 `{tasks, turns}`）和 Skill 列表。 |
| `GET /api/v1/modelCatalog` | 模型目录；`/models` 是别名。 |
| `GET /api/v1/config` | 安全裁剪后的运行配置。 |
| `POST /api/v1/config/reload` | 重新读取 Server 启动时使用的配置文件并应用到运行中的 Server，不需要重启（能力 `configReload`）。**需要 `admin` token**（它能改沙箱、受信工作区与模型），不接受 body，只能让磁盘上已有的内容生效。成功返回 `{ok, path, models, mcp_servers, default_model, mcp_hooks_restart_hint}` 并发出 `config.reloaded` 事件；文件读不进来（语法或校验错误）返回 `400` 与原因，运行中的配置保持原样。生效范围见下面的[配置热加载](#配置热加载)。 |
| `GET /api/v1/workspaces` | 工作区信息；`/workspaceFs` 是别名。 |
| `GET /api/v1/fs?path=&offset=&limit=&encoding=` | 读取可信工作区内的文件：UTF-8 文本或 base64 二进制，可按字节范围读，见[文件接口](#文件接口)。 |
| `POST /api/v1/fs` | 写入 `{path, content?}`。 |
| `GET /api/v1/files?path=&limit=&cursor=` | 分页列目录，每项带大小与修改时间。 |
| `GET /api/v1/search?q=...` | 搜索工作区。 |
| `GET /api/v1/snapshot` | 会话与工作区快照。 |
| `GET /api/v1/prompts` | 可用提示模板。 |
| `GET/POST /api/v1/terminals` | 列出或创建终端命令。 |
| `GET/DELETE /api/v1/terminals/{id}` | 轮询输出或停止并删除终端。 |
| `GET /api/v1/connections` | 可用实时连接。 |
| `GET /api/v1/ws` | WebSocket 事件流。 |
| `GET /`、`/ui` | 内嵌的 Web UI 单页（`/ui/app.js` 是它的脚本）。 |
| `GET /ui/usage` | 用量看板（读 `usage_daily` 的 30 天图表，`/ui/usage.js`）。 |
| `GET /debug` | 调试页：health 与 session 列表的 JSON 渲染 + 到 Web UI 的链接。 |

终端创建 body 为 `{command?, cwd?}`。API 必须用 `--allow-terminal-api` 开启并持有 `terminal` 或 `admin` scope。最多同时保留 64 个 HTTP terminal，命令最大 64 KiB，stdout 和 stderr 各最多保留约 1 MiB。

## 会话与事件字段

宿主（驱动 Worker 的上层程序）需要的字段都写在事件与会话响应里，不需要再查模型清单或从配置猜：

| 字段 | 出现位置 | 含义 |
|---|---|---|
| `usage` | 事件 `usage_update`、`GET /sessions/{id}` | `input_tokens`、`output_tokens`、两个 cache 桶与 `input_includes_cache`。**事件里的 `usage` 是这一次模型调用**，会话响应里的 `usage` 是累计（另带 `steps`、`turns`、`context`）。注意两处 cache 字段名不同：**事件 `usage_update` 用长名** `cache_read_input_tokens` / `cache_creation_input_tokens`（`TokenUsage` 的 wire 形状），**会话 JSON（`GET /sessions/{id}`、`session.resume` 的 `usage` 与 `last_step_usage`）用短名** `cache_read_tokens` / `cache_creation_tokens`。客户端要按来源分别读。 |
| `model` | 事件 `usage_update`、`GET /sessions/{id}` | 这一次调用**实际运行**的模型别名（回退模型生效时是回退的那个）。 |
| `context_window` | 事件 `usage_update`、`GET /sessions/{id}` | 该模型的有效窗口（token）。配置里的 `max_context_size` 优先，否则按模型名查内置清单；都不知道就**省略**，客户端不要自己猜一个数。 |
| `context` | 事件 `usage_update` | 这次请求的估算分项 `{system, conversation, tools, media, reserved_output?, estimated?}`；已占用 = `system + conversation + tools + media`（`reserved_output` 不算，与 ACP 的 `used` 同一算法）。 |
| `by_model`、`steps`、`turns` | 事件 `usage_update`、`session.resume` | 会话累计。`session.resume` 响应里的 `by_model` 与 `usage`、`last_step_usage` 一起从 `state.json` 恢复，所以重启后 `/usage` 仍能看到同样的行；逐条事件的 `usage` 仍是可以自己累加的。内建与插件 `internal` 子 agent 的消耗记在 `location: "subagent"` 行里，`calls` 是子 agent 实际调用模型的步数，不是「一次委派算一次」。外部 ACP 子 agent 不上报用量（协议不暴露），不走这条路。 |
| `totals` | 事件 `usage_update` | 这次请求**之后**的会话累计总量（与 `usage` 同样的桶），**包含子 agent 等委派运行的消耗**。`usage` 只是这一次主调用，客户端自己累加 `usage` 看不到委派消耗 —— 要显示「这个会话花了多少」就用 `totals`。会话还在跑子 agent 时 `totals` 会在下一次主调用上报时补齐；旧 Server 不带该字段，客户端退化为自己累加 `usage`。 |
| `totals`、`by_model` | 事件 `session_usage_totals` | 会话累计总量**又变了，但这次没有新的主调用** —— 通常是某个子 agent 跑完了，它的消耗现在算进这个会话。和 `usage_update` 的区别：这里没有「本次调用」，所以**不含** `usage`/`context`，客户端**不要**拿它去改上下文指示（子 agent 的 prompt 不是用户当前所在的上下文）。会话空闲时收到它，说明服务端主动吸收并推送了（忙时由 agent loop 在下一次模型步之前吸收）。 |
| `last_step_usage` | `session.resume`、`GET /sessions/{id}` | **最近一次 LLM 调用的用量**，客户端用它显示「当前上下文大小」（`input + output`，cache 桶按 provider 语义折算）。只有主对话调用会更新它：compaction 摘要拿到的是压缩前的历史、goal judge 看到的是自己的 prompt，都不代表用户当前所在的上下文。会话还没有任何实测值时**省略该字段**（不是 0），客户端应显示「未知」而不是自己估一个数。undo / compact 改写历史后该值被清空，等下一次调用重新上报。 |
| `initial` | 事件 `llm_retry` | 倒计时期间每秒发一条，只有 `initial: true` 的那条代表一次新的重试。 |
| `items[].status` | 事件 `todo_updated` | `pending` / `in_progress` / `completed` / `cancelled`（内部枚举的 `Done` 对外统一写成 `completed`）。 |
| `changes` | 事件 `tool_result` | 这次工具调用改动的文件：`[{path, old_text?, new_text, truncated?}]`，`old_text` 为空表示新建文件；单边最多 32 KiB，被截断时 `truncated: true` 且只保留开头。只对 `Edit`、`Write` 等编辑工具出现，只读工具与 Bash、MCP 为空。 |
| `archive_session_id` | 事件 `compact_completed`、`auto_compact_completed` | 压缩前归档出来的会话 ID。 |

`prompt_queue_updated` 在**任何一个客户端**改了队列之后发出，带 `session_id` 与 `state: {items, held}`：

- 队列是 **Server 的状态**，不是客户端的。`items` 是 `[{id, text, images?, as_steer}]`，`held: true` 表示自动发送已暂停（中断之后）；`state` 里**没有** `selected`/滚动位置——那些是看屏幕的那个客户端自己的 UI 状态，两个客户端同时 attach 时不应互相抢。
- 顺序就是发送顺序。Server 在一轮结束提交时自己发送队首条目（`held` 时不发），**客户端不要自己发**：客户端只需镜像 `state`，并用 `session.prompt_queue` 请求改动。

`session.prompt_queue` 参数 `{session_id, action, ...}`，每个 action 都返回 `{ok, state}`（`resume` 另带 `flushed: bool`）：

| action | 额外参数 | 含义 |
|---|---|---|
| `enqueue` | `item: {text, images?, as_steer?, id?}` | 追加到队尾。`text` 全空且无图片时报错；不给 `id` 时由 Server 生成并回传。 |
| `hold` / `release` | — | 暂停 / 恢复自动发送。中断会自动 `hold`；新的 prompt 或 `release` 解除。 |
| `resume` | — | `release` **并且**立刻发送队首（空闲会话上等于「按 Enter 继续队列」）。 |
| `clear` | — | 清空队列（保留 `held`）。 |
| `remove` | `id` | 删掉一条；`id` 不存在时报错，不静默成功。 |
| `move` | `id`, `delta` | 按 `delta` 上下移动一条（越界会被 clamp 到首尾）。 |

`session.steer` 会**原子吸收队列**：运行中 `session.steer` 带上 `{session_id, text, images?}` 时，Server 先把该会话队列里的条目按队列顺序取出、排在这次 `text` 之前合并成一条 steer（图片同样合并），并发布新的 `prompt_queue_updated`；因此队列**不会**在本轮结束时再发一遍。所以客户端发 `session.steer` 时只发编辑框里的草稿，不要再自己拼接队列内容——两边都拼就重复发送了。`text` 全空但队列非空是合法的（消息就是队列内容）；两边都空才报错。

`session_config_changed` 在模型、权限模式或 Plan 模式变化时发出（本地 RPC `session.set_model` / `session.set_permission_mode` / `session.set_plan_mode` 与 HTTP `PATCH /sessions/{id}` 都会触发），带 `model`、`permission_mode`、`plan_mode`。`session.updated` 额外带 `title`，且**只在 HTTP `PATCH /sessions/{id}`（改名 / 改模式 / 换模型）之后**由 HTTP 层发出——本地 RPC 的模型切换只发 `session_config_changed`，不发 `session.updated`。两者携带的字段是操作后的当前值，可能包含 `null`。

`session_config_changed` 还带 `thinking_effort`：该会话**实际会请求**的思考等级，由 Server 自行解析（会话 `/effort` 覆盖 → 模型 `default_effort` → 全局 `[thinking].effort` → adaptive 默认），关闭 thinking 时为字符串 `"off"`；事件本身不涉及思考强度时**省略该字段**（客户端应保留原值）。`session.resume`、`sessions.create` 的响应里也有同名字段（`null` 表示没有等级）。客户端展示等级时用这个值，不要自己按配置推导。

### 用量历史的口径

`GET /usage/tokens` 读的是这台 Server 自己的用量库（`usage_store`），与事件流里的 `usage_update` 是两套东西：

- 按 **kkagent 的会话**聚合，不知道调用方（宿主）的任务划分；要按任务算消耗，用事件流里逐条 `usage` 自己累加。
- 事件保留 `event_retention_days` 天（响应里给出），`by_session` 只在这个窗口内可取；更早的只有按天、按模型的聚合。
- 没有用量库（内存或降级模式）时 `available: false`，其余字段为空数组，**不要**当成“没有消耗”。

## 文件接口

`GET /api/v1/fs` 与 `GET /api/v1/files` 只访问 `trusted_workspaces`（未配置时为 Server 的当前目录）内的路径；相对路径相对 Server 当前目录，符号链接按真实路径判定。错误一律用 HTTP 状态码表达，body 为 `{"error": "…", "code": "…"}`，不会再用 `200` 包一个错误：

| 状态 | `code` | 场景 |
|---|---|---|
| `400` | `bad_request` | 路径为空、读目录/列文件、`offset` 超过文件长度、`encoding` 不认识 |
| `403` | `forbidden` | 路径在可信工作区之外（包括不存在的路径，防止探测），或系统拒绝访问 |
| `404` | `not_found` | 可信工作区内没有这个文件或目录 |
| `413` | `too_large` | 文件超过单次读取上限且没有指定 `limit` |
| `415` | `not_text` | 请求 `encoding=utf8`（默认）但内容不是合法 UTF-8 |
| `500` | `internal` | 其他 I/O 错误 |

**读取文件**（`GET /api/v1/fs`）：

| 参数 | 含义 |
|---|---|
| `path` | 文件路径（必填） |
| `offset` | 起始字节，默认 `0` |
| `limit` | 最多读多少字节。不给：读到文件末尾，但超过 4 MiB 的文件返回 `413`（不会悄悄截断）；给了：超过 4 MiB 按 4 MiB 处理，部分读取是正常结果；`0` 只返回元数据 |
| `encoding` | `utf8`（默认）或 `base64`（二进制文件用这个） |

```json
{"path": "src/main.rs", "encoding": "utf8", "content": "…", "offset": 0, "bytes_read": 4096,
 "size": 20480, "modified_at": "2026-08-09T10:00:00+00:00", "truncated": true, "next_offset": 4096}
```

`truncated: true` 时从 `next_offset` 继续读。`utf8` 范围读取在字符边界处收尾：落在多字节字符中间的范围会少读那个字符，`next_offset` 指向它的起点；`offset` 本身必须落在字符边界上（顺着 `next_offset` 读总是满足）。`base64` 没有这个限制。

**列目录**（`GET /api/v1/files`）按名称字节序排序、分页：`limit` 默认 200、最大 1000，`cursor` 取上一页的 `next_cursor`（上一页最后一项的名字）。

```json
{"path": ".", "total": 512, "count": 200, "truncated": true, "next_cursor": "lib.rs",
 "entries": [{"name": "Cargo.toml", "path": "/…/Cargo.toml", "is_dir": false, "type": "file",
              "size": 1024, "modified_at": "2026-08-09T10:00:00+00:00"}]}
```

`type` 为 `file` / `dir` / `symlink` / `other`；目录和符号链接的 `size` 为 `null`。`truncated` 为 `true` 时用 `next_cursor` 取下一页，页与页之间目录发生变化也不会重复或漏项（游标是名字而不是下标）。

## WebSocket

连接示例：

```text
ws://127.0.0.1:8787/api/v1/ws?token=<url-encoded-token>&session_id=<id>&since=<seq>
```

连接后先收到 hello，其中包含 `latest_event_seq` 和实时广播窗口 `history_capacity`。每个事件包含由 SQLite 分配、跨进程重启保持单调的 `event_seq` 和 `emitted_at`。`since` 从持久事件表回放，`session_id` 在服务端过滤。发送 `{"type":"subscribe","session_id":"..."}` 可设置过滤；发送包含 `ping` 的文本会收到 pong。

WebSocket 是广播流；慢客户端会收到 `resync_required`，随后应从最后确认的序号调用 events、turn 和 snapshot 恢复。`history_capacity`（2048）是 **`event_history` 环形缓冲**的大小，也是 `since` 回放的内存窗口——不是持久历史上限；实时 `broadcast` channel 另有 1024 的容量，落后的订阅者正是靠 `resync_required` 回来补。持久历史在 SQLite 里，用 `GET /api/v1/events?since=` 可以取更早的。

## 本地 RPC

默认 TUI 使用进程内 memory transport。独立 Server 在 Unix 使用 UDS；Windows endpoint 文件指向本机 loopback 端口。内部 RPC 覆盖会话创建、恢复、prompt、steer、下一轮 prompt 队列（`session.prompt_queue`：入队/暂停/恢复/清空/删除/重排；Server 在一轮结束时自己发送队首）、中断、模式/模型切换、思考强度（`session.set_thinking`，按会话的 `/effort` 覆盖）、额外可访问目录（`session.add_dir`，按会话的 `/add-dir` 授权，写入 `state.json` 并进入工具路径策略与 `files.complete`）、compact、undo、历史轮次枚举与精确分叉、usage、skills、plugins、tasks、cron、approval、question 和 swarm 等操作；后台进程视图用 `ps.list` / `ps.output` / `ps.stop`（TUI `/tasks` 面板与 footer 的后台计数 chip 就靠它）。工作区相关的能力（`workspace.git_status`、`workspace.instructions`、`workspace.trust`、`workspace.save_attachment`、`files.complete`）都在拥有该工作区的 Server 上执行，`--connect` / 远端会话按 workspace 路由转发。`runtime.version_check` 由 Server 拉取最新 Release 并缓存，客户端只消费结果（详见 `check_updates`）。`runtime.doctor` 同样在 Server 侧执行 `kkagent doctor` 的那套检查（配置文件、workspace、PATH 工具、sandbox 支持、MCP 等）并返回结构化报告，TUI 的 `/doctor` 直接渲染它，不再读本地配置或探测本机 PATH。

几条语义容易猜错的本地 RPC，单独列出：

- **`sessions.delete` / `sessions.discard` 的 `marker_cleared`**：`true` 表示**这台 Server 的** config 目录里有一个指向该会话的 active-session marker，并且已经清掉。marker 是「下次 `kk` 自动恢复哪个会话」的默认值，由客户端写在它自己的 config 目录里；Server 只能清自己那台机器上的那一份。客户端在 `marker_cleared: false` 时（远端 Server，或旧 Server 不带该字段）要自己清本地那份。
- **`session.goal` 的 `action`**：`status` / `create|replace|start` / `pause` / `resume` / `cancel` / `budget` / `criterion` / `discuss`（向 judge 提问，回复以 `goal_judge_chat` 事件回来）/ `discuss_history`（返回 `{messages:[{role,text}]}` —— 该会话的完整 judge 讨论记录；客户端只在收到事件时才有本地副本，晚连上或重启后要来这里取）。
- **`plugins.render_command{session_id?, command, args}`**：按插件 manifest 的 `promptTemplate` 展开命令参数，返回 `{prompt}`。`{{args}}` 是整串参数，`{{arg0}}`、`{{arg1}}`… 是第 N 个词；没有对应词的占位符会被删掉（不留在 prompt 里）。`command` 接受 `plugin:ask` 与裸 `ask`；只认启用的插件；命令不存在或没有模板时报错而不是返回空 prompt。模板是插件自己的声明，所以展开只在 Server 侧做一份。
- **`goal_judge` 事件的 `verdict`**：`approve` / `reject` / `accepted_unreviewed`。最后一个是 fail-open（judge 没跑成或没法判断）—— **不是**审阅通过，客户端不得把它显示成 approve。

这是内部版本化接口；外部 Node 集成优先使用 HTTP/WS SDK，编辑器集成优先使用 ACP。

## ACP 外部 agent 模型

已启用插件里声明了 `transport: "acp"` 的子 Agent（如官方 `kk-cursor-agent`）可以作为**会话后端**使用，模型别名为 `acp:<插件 id>.<agent 名>`，例如 `acp:kk-cursor-agent.cursor`。别名只在运行时有效：不需要 `config.toml`，`[models]` 里也不允许使用以 `acp:` 开头的别名。

- **发现**：`GET /api/v1/modelCatalog`（别名 `/models`）与 `kkagent acp` 桥的 `models/list` 会在配置模型之后追加 ACP 项，按 `kind == "acp"` 区分：

  ```json
  {"id": "acp:kk-cursor-agent.cursor", "alias": "acp:kk-cursor-agent.cursor",
   "model": "kk-cursor-agent.cursor", "provider": "acp", "kind": "acp",
   "display_name": "cursor", "description": "Cursor CLI agent driven over ACP …"}
  ```

  本地 RPC `plugins.list` 里每个插件带 `acp_agents: [{id, agent, name, description}]`；插件被禁用时该数组为空，ACP 项随之消失。
- **思考等级**：别名可以带后缀 `#<等级>`：`acp:kk-cursor-agent.cursor#max`。等级只能由字母、数字和 `-` `_` `.` 组成（最长 32 字符），否则别名无效；没有后缀就不改外部 agent 自己的设置。后缀属于别名本身，所以 `session.set_model`、会话持久化和 `session_config_changed` 里的 `model` 都带着它；`/model` 列表里的 ACP 项永远不带后缀。每个回合开始时，kkagent 把后缀里的等级设给外部 agent（取它提供的最接近的一档，设不上时只提示一次）。
- **选择**：本地 RPC `session.set_model` 和 `kkagent acp` 桥的 `session/set_model` 接受该别名（可带上述后缀）；对应插件不存在或已禁用时返回可读错误（提示改用 `/model` 选择其它模型）。持久化会话里保存的 `acp:` 别名在插件被禁用后，下一个回合起点同样给出该错误，切到普通模型不受影响。
- **运行**：此后该会话的每个 `session.prompt` 回合由外部 agent 执行，事件流与普通会话一致：`message_delta`、`thinking_delta`、`tool_call` / `tool_result`（`tool_name` 为 `<agent>/<kind>`，如 `cursor/execute`）、`todo_updated`、`plan_file_updated`、`turn_end`。外部 agent 的权限请求、提问和计划评审以普通的 `approval_requested` / `question_asked` 事件出现，用 `approval.respond` / `question.respond` 回答；计划评审是 `tool_name: "ExitPlanMode"` 的审批，`selected_label` 取 `执行` / `修改意见` / `拒绝`。被用户或策略拒绝的工具调用以 `is_error: true` 的 `tool_result` 结束。权限请求是否出现取决于外部 agent 自己的审批设置。
- **`acp_agent_state` 事件**：每个 ACP 回合开始时（工具与文本事件之前）发一次，描述外部 agent 此刻的状态：

  ```json
  {"type": "acp_agent_state", "session_id": "…", "agent": "cursor",
   "model": "claude-sonnet-5-5", "thought_level": "high",
   "thought_levels": ["low", "medium", "high", "xhigh", "max"],
   "note": "…"}
  ```

  `model`、`thought_level`、`thought_levels`、`note` 没有内容时省略；没有 `thought_levels` 表示 agent 不让客户端选择等级（等级只能在 agent 自己的配置里改）。`note` 只在值得告诉用户时出现（请求的等级被换成最接近的一档、agent 不支持或拒绝了设置），同一个请求不会重复提示。旧客户端可以忽略这个事件。
- **steer**：运行中的 `session.steer` 照常返回 `steered: true`，但外部 agent 没有「运行中插话」，内容会排队到本轮结束后作为下一轮发送。`session.interrupt` 先发 `session/cancel`，8 秒内没有响应则回收外部进程。
- **转录**：每个 ACP 回合写入用户消息、助手最终文本和一条 harness-only 的活动摘要，不含 `ToolUse` 块，所以同一个会话随时可以换回普通模型（反之外部 agent 会收到它没见过的消息作为前言）。
- **撤销警告**：`session.undo` / `session.restore` 的响应可能多一个 `warnings: [string]`，列出这次回退**可能未被撤销**的文件副作用（警告不表示已确认发生文件改动）。来源有两类：被回退的回合跑在外部 ACP agent 上（kkagent 无法回滚它改的文件），以及回合里调用过不经 `Write`/`Edit` 快照就能写盘的工具 —— `Bash`、`Agent` / `AgentSwarm`、任意 `mcp__*` 工具，按不同工具名去重后各提示一条。`Bash` 只在命令**可能**写盘时才警告（`pwd` 这类只读命令不报警）。没有任何需要警告的内容时不出现该字段，旧客户端不受影响。
- **恢复文件清单**：`session.undo` / `session.restore` 在真的把文件写回时多一个 `restored_files: [string]`（工作区相对路径，工作区外的保持绝对路径）；没有文件被恢复时不出现该字段。判定依据是会话的 checkpoint，不是工具名，客户端直接渲染即可。
- **会话时间线**：`sessions.timeline` 除了逐条消息的 `events`（`timeline/v1`），还多一个 `summary`：`{turns, messages, tool_calls, tool_errors, running_tools, approx_tokens}`。数字按会话的完整转录（会话活着时用内存态，否则用 transcript DB）统计，`approx_tokens` 用与压缩判定同一个 `TokenCounter` 估算器。`/timeline` 直接读它，不再自己遍历客户端的显示副本。

## 错误处理

- `401`：token 缺失或错误。
- `403`：scope 不够，或文件路径在可信工作区之外。
- `404`：会话、终端、任务或批准 ID 不存在（包括已不再待决的审批），文件接口里指文件不存在。
- `400`：请求字段、路径或后端操作无效。创建会话与配置重载的 `400` 带 `{"error", "code"}` 说明原因，其余接口目前只有状态码。
- `501`：后端不支持该操作（例如内存后端的配置重载）。
- `409`：幂等键冲突、任务不可取消或 Session 正忙。
- `413`：终端命令超过限制，或文件超过单次读取上限。
- `415`：文件不是合法 UTF-8（改用 `encoding=base64`）。
- `429`：终端数量达到上限。

客户端应设置请求超时、记录响应 body，并把提交消息和等待最终事件视为两个阶段。

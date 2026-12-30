# 配置参考

## 加载顺序

kkagent 读取一份 TOML 配置：优先使用 `--config <path>`，否则读取 `~/.kkagent/config.toml`。配置不存在时，交互终端会启动首次运行向导；非交互运行会提示先执行 `kkagent init`。环境变量会覆盖部分字段。启动时会校验默认模型、Provider 引用、URL、权限模式和数值范围。

不确定怎么改时，可以让 AI 加载内置 skill `config-wizard`（配置向导），由它引导你完成配置修改。

常用维护命令：

```bash
kkagent config show
kkagent config get sandbox.mode
kkagent config set sandbox.network false
kkagent config preset safe
```

`config show/get` 输出的是应用环境变量覆盖后的有效配置，并递归隐藏密钥：键名为 `api_key` / `client_secret` 时替换为 `<redacted>`，`custom_headers` / `headers` / `env` 整表清空（按精确键名匹配，不做子串匹配，免得误伤 `first_token_timeout_ms` 这类字段）。`config set` 的值使用 TOML 语法，例如字符串需要写成 `\"manual\"`；它通过临时文件原子替换并在 Unix 上使用 `0600` 权限。

## 顶层字段

| 字段 | 类型 | 默认值 | 说明 |
|---|---:|---:|---|
| `default_model` | string | 必填 | 新建会话的默认模型别名，必须存在于 `models`。也是所有符号档位未配置时的终端兜底。 |
| `quality_model` | string | 无 | 高质量档（`quality`）的目标模型别名；未配置时回退到 `default_model`。与 `default_model` 分开配置：`default_model` 只决定新会话用什么模型。 |
| `fallback_model` | string | 无 | 全局 fallback 模型别名；主模型耗尽单步重试后使用，必须存在于 `models`。 |
| `balance_model` | string | 无 | 中间档模型别名（`balance` 档位的目标）。子 Agent 在未配置 `[subagent.default_models]` 对应 profile、且工具调用未显式传 `model` 时回退到此模型；也用作未设置 `compaction_model` 时的压缩摘要候选。必须存在于 `models`。 |
| `fast_model` | string | 无 | 快速/廉价模型别名。符号 `fast`（工具 `model` 参数与 `[subagent.default_models]` 值）优先解析到此模型；未配置时回退到 `balance_model`，再回退到 `default_model`。必须存在于 `models`。 |
| `compaction_model` | string | 无 | 专用于 `/compact` 历史压缩摘要的模型别名，必须存在于 `models`。设置后优先级最高，高于 `balance_model`、session 当前模型和 `default_model`。也可用环境变量 `KKAGENT_COMPACTION_MODEL` 覆盖。 |
| `default_permission_mode` | string | `manual` | `manual`、`yolo` 或 `auto`。 |
| `default_plan_mode` | bool | `false` | 新会话是否以 Plan 模式开始。 |
| `merge_all_available_skills` | bool | `false` | 把全部 Skill 正文合入初始上下文；默认只注入目录并按需加载。 |
| `extra_skill_dirs` | string[] | `[]` | 额外 Skill 根目录；相对路径基于 Server 启动目录。 |
| `plugin_marketplace` | string | 无 | 默认 KK plugin marketplace JSON 的本地路径、`file://` URL 或 HTTP(S) URL。环境变量 `KKAGENT_PLUGIN_MARKETPLACE_URL` 优先。 |
| `plugin_marketplaces` | array | `[]` | 额外 marketplace 列表。元素可以是 URL/路径字符串，或 `{ name = "...", source = "..." }`。与 `plugin_marketplace` 合并去重后全部出现在 `/plugins` 市场列表中（配置项不可移除）。 |
| `telemetry` | bool | `false` | 是否启用云遥测发送。 |
| `trusted_workspaces` | string[] | `[]` | 预配置的绝对工作区；TUI 也会通过首次进入信任弹窗维护配置旁的 trust sidecar。为空时，非交互 Server 仍只隐式信任启动目录。HTTP 文件接口会跳过解析不了的条目（目录不存在）并记一条警告，其余条目照常生效；全部解析不了时没有任何受信目录。改动后可用 `POST /api/v1/config/reload` 让运行中的 Server 生效，不必重启。 |
| `disabled_skills` | string[] | `[]` | 被禁用的 Skill 名。由 Server 侧 skills 管理器持有，`/skills` 面板切换开关时写入，并同步落到配置目录的 `disabled.toml` sidecar（不是 `config.toml`）。 |
| `disabled_mcp_servers` | string[] | `[]` | 被禁用的 MCP Server 名（`/mcp` 管理）；`[mcp_servers.NAME] enabled = false` 也会在这里生效。 |

`config.toml` 里还会出现一个 `config_schema_version = 3` 键，它由配置迁移写入、不由 `AppConfig` 读取，不需要手工填写。迁移步骤：v1→v2 把顶层 `secondary_model` 改名为 `balance_model`、把 `default` / `secondary` 符号改为 `quality` / `balance`；v2→v3 删除已失效的 `[model_profiles.*.behavior]`。旧版本留下的这两类写法在启动时被无损改写，原文件备份为 `*.bak`；也可以先用 `kkagent config migrate` 预览。

未知键的处理并不统一：顶层 `AppConfig` 和 `[ui]` 一类的表**静默忽略**多写的键（所以把 `mouse_mode` 误写进 `[ui]` 不会报错，只是没生效），而 `[agent_roles.NAME]`、`[extensions]`、`[storage]`、`[model_profiles.NAME]`、`[services.image_gen]` 和项目级 `.kk/config.toml` 开了 `deny_unknown_fields`，拼错会直接报错。

## Goal（`[goal]`）

Goal 模式（`/goal`）的完成判定裁判。**默认关闭**——关闭时模型自报 `Goal` 工具 `update complete` 直接生效（旧行为），不产生任何额外模型调用。

| 字段 | 类型 | 默认值 | 说明 |
|---|---:|---:|---|
| `judge_enabled` | bool | `false` | 开启后，模型自报 goal 完成会先交给**独立裁判 agent** 审查：裁判使用独立模型与受限工具集（`GoalJudge` + `Read` + `ReadMediaFile`），基于 objective、completionCriterion 与 transcript 证据做出 approve/reject 裁决（通过 `GoalJudge` toolcall 标记）。approve 才真正完成；reject 会把具体缺口注入给工作模型继续推进，连续 `judge_max_rejects` 次拒绝后 goal 转 blocked 并停下向用户说明。 |
| `judge_model` | string | 无 | 裁判使用的模型别名，必须存在于 `models`。未配置时回退到压缩摘要模型链：`compaction_model` > `balance_model` > `default_model`（裁判不继承会话当前模型）。 |
| `judge_max_rejects` | int | `2` | 允许的最大拒绝次数；达到后 goal 转 `blocked`（可 `/goal resume` 重置计数）。 |
| `judge_timeout_secs` | int | `120` | 单次裁判 agent 运行的墙钟超时。 |

**Fail-open 语义**：裁判超时、未通过 toolcall 给出裁决、或运行出错时，视为裁判不可用，完成申报按原样接受（同时向客户端发 `GoalJudge` 事件、verdict 为 `failopen`）——裁判故障不会卡死 goal 模式。

**TUI**：开启后每次裁决会出现在会话消息流中；点击 footer 第一行的 `goal` 指示器可查看本会话的完整裁决记录（verdict、缺口、依据、所用模型）。

## Provider

```toml
[providers.openai]
type = "openai-responses"
api_key_env = "OPENAI_API_KEY"
base_url = "https://api.openai.com/v1"
custom_headers = { "X-Organization" = "example" }
```

| 字段 | 说明 |
|---|---|
| `type` | `anthropic`、`kimi`、`openai`/`openai-chat`、`openai-responses`（也接受 `openai_responses` / `responses`）、`openai-legacy`、`google`/`google-genai`/`gemini`、`host`（由宿主代为调用模型，见[安全说明](security.md#宿主与严格角色)）。下划线别名也被接受。 |
| `api_key_env` | 填环境变量名。进程中非空的 UTF-8 值优先于 `api_key`。缺失、为空或编码无效时会告警，仍可使用已配置的备用凭据。见[环境变量排查](troubleshooting.md#模型密钥环境变量)。 |
| `api_key` | Provider 密钥。不要提交到 Git。 |
| `base_url` | `http://` 或 `https://` URL；兼容端点可使用 `/v1`、`/v4` 等版本前缀，也可填写完整资源 endpoint。 |
| `custom_headers` | 发送给上游的附加 HTTP Header。 |
| `oauth` | 托管 OAuth 配置，通常由 `kkagent auth login` 管理。 |
| `first_token_timeout_ms` | Provider 级流式首字超时默认值（毫秒）；模型级可覆盖；`0` 禁用。 |
| `request_timeout_ms` | 单个 LLM 请求的总超时（毫秒）。默认不设置或 `0` 表示禁用：流式请求由首字超时与逐读空闲超时兜底，允许长时间生成不被截断。 |
| `read_timeout_ms` | 逐读空闲超时（毫秒）：流式响应连续这么久没有收到任何字节即中断请求。默认 180s；`0` 禁用。部分网关会把整个 tool call 参数攒齐后一次性下发，空闲超时过紧会在长 tool call 生成中途误杀。 |

OAuth 子项：`storage` 只能为 `file`（写别的值校验直接失败），`key` 默认 `kimi-code`（不能为空），`oauth_host` 可覆盖登录服务地址。`oauth` 只允许出现在 `type = "kimi"` 的 provider 上。

## Model

```toml
[models."openai/coding"]
provider = "openai"
model = "upstream-model-id"
max_context_size = 200000
max_output_size = 16384
capabilities = ["tool_use", "thinking", "image_in"]
display_name = "Coding model"
support_efforts = ["low", "medium", "high"]
default_effort = "medium"
# first_token_timeout_ms = 60000  # 等首字；0 禁用；未设置继承 provider / 默认 60s
# adaptive_thinking = false  # Anthropic 协议的模型默认用 adaptive thinking；个别模型仍要旧的预算式请求时设为 false，见下
# 可选：给 /usage 的金额估算用的每百万 token 单价（美元）。四项都不写时按
# 0.50 / 2.00 / 0.50 / 0.05 估算；写了的项按配置走，写错只会影响估算。
# [models."openai/coding".pricing]
# input_per_mtok = 3.0
# output_per_mtok = 15.0
# cache_creation_per_mtok = 3.75
# cache_read_per_mtok = 0.30
# 以下为按模型配置的兼容与恢复实验选项；partial-stream 重试在 -p 中默认开启。
# experimental_visible_empty_retries = 1
# experimental_bad_toolcall_auto_retries = 2
# experimental_retry_partial_stream_errors = true
# experimental_vision_proxy = true  # 让该模型为非 vision 主模型充当多模态读图代理
# experimental_tool_result_images_as_user_message = true  # 网关不认 tool_result 里的图片时才开，见下
```

`provider` 必须引用已有 Provider。`max_context_size` 和 `max_output_size` 参与上下文预算。`tool_use` 控制是否向模型发送工具定义；`image_in`、`video_in`、`audio_in` 声明多模态输入能力；`support_efforts` 和 `default_effort` 描述可用推理强度（`none`、`minimal`、`low`、`medium`、`high`、`xhigh`、`max`，如 GPT-5.6 支持 `none`/`low`/`medium`/`high`/`xhigh`/`max`）。`default_effort` 必须列在 `support_efforts` 中（若后者非空）。

`first_token_timeout_ms` 控制流式请求等待第一个有效内容 chunk（文本 / thinking / tool_use）的超时。优先级为：模型级 → Provider 级 → 默认 `60000`（60 秒）。设为 `0` 表示禁用（退化为仅受逐读空闲超时约束）。若配置了 `request_timeout_ms` 且首字超时 ≥ 该总超时，首字超时会被 clamp 到总超时前 1 秒；未配置总超时时首字超时按配置值生效。超时后请求中断；若配置了 `fallback_model`，Agent loop 会按既有重试策略切换。

流式 LLM 请求默认没有总超时（旧的固定 300s 总超时会截断长时间生成，已在流式路径移除）：等待首字受 `first_token_timeout_ms` 约束，之后若连续 180 秒没有收到任何数据会被逐读空闲超时中断（provider 级 `read_timeout_ms` 可调整，`0` 禁用）。需要恢复总超时兜底时，为 Provider 配置 `request_timeout_ms`（`0` 或不设置表示禁用）。

`adaptive_thinking`（按模型）决定 Anthropic 请求用哪种 thinking。**`type = "anthropic"` 的 provider 下的模型默认开启**，其它协议默认关闭；显式写 `true` / `false` 总是优先。开启时发送 `thinking = {"type": "adaptive"}`，由 `output_config.effort` 控制强度，**不再发送** `thinking.type = "enabled"` 与 `budget_tokens`（较新的 Claude 模型已不接受它们）。某个模型（例如经 Anthropic 兼容网关接入的非 Claude 模型）不认 adaptive 时，单独给它设 `adaptive_thinking = false`，就回到之前的预算式请求（`thinking = {"type": "enabled", "budget_tokens": 10000}`）。

默认只改变请求的形状，**不会**让没有开 thinking 的模型开始思考：是否请求 thinking 仍由 `[thinking].enabled`、`capabilities` 里的 `thinking` 或 effort 决定。显式写 `adaptive_thinking = true` 则同时为该模型请求 thinking，不必再配这些；没有指定 effort 时用 `high`。effort 按 Anthropic 的名字转发（`low`、`medium`、`high`、`xhigh`、`max`），`minimal` 按 `low` 发送，`none` 表示这次请求不带 thinking（模型的 `support_efforts` 为空或列出了 `none` 时，可用运行时 `/effort none` 临时关掉）。旧名 `experimental_adaptive_thinking = true` 继续有效，在没有显式 `adaptive_thinking` 时为非 Anthropic provider 的模型开启 adaptive，同样不会自行开启 thinking。

`experimental_visible_empty_retries` 指定 tool result 后遇到“无正文且无新 tool call”的成功响应时最多重试几次；thinking-only 也属于这种响应。重试只重新请求模型，不会再次执行已经完成的工具。`experimental_bad_toolcall_auto_retries` 指定模型返回的 tool call 参数不是合法 JSON 对象、被服务端以 HTTP 400 拒绝时，自动回滚该条 assistant 小步骤并重新请求模型的次数；回滚只丢弃这一步及其后的 tool result，不会反向恢复已发生的工具副作用。重试次数耗尽后仍按原有行为停下来等待 `continue`。这些选项都按模型配置。

`experimental_retry_partial_stream_errors` 允许流在已收到文本、thinking 或 tool call 片段后断开时，继续使用 `max_attempts_per_step` 和现有退避重试；未配置时普通交互默认关闭，`-p` 模式默认开启。设为 `false` 可在 `-p` 中关闭，设为 `true` 则在普通交互中也启用。启用后，单次模型请求的增量会暂存到流正常结束；失败尝试的片段会丢弃，避免重试后的自动化输出混入重复或截断文本。

`experimental_vision_proxy` 让一个**具备图像输入能力**（`image_in` 等）的模型为非 vision 主模型充当多模态读图代理。应当只在**一个** vision 模型上设置该 flag——校验不检查数量，多个模型都设时不报错，实际取到哪一个取决于哈希顺序。当主模型声明无图像输入能力时，Agent loop 在每轮请求前把消息中的图像块替换为该代理模型生成的文字描述（逐字转写文字、描述布局与 UI、报告图表数据），**替换是永久性的**——session 历史中的 base64 图片块被丢弃，只保留描述文本，节省内存和上下文预算。原始文件路径仍保留在消息文本中（用户 `<image-attached>` 标记或 ReadMediaFile 工具结果），切回 vision 模型后模型可重新调用 ReadMediaFile 读取原图。描述按图像 SHA-256 缓存，重复发送同一张图只调用一次代理。非 vision 主模型此前被隐藏的 `ReadMediaFile` 工具也会重新可见。

该模型本身也可以作为主模型使用（例如设为 `default_model` 或通过 `/model` 切换过去）。此时它有 vision 能力，`engaged()` 返回 false，代理替换不触发，主模型直接读原图，proxy flag 无副作用。

`experimental_tool_result_images_as_user_message` 是给**网关兼容**用的开关，**默认关闭**，只对 `type = "anthropic"` 的 provider 有效（配在别的 provider 上会被校验拒绝）。默认情况下，工具返回的图片按 Anthropic 官方文档的形状**嵌在它所属那个 `tool_result` 的 `content` 数组里**一起发出去（`{"type":"tool_result","content":[{"type":"text",…},{"type":"image",…}]}`）；没有图片的 tool_result 保持纯字符串形式，wire 字节不变，prompt cache 前缀不受影响。有些 Anthropic 兼容网关（例如自建代理 / 转接层）在把 `tool_result` 展平给上游时会只保留文本，因此**嵌在里面的图片模型看不到**——现象是用户直接发的图片（顶层 user 消息里的 image 块）模型能看见，工具读出来的图片模型却看不见。把该模型设为 `true` 后，客户端改为把工具返回的图片**拆到紧跟其后的独立 user 消息**里发出（`tool_result` 本身退回纯字符串）。这会偏离官方形状、多出一轮 user 消息，所以只应对确认有这个问题的网关打开。默认形状本身是正确的，换回官方 API 或修好的网关时请关掉。

官方 OpenAI endpoint 会自动使用稳定的 `prompt_cache_key`。自定义 OpenAI-compatible endpoint 为避免未知字段导致 HTTP 400，默认不发送；确认兼容后可在模型的 `capabilities` 中加入 `prompt_cache_key` 开启。

## 图片

```toml
[image]
max_edge_px = 2000
read_byte_budget = 262144
```

`max_edge_px` 是所有普通图片入口（路径附件、粘贴、工具和 MCP 结果）的最长边限制，范围为 1–16384。`read_byte_budget` 是 Agent 通过 `ReadMediaFile` 或 MCP 自行获得单张图片时的编码预算，默认 256 KiB、最大 20 MiB；`region` 与 `full_resolution` 使用 5 MiB Provider 安全上限。环境变量 `KKAGENT_IMAGE_MAX_EDGE_PX` / `KIMI_IMAGE_MAX_EDGE_PX` 和 `KKAGENT_IMAGE_READ_BYTE_BUDGET` / `KIMI_IMAGE_READ_BYTE_BUDGET` 可覆盖配置。

## Thinking

```toml
[thinking]
enabled = true
effort = "high"
keep = "all"
```

`effort` 可取 `none`、`minimal`、`low`、`medium`、`high`、`xhigh`、`max`（按模型支持情况）。优先级：会话覆盖（运行时 `/effort`，由 `session.set_thinking` 写入）> 模型级 `default_effort` > 全局 `[thinking].effort` > 协议默认值。全局 `effort` 只是没有声明 `default_effort` 的模型的兜底，不会覆盖模型自己的默认值——给某个模型单独设了档位，就不会被全局配置吃掉。对 OpenAI Responses API 转发为 `reasoning.effort`，对 Chat Completions 转发为 `reasoning_effort`，对 Anthropic（`adaptive_thinking` 开启时，Anthropic provider 默认开启）转发为 `output_config.effort`。未显式指定 effort 时，Responses API 按 `budget_tokens` 推导：≥16000 → `high`，≥4000 → `medium`，否则 `low`。

`keep` 目前**没有运行时读取者**（历史遗留的兼容字段，写了不报错也不影响请求）。并非所有端点都支持 thinking 与 tools 同时使用；遇到 400 响应时先关闭 thinking 验证。

GLM-4.7、GLM-5 系列经 Chat Completions 调用时（按上游模型 ID 匹配，大小写不敏感，支持 `zai-org/GLM-5.3` 等带命名空间的 ID），适配器将历史思考原样放入 `reasoning_content`，与普通回答正文分开，并发送 `thinking = {type: "enabled", clear_thinking: false}` 保留跨轮思考。配置或运行时选定的 `reasoning_effort` 继续正常转发。GLM-5.3 不能关闭思考，可用 `low`、`high`、`max` 调整强度；不适用上一段关闭 thinking 的排障建议。参见[智谱思考模式](https://docs.bigmodel.cn/cn/guide/capabilities/thinking-mode)和[深度思考参数](https://docs.bigmodel.cn/cn/guide/capabilities/thinking)。

## TUI

```toml
[ui]
high_contrast = false
reduce_motion = false
check_updates = true
# experimental_smart_at_complete = true  # 递归模糊 `@` 补全；默认关闭，按级目录补全

[ui.theme]
# 逐色覆盖 TUI 调色板，值为 `#RGB` / `#RRGGBB` 十六进制；未设置或写错的项保持默认色。
# border = "#5A5A5A"     # 窗口/输入框边框（BTW、goal judge、各面板共用）
# border_focus = "#..."  # 聚焦的边框（菜单、选择器、搜索）
# accent = "#5BC0BE"     # BTW / judge 输入框前缀与边框、强调色
# primary = "#4FA8FF"    # 链接、标题、主要高亮
# text = "#..."          # 正文默认前景色
# text_strong = "#..."   # 加粗强调文本
# text_dim = "#..."      # 弱化的次要文本
# text_muted = "#..."    # 提示、占位符、时间戳
# background = "#..."    # 弹窗背景填充
# error = "#E85454"      # 错误 / reject
# success = "#4EC87E"    # 成功 / approve
# warning = "#E8A838"    # 警告、yolo 徽标、queued
# role_user = "#..."     # 用户消息标记
# shell_mode = "#..."    # `!` Shell 模式的输入框边框与前缀
# plan_mode = "#..."     # Plan 模式的输入框边框与前缀

[ui.keybindings]
# 动作名 = 和弦。只影响下面列出的动作，没写的用内建默认；迁移某个动作后，
# 它原来的键位就空出来了（不再触发旧行为）。和弦必须带修饰键
# （`ctrl-` / `alt-` / `cmd-`）——裸字符是文本输入，裸的 Enter/Esc/↑↓ 属于
# 弹窗，不能改；`shift-tab` 同理（它是 quit 对话框 / 删除确认 / 搜索面板的
# 返回导航），只能写回 `plan_toggle` 自己，别的动作占用会被拒绝。
# `interrupt`(ctrl-c) / `submit`(enter) / `escape`(esc) 是保留项，只能保持
# 默认（它们是每个界面的退路）。
# 可绑动作：submit interrupt escape steer plan_toggle previous_session
#   next_session search btw fold judge background_detach close_session
#   kill_line kill_word yank undo redo clear_line word_left word_right
#   page_up page_down
# fold = "ctrl-alt-o"        # 例：把工具折叠从 Ctrl-O 挪到 Ctrl-Alt-O
# search = "cmd-shift-f"     # 例：macOS 上用 ⌘⇧F 打开对话检索

[ui.theme.goal_judge]
# 只作用于 goal judge 窗口（Ctrl+J 面板及其输入框）；未设置的项继承上面的全局色。
# border = "#E8A838"     # 窗口边框与输入框边框
# accent = "#E8A838"     # `judge >` 前缀、`judge ›` 回复标记、approve 标签、criterion 更新提示
# primary = "#4FA8FF"    # `you ›` 用户消息标记
# error = "#E85454"      # 错误与 reject 标签
# text_muted = "#6B6B6B" # 空态提示与 "judge thinking…" 状态
```

`check_updates` 默认启用：TUI 首屏不会等待网络，而是在后台调用 Server 的 `runtime.version_check`；拉取 `Ken-u/kkagent` 的最新 GitHub Release 由 Server 完成（走 `WebProxyMode` 出口策略，TUI 进程不再自己联网），成功结果缓存 24 小时，失败结果一小时后重试。版本比对用的是 **Server 二进制**的版本，`--connect` / SSH 模式下不会拿客户端版本去比。发现新版本时只显示 Release 链接和 `kkagent-update`（Windows 为 `kkagent-update.ps1`）提示，不会自动下载或替换程序。设为 `false` 可完全关闭检查。

`@` 路径补全默认只列出**当前一级**目录/文件（输入前缀过滤，选中目录后以 `/` 结尾并继续下一级）。需要原来的递归模糊搜索时，设置 `experimental_smart_at_complete = true`。候选列表由 Server 的 `files.complete` 计算（递归模式同样在 Server 侧、同样带过滤与深度/条目预算），并和其它文件读取走同一套护栏：只能列出工作区（或 `tools.additional_dirs`）内的路径（`../` 越界和指向工作区外的符号链接都不返回）、按 `is_sensitive_path` 过滤凭据（`.env`、`id_rsa`、云凭据等，`.env.example` 与 `.pub` 除外），并跳过 `effective_heavy_dirs`（含项目 `.kkagent/config.toml` 的 `heavy_dirs` / `extra_heavy_dirs`）。`--connect` / SSH 模式下补全的是远端工作区，TUI 不再在本机扫盘。

`mouse_mode`（实验性）控制 TUI 是否接管鼠标滚轮：`capture`（默认）在应用内滚动聊天记录并支持拖选；`off` 完全关闭鼠标上报，滚轮交给终端原生处理。适用于部分 Windows SSH 客户端（老版 Xshell / PuTTY / SecureCRT 等）对 SGR 鼠标协议支持不全的场景——它们会把滚轮误解为方向键序列，导致在输入框里上下翻历史而不是滚动内容。它是**顶层**字段（写在 `[ui]` 下会被静默忽略），别名 `mouse_capture`。环境变量 `KKAGENT_MOUSE_MODE=off` 可临时覆盖此配置（`off`/`none`/`alternate-scroll` 均视为关闭）。

`reduce_motion` 关闭动效：聊天输入框边框上的 `kkagent` 字标在 turn 进行时本来会轮播动画（逐字飞入 → 高光横扫 → 光峰扫过），开启后一直保持静止的 `kkagent`，只在空闲与运行之间切换颜色。

输入框（composer）的上边框只在普通对话模式下带标题：静止时是 `kkagent`，有 turn 在进行时轮播上面说的动画，所以空闲的输入框和正在跑的输入框一眼能分开。`! ` / `plan > ` / `btw > ` / 判官窗口各自用前缀或面板标题表明当前模式，边框不再重复挂 `message`、`shell`、`thinking…` 这类文字。

## Agent 循环

```toml
[loop_control]
max_attempts_per_step = 10
rate_limit_retry_base_seconds = 5
retry_base_seconds = 1
reserved_context_size = 50000
max_steps_per_turn = 0
auto_compact = true
compact_keep_last = 8
# Early trigger / block ratios (kimi defaults). Optional.
# compact_trigger_ratio = 0.85
# compact_block_ratio = 0.85
# compact_max_overflow_attempts = 3
token_counting = "measured+estimated"
```

`max_steps_per_turn` 不设置或设为 `0` 时不限制单轮 Agent 步数；只有正整数才会启用上限。

**整张 `[loop_control]` 表缺失时，表中的默认值不会生效**：表内字段的默认值（`max_attempts_per_step = 10`、`reserved_context_size = 50000` 等）只在写了 `[loop_control]` 时由 serde 填充。不写这张表时运行期实际回退到 `max_attempts_per_step = 3`、`reserved_context_size = 8192`（压缩策略里的预留仍是 50000）。想拿到表里列的默认值，就显式写出 `[loop_control]` 段（`examples/config.example.toml` 已完整写出）。

`max_attempts_per_step` 是每个模型在单步推理中的尝试总数（包含首次请求）。配置顶层 `fallback_model` 后，主模型先完成这里指定的全部正常重试；仍失败时自动切换到 fallback，并重新获得同样的尝试次数。fallback 成功不会永久改变会话主模型，下一步仍从主模型开始；主模型与 fallback 相同则自动跳过 fallback。只有两个阶段都失败才向上返回错误。

TUI 使用 `/model` 切换到全局 `fallback_model` 时，会要求为本次会话选择“禁用 fallback”或指定另一个 fallback 模型。该选择写入会话记录，恢复会话时继续生效；以后切换到其他主模型会恢复继承全局 fallback。

当 LLM 返回 429 且未提供 `Retry-After` 时，`rate_limit_retry_base_seconds` 控制指数退避的基础时间，默认依次等待 5、10、20 秒。若服务端提供等待时间，则优先使用服务端值（最长 300 秒）。

其余可重试失败（流式断连、空响应、5xx，以及自建推理服务常见的 KV-cache 容量准入拒绝——HTTP 400 报 `max_completion_tokens is too large`，其上限值随池子空闲动态变化，并非配置错误）统一走 `retry_base_seconds` 的指数退避，默认依次等待 1、2、4 秒（封顶 32 秒）。服务端提供的等待时间同样优先。遇到 KV 池拥塞报错时，优先调大 `max_attempts_per_step` 拉长总重试窗口，而不是调小 `max_output_size`。

`token_counting` 可取 `measured+estimated`、`measured` 或 `estimated`。上下文达到 `compact_trigger_ratio`（默认 85%）或逼近 `reserved_context_size` 预留时，`auto_compact` 会用 LLM 摘要压缩历史，并按 token 预算保留用户消息（头+尾）；assistant/tool 交换由摘要覆盖，避免 toolcall 配对 400。手动 `/compact` 在 turn 进行中会被拒绝。

## 子 Agent（`[subagent]`）

```toml
[subagent]
max_depth = 2
max_concurrent = 4
max_rounds = 0

[subagent.default_models]
explore = "current"
coder = "default"
general = "fast"
# fallback = "default"  # 未单独列出的 profile 回退
```

| 字段 | 类型 | 默认值 | 说明 |
|---|---:|---:|---|
| `max_depth` | u32 | `2` | 子 Agent 嵌套深度上限（运行时夹到 `1..=4`）。`1` 表示子 Agent 不能再委派。 |
| `max_concurrent` | usize | `4` | 每个 manager 同时运行的子 Agent 上限（至少为 1）。 |
| `max_rounds` | u32 | `0` | 单个子 Agent 一次委派的 Agent 循环轮次上限。`0` 表示无上限（默认）：子 Agent 会一直做到任务完成。设为正整数时到点即停止，结果末尾会附一条提示，主 Agent 用 `Agent {"resume": "<id>"}` 让同一个子 Agent 接着跑（上下文保留）。 |
| `default_models` | map | `{}` | 按 profile 配置默认模型。内置 profile：`explore` / `coder` / `general`（`agent` 视为 `general`）。键名大小写不敏感；可选键 `fallback` 作为未单独配置 profile 的回退。 |

`default_models` 的值可以是 `[models]` 中的真实别名，或以下符号别名（大小写不敏感）：

| 符号 | 含义 |
|---|---|
| `quality` | 顶层 `quality_model`（高质量主力模型）；未配置时回退到 `default_model`。 |
| `balance` | 顶层 `balance_model`（中间档）；未配置时回退到 `default_model`。 |
| `current` | 父会话当前正在使用的模型（主模型失败切到 fallback 时为 fallback 模型）；不可用时回退到 `default_model`。 |
| `fast` | 顶层 `fast_model`；未配置时回退 `balance_model`，再回退 `default_model`。 |

子 Agent 选用模型的优先级：工具调用显式 `model`（也可写上述符号）→ `[subagent.default_models]` 对应 profile → 顶层 `balance_model` → `default_model`。

工具 schema 中的 `model` 参数是静态枚举 `quality` / `balance` / `fast` / `current`，LLM 无需感知真实模型别名即可选择档位；真实别名仅在配置文件中支持。枚举是静态的，不会随 `[models]` 变化导致模型缓存失效。

v1 旧写法 `default`（= `quality`）与 `secondary`（= `balance`）已移除：启动时自动迁移（无损改写 `config.toml` 与插件清单，原文件备份为 `*.bak`），并在界面提示迁移详情。

校验规则：

- `quality` / `balance` / `current` / `fast` 是保留符号，`[models]` 中的别名不能使用这些名字（含大小写变体），否则校验报错。
- `[subagent.default_models]` 的键在归一化后（大小写折叠、`agent` → `general`）不得重复，否则校验报错。

### 内置 profile 的工具集

`Agent` 工具的 `profile` 参数（缺省 `coder`）决定子 Agent 能用的工具：

| profile | 工具 | 可继续委派 |
|---|---|---|
| `explore` | `Read`、`ReadMediaFile`、`Glob`、`Grep`、`Web`、`Bash` | 否 |
| `coder` | `Read`、`ReadMediaFile`、`Glob`、`Grep`、`Edit`、`Bash`、`Web`、`TaskOutput`、`TodoList`、`Agent`、`AgentSwarm`（`ProfileToolSet` 白名单另列有 `Cron`、`Skill`，但子 Agent 运行时不注册这两项） | 是（`coder` / `explore`） |
| `general`（`agent` 同义） | `coder` 的实际工具，另加 `Write`（`ProfileToolSet` 白名单另列有 `Goal`，但子 Agent 运行时不注册） | 是（不限） |

三个 profile 都不含 `AskUserQuestion`、`EnterPlanMode`、`ExitPlanMode`、`WritePlan`：子 Agent 是 headless 的，没人回答交互问题，Plan 模式对它们也不适用。另外当嵌套深度达到 `max_depth` 上限时，`Agent` 与 `AgentSwarm` 会从 schema 中被移除。

上表只是 profile 这一层的上限，实际可用集合还会被会话的严格工具白名单收窄（见[工具与权限](tools-and-permissions.md#严格工具白名单与宿主工具)），而能派几层、并发几个由 `max_depth` / `max_concurrent` 约束。

**`explore` 的“只读”是提示词级约束，不是强制。** 它的工具表里没有 `Write` / `Edit`，系统提示词也写着“不要修改文件”，但 `Bash` 保留在工具集里（探索往往需要 `cargo check`、`git log` 这类命令），而 `Bash` 能改文件 —— `rm`、`sed -i`、格式化工具、重定向都能落到磁盘。注意 `[sandbox]` 的 `workspace` 模式约束的是工作区外的文件边界，并不能阻止工作区内的写入；需要真正只读时请移除 Bash 权限、使用只读目录/挂载或外部隔离。另外这类改动不在父会话的 undo 快照里（`/undo` 只回滚 kkagent 自己 `Write`/`Edit` 记录过的文件），所以 `/undo` 会带一条警告，请用 `git status` 核对。

**内置 profile 不继承父会话的 MCP 工具。** 内置 `explore` / `coder` / `general` 只拿到上表所列的工具，父会话连上的 MCP Server 工具不会注册给它们 —— 这既省上下文（MCP 工具可能上百个）也避免子 Agent 越权。需要“MCP 工具 + 子 Agent”的组合时，用插件声明的 `internal` 子 Agent（它挂**插件私有** MCP，见[插件外部子 Agent](extensions.md#插件外部子-agentacp-与-internal)）。插件 internal 子 Agent 也只看到它自己声明的那些 MCP Server，看不到父会话的。

## 后台任务

```toml
[background]
max_running_tasks = 4
keep_alive_on_exit = false
bash_auto_background_on_timeout = true
bash_task_timeout_s = 120
approval_timeout_s = 900
```

`approval_timeout_s`（默认 900）到期后按拒绝处理，范围在运行时限制为 1 秒到 24 小时；设为 `0` 表示**不限时**，一直等到被批准、拒绝或取消（适合宿主自己负责回答审批的场景，需要同时用 `[server] idle_hold_for_approvals` 保证等待期间 server 不退出）。`bash_auto_background_on_timeout` 控制前台 Bash 命令超时后是否自动转入后台（默认 `true`）。`bash_task_timeout_s` 控制前台 Bash 命令的默认超时秒数（默认 `120`，即 2 分钟），LLM 可通过 `timeout` 参数覆盖。

`max_running_tasks` 与 `keep_alive_on_exit` 目前**只在 schema 里存在，运行时不读取**：后台并发实际由 Bash 自己的配额约束（每会话 8 个、全局 16 个运行中 job，历史上限 256 条），后台任务在进程退出时一律中止。写这两个字段不报错，但不会改变行为。

## 工具与超大工程

```toml
[tools]
path_guard_mode = "warn"          # warn | strict；Read / ReadMediaFile / Grep 等文件工具共用
sensitive_path_check = true
additional_dirs = []
# dynamically_loaded_tools = true  # 省略 = 默认开启，但角色白名单固定时默认关闭（见下）
# 覆盖默认重型目录跳过列表（Glob / Grep / `@` 补全共用）。
# 默认：["node_modules", "target", ".git", "out", ".repo"]
# heavy_dirs = ["out", "target", "node_modules", ".git", ".repo"]
# 在默认（或 heavy_dirs）之上追加：
# extra_heavy_dirs = ["bazel-out", "dist"]
```

`path_guard_mode = "strict"` 时 `Read`、`ReadMediaFile` 等读文件工具只能访问工作目录与 `additional_dirs`（符号链接按真实路径判定），`ReadMediaFile` 还会做和 `Read` 相同的敏感路径检查。

默认的 `warn` 模式**不拦**工作目录之外的访问，但会在日志里记一条 warn（带路径与工作目录）——它并不改变工具行为，`/add-dir` 授权目录、`additional_dirs` 只在 `strict` 下才真正限制访问范围；需要边界就要显式写 `strict`。

`dynamically_loaded_tools` 省略时：普通会话为开启（渐进式披露，见[工具与权限](tools-and-permissions.md#渐进式工具披露progressive-tool-disclosure)）；而会话处于**严格角色白名单**下时，可用工具集合在启动时已经固定，默认直接把白名单允许的工具全部随请求加载，不再需要 `SelectTools`。显式写 `true` / `false` 总是优先。

`heavy_dirs` 一旦写出（含空数组）就会替换内置默认值；只想追加时用 `extra_heavy_dirs`。项目级 `.kkagent/config.toml` 也可写同样的 `[tools]` 字段，启动时与全局配置合并。显式定向到重型目录的搜索（例如 Glob `out/soong/**` 或 Grep `path = "out"`）仍会进入该目录。

`subagent_timeout_secs` 是同步 `Agent` / `AgentSwarm` 调用的墙钟超时秒数，默认不设（一直等）。超时后子 Agent **不会被杀**，而是转入后台，之后用 `TaskOutput` 取结果。环境变量 `KKAGENT_SUBAGENT_TIMEOUT_SECS` 优先于配置，`0` 表示不限时。

## 模型专用工具配置（`[model_profiles]`）

不同模型使用工具的习惯差异很大：有的几乎只用 `Bash`，有的更爱 `Read` / `Grep`。`[model_profiles.NAME]` 让每类模型各有一套工具暴露与提示，而不用改全局配置：

```toml
[model_profiles.shell-first]
# 适用哪些模型：[models] 别名或上游模型 id，精确匹配或结尾 *（不区分大小写）。
models = ["oai/glm-5.3", "gpt-6.1*"]
# 对该模型隐藏的工具（MCP 工具可用 mcp__server__* 模式）。
hide = ["Cron"]
# 严格白名单：非空时只提供这些工具（外加始终提供的核心工具）。
# MCP 工具需要在这里写 mcp__… 模式才会保留。
# expose = ["Bash", "Read", "Edit", "Write", "Grep", "Glob"]

# 追加到某个工具描述末尾的、只对该模型生效的用法提示。
[model_profiles.shell-first.tool_hints]
Bash = "读文件用 Read、搜索用 Grep、列目录用 Glob：它们带行号、输出上限和路径守卫。"

# 模型省略某个参数时使用的默认值，键为 "工具.参数"。
[model_profiles.shell-first.defaults]
"Read.limit" = 400
"Grep.output_mode" = "content"
```

- **绑定**：一个模型最多匹配一个 profile；多个 profile 的 `models` 同时命中同一模型会在启动校验时报错。没有匹配的 profile 时行为与以前完全一致。
- **始终提供的工具**：`SelectTools`、`AskUserQuestion`、`TodoList`、`EnterPlanMode`、`ExitPlanMode`、`WritePlan` 不能被 `hide`，也不受 `expose` 限制，避免破坏渐进披露、提问和计划流程。
- **校验**：`hide` / `expose` / `tool_hints` / `defaults` 里的工具名必须是内置工具或 `mcp__…` 名称，拼写错误会在启动时报错；`defaults` 的键必须形如 `"Tool.param"`，运行时只会填充该工具 schema 里声明过的参数，模型自己给的值优先。
- **缓存**：工具列表和提示在会话里按当前模型一次性解析，内容固定，不会因为调用而变化；切换到匹配不同 profile 的模型会改变 tools[]，等同于一次提示缓存刷新。
- 子 Agent 使用了匹配的模型时同样适用，并与子 Agent 自己的工具集合取交集。

## Standalone Server

```toml
[server]
# 无客户端且无 active turn 时，独立 server 自动退出的空闲秒数。
# 0 = 永不自动退出，需手动 `kkagent server stop`。
idle_timeout_secs = 1800
# true：`kk` 默认拉起/连接独立 server（Ctrl+B 可用）。
# false：退回进程内 server（旧行为，Ctrl+B 不可用）。
standalone = true
# 即使空闲计时到了，下列情况默认也不退出（退出会中止它们）；设为 false 可放开。
idle_hold_for_turns = true             # 有进行中的 turn
idle_hold_for_approvals = true         # 有待决的审批或提问
idle_hold_for_background_tasks = true  # 有运行中的后台 Bash / 子 Agent
```

空闲判定：没有本地客户端连接、没有打开的 HTTP WebSocket 事件流，且距离上次本地连接或 **HTTP 请求**超过 `idle_timeout_secs`，并且上面三类“不能中断的工作”都不存在时才退出。只通过 HTTP 轮询的宿主不需要保持 UDS 连接；每个 HTTP 请求都会重置计时。

默认 `kk`（无参数）会连接 `~/.kkagent/server.sock` 上的独立 server；不存在时自动后台启动。TUI 退出不会杀死该 server。`~/.kkagent/active-sessions/` 按工作目录各存一份后台化的 session id（`~/.kkagent/active-session` 保留为最近一次后台化的全局兼容标记），下次在该目录启动时自动 resume；已被删除/丢弃（归档）的 session 不会被自动 resume，对应标记也会随删除一并清除。

## 远程工作区（`[remote]` / `[servers.NAME]`）

`kk ssh <host> [path]` 把 TUI/RPC 连接到远端机器上的 kkagent server，本地只做前端。两种配置方式：

```toml
# 命名服务器别名：`kk ssh build` 等价于 `kk ssh build01`
[servers.build]
transport = "ssh"     # 目前仅支持 ssh
host = "build01"      # 用系统 OpenSSH 语义，可引用 ~/.ssh/config 条目

# 让 Bash 在远端执行（kaos 环境）
[remote]
enabled = false
host = ""
port = 22
# user = "..."
# identity_file = "~/.ssh/id_ed25519"
# remote_cwd = "/path/on/remote"
```

`[servers.NAME]` 只影响 `kk ssh` 的目标解析；`[remote]` 决定 Bash 工具是否把命令送到远端执行。两者相互独立，可以只配其一。

## 工具链沙箱（`[toolchain]`）

Bash 沙箱在 `workspace` 模式下为常见语言注入宿主运行时（只读）与 agent 自有缓存（读写）：

```toml
[toolchain]
enabled = true                      # 关掉后不注入任何挂载/环境变量/deny 规则
# root = "/custom/cache"            # agent 自有缓存根；缺省 ~/.kkagent/toolchains
max_cache_bytes = 21474836480       # 缓存清理提示的软上限（默认 20 GiB），0 = 不限

[toolchain.profiles.rust]           # 内建 profile：rust / node / python / go / java
enabled = true                      # 设 false 单独停用该语言
runtime_read_only = ["~/.rustup", "~/.cargo/bin"]
agent_cache_read_write = ["~/.kkagent/toolchains/rust/default"]
env = { CARGO_HOME = "~/.kkagent/toolchains/rust/default" }
# network = true                    # null/缺省 = 继承 sandbox.network
# deny_patterns = ["/usr/local/bin/npm"]  # 与内建全局安装黑名单合并
```

profile 是「内建默认值 + 用户覆盖」合并出来的：`runtime_read_only` / `agent_cache_read_write` 一旦写出就替换内建列表（不是追加），`env` 按 key 覆盖，`deny_patterns` 追加。缺省不必写任何 `[toolchain]`，Bash 诊断与路径授权由 `kkagent doctor` 的 `toolchain` 检查项给出。

## 系统隔离

```toml
[sandbox]
mode = "auto"       # auto | workspace | process | disabled
network = false     # 默认 false（最小权限）；构建/测试需要联网时显式设为 true
memory_mb = 4096
cpu_seconds = 600
max_processes = 128
extra_read_paths = []
extra_write_paths = []
allow_sensitive_extra_paths = false  # 允许 extra_*_paths 指向 HOME / 凭据目录（默认拒绝）
system_read_paths = []              # 额外的只读系统绑定根（Linux bwrap，如 /nix/store）
```

在 `disabled` 之外的模式中，进程资源限制与文件系统隔离彼此独立：即便文件隔离能力有限，非零限制仍然生效。
Linux 支持内存和 CPU，macOS 支持 CPU，Windows Job Object 支持内存和进程数。
`mode = "disabled"` 会完整跳过文件/网络隔离、Git 环境改写以及全部 OS 资源与 Job Object 限制（包括 `NO_NEW_PRIVS`），只建议在已有外层容器或 VM 隔离时使用；非 `disabled` 模式下只有显式设为 `0` 的限制项才表示不限。`max_processes` 仅在 Windows Job Object 上生效：Linux/macOS 的 `RLIMIT_NPROC` 按真实 UID 全局计数而非进程树，设置它会让桌面用户的所有 fork 失败。

`auto` 在 Linux/macOS 选择 `workspace`，在 Windows 选择 `process`。Linux 的工作区模式要求 PATH 中存在 `bwrap`，用 user/mount/PID 等 namespace、只读系统目录、独立 `/tmp` 和可选 network namespace 隔离命令；macOS 使用系统 Seatbelt，默认拒绝用户主目录并重新开放当前 workspace；Windows 的 `process` 模式用 Job Object 限制进程树、内存和进程数。显式选择平台不支持的 `workspace` 会拒绝执行，不会静默降级。

`extra_read_paths`/`extra_write_paths` 必须已经存在。`disabled` 会跳过 Bash 的文件/网络隔离、Git 环境改写和全部资源限制，只建议用于受控容器或 VM 内排障。`kkagent --disable-sandbox` 可仅对当前进程关闭上述全部隔离且不写回配置；该参数不能与 `--connect` 同时使用。HTTP terminal 是单独的显式管理接口，不继承 Bash sandbox。

### 按会话的沙箱覆盖上限

Server 上所有会话默认共用上面的 `[sandbox]`。要让个别会话单独联网或多开放几个目录，不必为此放宽全局设置：管理员先在配置文件里划定一个**上限**，API 创建会话时才可以在上限内带 `sandbox` 对象（见 [Server API](server-api.md#按会话的沙箱覆盖)）。

```toml
[sandbox.session_override]   # 不写这张表 = 功能关闭（默认），每个会话都用上面的 [sandbox]
allow_network = false        # 会话是否可以把网络打开；默认 false
read_roots  = ["/data/android-sdk"]   # 会话的 extra_read_paths 可以落在这些目录之内
write_roots = ["/data/build-cache"]   # 会话的 extra_write_paths 可以落在这些目录之内（同时可读）
```

- 上限只能由配置文件放开，没有任何 API 能提高；创建会话的请求需要 `admin` token。
- 表存在但三项都是默认值，意思是“允许会话收窄（关网络、减少目录），不允许放宽”。
- `read_roots` / `write_roots` 必须是绝对路径、不能是 `/`，也不能是 HOME 或凭据目录（`allow_sensitive_extra_paths` 的规则同样适用）；Server 自己的 `extra_read_paths` / `extra_write_paths` 也算会话可以选的范围，会话可以收窄到它们之内。
- 只在实际生效的沙箱模式是 `workspace` 时可用；`process` / `disabled` 做不到按会话限制网络与目录，请求会被拒绝而不是假装生效。
- 热加载（`POST /config/reload`）后新上限立即用于之后的每个 turn：已有会话里超出新上限的部分被丢弃，只收窄不变宽。
- 不提供按会话设置环境变量的入口；Server 级的环境与工具链仍用 `[toolchain]`。

### 工作区与 Git 信任

TUI 首次进入一个尚未记录的工作区时，会先确认工作区信任，再独立检查两类权限：

- `.git`、gitfile、common-dir、objects/alternates 指向工作区之外的 Git 元数据；AOSP checkout 会按上层 `.repo` 根目录聚合为一次读写确认。
- `~/.gitconfig`、`$XDG_CONFIG_HOME/git/config`、递归 include、AOSP `~/.repoconfig/config` 以及全局 ignore/attributes；这些路径只按只读权限开放。

选择结果写入当前配置文件旁的 `<config-file>.trust.toml`。默认配置对应 `~/.kkagent/config.toml.trust.toml`，使用 `--config /path/team.toml` 时对应 `/path/team.toml.trust.toml`。sidecar 不保存 Git 配置值、token 或凭据，只保存规范化路径、授权结果和检测到的能力类别。

未授权全局配置时，Bash 为 Git 注入隔离配置，跳过 global/system config 和默认的全局 ignore/attributes；仓库自身的 `.git/config`、`.gitignore` 和 `.gitattributes` 不受影响。授权后，已确认的配置按 Git 原有 system/global 层级只读加载，仓库本地配置仍保持更高优先级。`.ssh`、`.git-credentials`、`.gnupg` 和系统钥匙串不会因为这一授权自动加入文件沙箱。

全局 Git 配置可以包含 `credential.helper`、shell alias、`core.hooksPath`、HTTP header 或其他 include。弹窗只显示风险类别和文件路径，不显示配置值。删除对应 trust sidecar 可重新触发完整审核。

## 权限规则

```toml
[[permission.rules]]
decision = "allow"
pattern = "Read"
scope = "user"

[[permission.rules]]
decision = "deny"
pattern = "Bash(rm *)"
scope = "workspace"
```

`decision` 为 `allow`、`deny` 或 `ask`。`pattern` 支持精确工具名、`*` 以及 `*` 通配（`mcp__*` 这类前缀/中缀通配）。危险命令的硬阻断不会被允许规则绕过。

两点容易误解：

- **`Tool(argument-pattern)` 里的参数部分目前被忽略** —— 匹配只比较 `(` 之前的工具名。上面那条 `Bash(rm *)` 实际拦的是**所有** `Bash` 调用，不是只拦 `rm`。要按参数精确定位，目前只能靠 `[sandbox]`、Hook 或 `pre_tool_call` 钩子。
- **`scope` 会被解析但不参与匹配** —— 规则一律全局生效，没有按用户/工作区分层。

## Agent 角色（`[agent_roles.NAME]`）

角色把一段系统提示词和一份**严格的工具白名单**绑在一起，供 `kkagent acp --role NAME` 或宿主通过 ACP 会话参数选用（见[扩展机制](extensions.md#宿主扩展_kkagent)）：

```toml
[agent_roles.reviewer]
system_prompt = "你是只读审查员，只报告问题，不修改文件。"
prompt_mode = "append"        # append（默认）：追加在内置提示之后；replace：用角色提示替换内置提示
tools = ["Read", "Grep", "Glob", "host__*"]   # 精确名或以 * 结尾的前缀；省略 = 不限制；[] = 不给任何工具
permission_mode = "manual"    # 可选：manual | yolo | auto

[agent_roles.supervisor]
system_prompt = "你负责协调 worker，自己不改文件。"
prompt_mode = "replace"       # replace 必须提供非空 system_prompt
tools = ["host__*"]
```

- `tools` 是**上限**：会话参数（`toolAllowlist`）只能取交集收窄，不能放宽；插件、动态加载（`SelectTools`）、子 Agent、`acp:` 外部 Agent 模型别名、goal judge 都继承同一上限，不能绕过。白名单在工具调用层强制执行：不在白名单内的工具不会被提供给模型，模型凭空调用也不会执行（返回错误结果），且不会进入审批流程。
- 严格白名单下 ACP 的 `fs/*` 与 `terminal/*` 方法同样被拒绝（`-32601`），它们不经过工具层；不可能被放行的 `mcp__<server>__*` 对应的会话级 MCP 服务器不会启动。
- 系统提示词优先级：ACP 会话参数 `systemPrompt` > 会话选用的命名角色 > 进程默认角色（`--role`）。
- 角色只来自用户级配置（本文件）、命令行和已连接的宿主；**项目级 `<workspace>/.kk/config.toml` 不能定义或选择角色**（含该段落会被拒绝）。角色名限 `[A-Za-z0-9_.-]`；配置有误（未知字段、非法前缀、`replace` 缺提示词）会在启动时报错。

不配置任何角色、也不传 `--role` 时没有白名单，行为与以前完全一致。

## 扩展开关（`[extensions]`）

三类会影响提示词和执行行为的扩展可以整体关闭：

```toml
[extensions]
load_project_instructions = true  # 注入 AGENTS.md / .kkagent/AGENTS.md 等项目指令
load_hooks = true                 # 运行 [[hooks]]、~/.kkagent/hooks.json 与项目 hooks.json
load_plugins = true               # 发现并应用插件（toolOverride、插件 MCP、插件子 Agent、插件提示段）
```

命令行 `kkagent acp --no-project-instructions --no-hooks --no-plugins` 与会话参数 `_meta["kkagent/host"].extensions` 只能**关闭**，不能重新打开配置里已经关闭的项；三个开关默认全开。关闭 `load_project_instructions` 只影响项目指令文件，不影响内置系统提示。

## 存储（`[storage]`）

```toml
[storage]
backend = "sqlite"   # 默认：本地 ~/.kkagent/transcripts.db；host：由宿主提供
# transcripts_path = "/data/kkagent/transcripts.db"  # 可选：数据库位置（相对路径相对配置目录）
# allow_in_memory = false                             # 可选：打不开数据库时改用内存库继续运行
```

`transcripts_path` 默认是 `<配置目录>/transcripts.db`，环境变量 `KKAGENT_TRANSCRIPTS_DB` 优先于配置。SQLite 打开数据库前会读取其**所有上级目录**的元数据；严格的 `sandbox-exec` / seccomp 配置若不放行这些目录会报 `unable to open database file`。此时可以放行这些目录，或用 `transcripts_path` 把数据库放到进程可到达的位置；确实不需要持久化时设 `allow_in_memory = true`（等价于 `KKAGENT_ALLOW_IN_MEMORY_TRANSCRIPTS=1`，健康检查会标记 `durable=false`，ready 保持 503）；也可以改用 `backend = "host"` 由宿主保存会话。启动失败的错误信息会列出这些办法。

`backend = "host"`（或 `kkagent acp --storage host`）把会话、消息和事件交给已连接的宿主，通过 ACP 通道上的 `_kkagent/store/*` 方法访问。宿主必须在 `initialize` 声明 `store.sessions`；没有宿主、宿主不支持或调用失败时 turn 直接失败，**不会**回退到本地 SQLite，本地库也不会写入任何会话内容。该后端只由 `kkagent acp` 支持：TUI、`kkagent server` 等其他入口读到 `backend = "host"` 会直接报错，而不是悄悄用本地库。默认的 `sqlite` 与以前完全一致。这三段都只能写在用户级配置里，项目级文件含有它们会被拒绝。

## Hooks

```toml
[[hooks]]
event = "pre_tool_call"
matcher = "Bash"
command = "/absolute/path/to/check.sh"
timeout = 5
```

事件支持 `pre_tool_call`、`post_tool_call`、`session_start`、`session_end`、`turn_start`、`turn_end`、`notification`。`matcher` 支持精确工具名和 `*` 通配；带 matcher 的非工具事件不会触发。JSON Hook 格式见[扩展机制](extensions.md)。

## 插件（`[plugins]`）

```toml
[plugins]
extra_overridable_tools = ["Bash"]  # 允许插件 toolOverride 覆盖高危内置工具
```

`extra_overridable_tools`：在默认可覆盖清单（`Web`/`TaskOutput`/`Skill`/`Cron`/`ReadMediaFile`）之外，允许插件覆盖的内置工具名。`Bash`/`Edit`/`Write` 等高危工具必须在此显式列出才可被 `toolOverrides` 替换；`AskUserQuestion`/`EnterPlanMode`/`ExitPlanMode`/`Goal` 为守卫工具，无论如何配置都不可覆盖。完整 21 个内置工具名的分级表见[扩展机制](extensions.md#插件-override)。注意该开关只管 `toolOverrides`（MCP 替换工具本体）；插件通过 `services` 段替换 `[services.web_search]`/`[services.web_fetch]` 后端不受此限制，也不需要任何 MCP server。

## 服务

`[services]` 为内置 `Web` 工具的两个动作提供可选后端：`action = "search"`（搜索）与 `action = "fetch"`（抓取网页正文）。`fetch` 不配置后端也能用（直接 HTTP GET + SSRF 校验）；`search` 必须配置 `[services.web_search]`，未配置时工具会返回错误并提示补配置。两节里的 `base_url` 都是 schema 必填项：`web_search` 不写这节就等于没有搜索后端，`web_fetch` 不写这节就走直接 GET；写出该节却省掉 `base_url` 会在解析配置时报错。

### Web 搜索

```toml
[services.web_search]
provider = "searxng" # searxng | brave | custom，默认 searxng（大小写不敏感）
base_url = "http://127.0.0.1:8080/search" # 完整搜索 endpoint，不会自动再拼路径
api_key = "..."          # 二选一；api_key_env 优先
api_key_env = "BRAVE_API_KEY"
timeout_ms = 15000       # 默认 15000，运行时下限 1000
default_limit = 5        # 默认 5，实际生效范围 1..20
proxy = "auto"           # auto | none | system，默认 auto（见下）
```

#### 代理策略（`proxy`）

`Web` 工具的 HTTP 客户端默认遵循系统代理环境变量（`http_proxy` / `https_proxy` / `all_proxy`）。但当你用本地 provider（如 SearXNG 跑在 `127.0.0.1`）时，系统代理通常会劫持 loopback 请求——远端代理服务器无法回连你本机，导致连接被拒或超时。`proxy` 字段控制该 endpoint 的出站代理行为：

- `auto`（默认）：`base_url` 的 host 是 loopback（`localhost` / `127.0.0.0/8` / `::1`）、link-local、或私网地址（RFC1918 / IPv6 ULA）时**自动绕过代理**，其余情况跟随系统代理。仅解析字面量地址，不做 DNS 解析；本地域名（如 `mybox.local`、`*.localhost`）也按本地处理。私网 hostname 需要强制直连时用 `none`。
- `none`：该 endpoint 永远不走代理。
- `system`：永远跟随系统代理环境变量（等价于旧行为）。

注意：仅 `[services.web_search]` / `[services.web_fetch]` 的 endpoint 请求受此配置影响；`fetch` 未配置后端时对公网页面的直接 GET 始终跟随系统代理。

三种 `provider` 的线上协议（对接外部搜索服务时按此实现）：

**`searxng`** — 直连 SearXNG 实例的 JSON API：

- 请求：`GET {base_url}?q={query}&format=json`（`base_url` 通常是 `.../search` 路径）。
- 鉴权：配置了 key 时发送 `Authorization: Bearer <key>`，未配置则不带。
- 响应：`{"results": [{"title", "url", "content"|"snippet", "publishedDate"|"published_at", "engine"|"source"}]}`，字段均可缺省，`url` 非法或重复的条目会被丢弃。

**`brave`** — 直连 Brave Search API：

- 请求：`GET {base_url}?q={query}&count={limit}`。
- 鉴权：`X-Subscription-Token: <key>`。
- 响应：`{"web": {"results": [{"title", "url", "description"|"snippet", "age"}]}}`；`age` 映射为发布时间，`source` 固定为 `brave`。

**`custom`** — 通用 JSON 端点，用于对接任意外部搜索服务（或自建适配层）：

- 请求：`GET {base_url}?q={query}&limit={limit}`，配置了 key 时带 `Authorization: Bearer <key>`。
- 响应：`{"results": [...]}`，每个条目取 `title` / `url` / `snippet`|`content`|`description` / `published_at` / `source`，全部字段宽松解析。

一个特例：`base_url` 包含 `/v1/search` 时，`custom` 自动切换为 Moonshot 兼容协议——`POST {base_url}`，body 为 `{"text_query": "<query>"}`，Bearer 鉴权，响应解析 `{"search_results": [...]}`（字段同上）。因此可以直接把 `base_url` 指向 `https://api.kimi.com/coding/v1/search` 之类的 Moonshot 端点。

三种 provider 共同的后处理：`url` 规范化（仅 http/https）→ 按去重 → 截断到 `limit`。`limit` 由模型调用参数或 `default_limit` 决定，clamp 到 1..20。

### 网页抓取

```toml
[services.web_fetch]
base_url = "https://example.invalid/fetch" # 必填（整张表不写才走直接 GET）
api_key_env = "WEB_FETCH_API_KEY"
timeout_ms = 30000                          # 默认 30000，运行时下限 1000
proxy = "auto"                              # auto | none | system，默认 auto（同 web_search）
```

`base_url` 在 schema 里是必填 `String`：只想走直接 GET 就别写 `[services.web_fetch]`，写了一个只有 `timeout_ms` 的表会直接解析失败。配置了 `base_url` 后，`Web(action = "fetch")` 的抓取协议为：

- 请求：`POST {base_url}`，`Content-Type: application/json`，body `{"url": "<目标 URL>"}`。
- 鉴权：配置了 key 时发送 `Authorization: Bearer <key>`。
- 响应：`2xx` 且 body 不超过 4 MiB 时，body 整体当作**已抽取的正文**（纯文本或 markdown）——服务端负责把 HTML 抽取成正文，kkagent 只做一次可读文本清洗并按 `max_chars`（默认 20000，上限 200000）截断。
- 回落：代理返回非 2xx、网络错误或 body 超限时，自动回退为直接 GET 目标 URL（带 SSRF 校验、最多 5 次重定向逐一校验、Content-Type 白名单：text/json/xml/html/javascript，HTML 会做本地正文抽取）。

#### SSRF 校验策略

`fetch` 在两处做安全校验，策略不同：

- **入口预校验（转发到代理前）**：只校验 scheme（`http`/`https`）。host / 私网 IP / DNS 一律不查——出站安全由 `[services.web_fetch]` provider 负责。这样内网目标（如 `http://10.10.10.205/...`）和 fake-IP DNS 环境都能正常转发给代理。
- **直连回落校验（未配代理或代理失败时）**：校验 scheme、拒绝 `localhost`/`*.localhost` 与非公网 IP 字面量，并**额外做 DNS 解析**，确保解析到的 IP 是公网地址。直接 GET 本身仍跟随系统代理。

> 简言之：配了 fetch 代理时，kkagent 只拦非 http(s) URL，其余防护交给 provider；走直连时才做完整 SSRF 校验。

对接外部 fetch 服务时只需实现上面这一个 POST 端点：入参 `url`，返回 2xx + 抽取后的正文文本。Moonshot 的 `.../v1/fetch` coding fetch 端点与此协议兼容（服务端已做正文抽取）。

### 兼容旧配置

旧的 `[services.moonshot_search]` / `[services.moonshot_fetch]` 仍会被读取一次（用于一次性迁移）：`moonshot_search` 自动补 `/v1/search` 后缀并按 Moonshot 兼容协议处理，api_key 缺失时从 `moonshot_fetch` 兜底复用；`moonshot_fetch` 自动补 `/v1/fetch` 后缀。迁移期间工具输出会附带迁移提示，建议尽快改用 `[services.web_search]` / `[services.web_fetch]`。

### 项目级覆盖（`<workspace>/.kk/config.toml`）

受信任的 workspace 可以放一个 `.kk/config.toml` 覆盖**白名单内的**配置项。文件
不存在 = 完全跟随全局；出现未知顶层段落会直接报错（防止把本应全局生效的安全配置
误写进项目文件）。当前支持：

| 段落 | 覆盖行为 |
|---|---|
| `default_model` | 新会话默认模型别名。**只能引用全局 `[models]` 里已声明的别名**——项目文件不能定义模型或 provider，只能选用 |
| `[services.image_gen]` | 生图后端。整体覆盖全局同名段落（详见下节） |

明确**不可**项目化的：`[providers.*]`（凭据属账号级资源）、`permission` / `sandbox`
（安全边界——clone 陌生仓库不能改变本机的权限模式），以及 `[agent_roles.*]` / `[extensions]` /
`[storage]`（角色白名单、扩展开关与存储后端属于信任边界）。这些写在项目文件里会被拒绝。

`default_model` 示例：

```toml
# <project>/.kk/config.toml
default_model = "oai/mini"   # 必须存在于全局 [models]
```

别名不存在时启动会失败并明确指向 `.kk/config.toml`；文件格式错误时降级为全局配置
并打 warning。

### 生图（`GenerateImage`，`[services.image_gen]`）

`GenerateImage` 按配置 opt-in：全局 `config.toml` 配置 `[services.image_gen]` 对所有
项目启用；项目级 `<workspace>/.kk/config.toml` 的 `[services.image_gen]` 只对该项目
启用并**整体覆盖**全局配置。两者都没配 = 工具完全不注册，零影响。项目覆盖仅在
workspace 受信任时读取（fail closed），文件里出现未知顶层段落会直接报错。

全局 `config.toml`：

```toml
[services.image_gen]
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
model = "gpt-image-2"
timeout_ms = 180000
default_size = "1024x1024"
```

项目级 `<project>/.kk/config.toml`（只写要覆盖的段落，当前仅支持 `[services.image_gen]`）：

```toml
[services.image_gen]
base_url = "http://127.0.0.1:8317/v1"   # 例如 CLIProxyAPI 反代的 Codex 订阅
api_key_env = "CPA_API_KEY"
model = "gpt-image-2"                    # 须在网关的图像模型白名单内，不是对话模型名
```

| 字段 | 说明 |
|---|---|
| `base_url` | endpoint 前缀，实际请求 `POST {base_url}/images/generations`（必填） |
| `api_key` / `api_key_env` | API key；`api_key_env` 指定环境变量名且优先 |
| `model` | 生图模型名，缺省 `gpt-image-2`。注意是图像模型名，不是对话模型名 |
| `timeout_ms` | 请求超时，默认 180000（生图较慢） |
| `default_size` | 默认尺寸，可被工具参数覆盖 |

工具参数：`prompt`（必填）、`size`、`n`（1-4）、`output_path`（相对 workspace 保存，
多图自动加 `-0`/`-1` 后缀）。生成的图片以附件形式回到对话中，vision 模型可直接查看
并继续迭代。`response_format` 同时支持 `b64_json` 与 `url` 两种响应。

## MCP Server

stdio：

```toml
[mcp_servers.filesystem]
type = "stdio"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/absolute/path"]
env = { "LOG_LEVEL" = "warn" }
cwd = "/optional/working/directory"
timeout_ms = 30000
```

远程 HTTP：

```toml
[mcp_servers.remote]
type = "streamable-http"
url = "https://mcp.example.com/mcp"
headers = { "Authorization" = "Bearer ..." }
timeout_ms = 30000

[mcp_servers.remote.oauth]
enabled = true
scopes = ["tools.read", "tools.call"]
client_label = "kkagent"
```

远程类型支持 `sse`、`http` 和 `streamable-http`。OAuth 还可配置 `client_id`、`client_secret`、`redirect_uri`。两种传输都接受 `enabled = false`：不连接该 server，它的工具也不出现。实现方式是在**每次加载配置时**把 `enabled = false` 的名字并入 `disabled_mcp_servers`（与 `/mcp` 面板写的是同一个集合，禁用状态另存于配置目录的 sidecar），所以反过来在 `/mcp` 里重新启用它下一次启动又会被 `config.toml` 关掉——想长期启用就把这一行删掉或改成 `true`。

## 环境变量覆盖

启动时会读取当前工作区的 `.env`，但只导入一份**固定白名单**里的变量，并且不会覆盖父进程已经设置的变量。标准格式为 `KEY=value`。旧版本把 TOML 配置命名为 `.env` 的工作区不会被当成 dotenv 解析，仍可使用 `kkagent --config .env ...`。

白名单（`loader.rs` 的 `recognized_env_key`）连接收范围都比下表的变量少：它**只含** `KKAGENT_DEFAULT_MODEL`、`KKAGENT_QUALITY_MODEL`、`KKAGENT_BALANCE_MODEL`、`KKAGENT_COMPACTION_MODEL`、`KKAGENT_IMAGE_MAX_EDGE_PX`、`KKAGENT_IMAGE_READ_BYTE_BUDGET`、`KKAGENT_WEB_SEARCH_URL`、`KKAGENT_WEB_SEARCH_KEY`、`KKAGENT_WEB_SEARCH_PROVIDER`、`KKAGENT_MOONSHOT_SEARCH_URL`、`KKAGENT_MOONSHOT_SEARCH_KEY`、五家 provider 的 API key（`ANTHROPIC_API_KEY`、`OPENAI_API_KEY`、`KIMI_API_KEY`、`GOOGLE_API_KEY`、`MOONSHOT_API_KEY`），以及 `KIMI_IMAGE_MAX_EDGE_PX`、`KIMI_IMAGE_READ_BYTE_BUDGET`。下表里其余变量（`KKAGENT_HTTP_TOKEN`、`KKAGENT_PERMISSION_MODE`、`KKAGENT_ALLOW_IN_MEMORY_TRANSCRIPTS`、`KKAGENT_PLUGIN_MARKETPLACE_URL`、`KKAGENT_HOME` 等）**只能来自进程环境**，写进工作区 `.env` 会被忽略——这是刻意的：`.env` 在仓库里，不能被仓库内容改写进程级安全配置。

| 环境变量 | 用途 |
|---|---|
| `KKAGENT_HOME` | 整体迁移 kkagent home（配置、sessions、skills、transcript DB）。 |
| `KKAGENT_DEFAULT_MODEL` | 默认模型。 |
| `KKAGENT_QUALITY_MODEL` | 高质量档模型（`quality_model`）。 |
| `KKAGENT_BALANCE_MODEL` | 中间档模型（`balance_model`）。 |
| `KKAGENT_COMPACTION_MODEL` | 压缩摘要专用模型（`compaction_model`）。 |
| `KKAGENT_SUBAGENT_TIMEOUT_SECS` | 同步 `Agent` / `AgentSwarm` 调用的墙钟超时秒数；`0` 禁用。优先于 `[tools] subagent_timeout_secs`。 |
| `KKAGENT_PERMISSION_MODE` | 默认权限模式。 |
| `KKAGENT_PLUGIN_MARKETPLACE_URL` | 覆盖顶层 `plugin_marketplace`（默认市场），指定本地路径、file URL 或 HTTP(S) marketplace JSON。不影响 `plugin_marketplaces`。 |
| `ANTHROPIC_API_KEY`、`OPENAI_API_KEY`、`KIMI_API_KEY`、`GOOGLE_API_KEY` | 对应 Provider 密钥。 |
| `KKAGENT_IMAGE_MAX_EDGE_PX` / `KKAGENT_IMAGE_READ_BYTE_BUDGET`（兼容 `KIMI_IMAGE_*`） | 覆盖 `[image] max_edge_px` / `read_byte_budget`。 |
| `KKAGENT_MOUSE_MODE` | 覆盖顶层 `mouse_mode`（`off`/`none`/`alternate-scroll` 均视为关闭）。 |
| `KKAGENT_MODEL_ID` | `kkagent init` 未传 `--model` 时的默认模型 id。 |
| `KKAGENT_WEB_SEARCH_URL` | 覆盖 `[services.web_search]` 的 `base_url`，并同时读取下述 key / provider 变量。 |
| `KKAGENT_WEB_SEARCH_KEY` | 搜索服务密钥；未设置时回退 `KKAGENT_MOONSHOT_SEARCH_KEY`、`MOONSHOT_API_KEY`。 |
| `KKAGENT_WEB_SEARCH_PROVIDER` | 搜索 provider（`searxng` / `brave` / `custom`）。 |
| `KKAGENT_MOONSHOT_SEARCH_URL` | 旧搜索服务地址，仍映射到已废弃的 `moonshot_search` 做一次性兼容。 |
| `KKAGENT_MOONSHOT_SEARCH_KEY` 或 `MOONSHOT_API_KEY` | 旧搜索服务密钥。 |
| `KKAGENT_HTTP_TOKEN` | Agent Server HTTP/WS Bearer token。 |
| `KKAGENT_HTTP_READ_TOKEN` | 只读 API token。 |
| `KKAGENT_HTTP_WRITE_TOKEN` | read + 非 terminal 写操作 token。 |
| `KKAGENT_HTTP_TERMINAL_TOKEN` | read + terminal token。 |
| `KKAGENT_ALLOW_IN_MEMORY_TRANSCRIPTS` | 显式允许 transcript 非持久化降级；readiness 会保持失败。 |
| `KKAGENT_TRANSCRIPTS_DB` | transcript 数据库路径，优先于 `[storage] transcripts_path`。 |
| `KKAGENT_TELEMETRY_ENDPOINT`、`KKAGENT_TELEMETRY_CLOUD` | 云遥测地址和开关。 |
| `KKAGENT_NOTIFY` | TUI 任务完成提醒：响铃 + `OSC 9` 文本通知（iTerm2 / WezTerm / kitty / Windows Terminal 等会弹出系统通知，内容为 `完成: <用户上一条输入的首行，30 字符内>`；无已发送输入时为 `turn completed`）。设为 `0` 或 `off` 关闭，默认开启。不支持该序列的终端会静默忽略。 |
| `RUST_LOG` | 日志过滤器。 |

完整可复制模板见 [`examples/config.example.toml`](../examples/config.example.toml)。

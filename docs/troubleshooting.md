# 故障排查

## 先收集信息

```bash
kkagent --help
kkagent doctor
kkagent --dump-system-prompt
rustc --version
RUST_LOG=kkagent_core=debug,kkagent_llm=debug \
  kkagent --config ~/.kkagent/config.toml -p "只回复 ok" 2>kkagent-debug.log
```

TUI 问题同时查看 `~/.kkagent/kkagent.log`。分享日志前删除 token、API key、Header、prompt 中的秘密和私有路径。

## 配置与模型

| 现象 | 原因与处理 |
|---|---|
| `Model '...' not found` | `default_model` 与 `[models."..."]` 别名不一致。 |
| Provider 不存在 | `models.*.provider` 没有对应 `[providers.<name>]`。 |
| 配置没生效 | 运行 `kkagent config show` 查看有效值；标准 dotenv 会自动加载，旧 TOML `.env` 需传 `--config .env`。 |
| URL 校验失败 | `base_url` 必须是合法 `http://` 或 `https://` URL。 |
| 401/403 | 检查 API key、OAuth 状态、自定义 Header 和上游 base URL。 |
| 400 / max tokens | 减小 `max_output_size`，校准 context，必要时关闭 thinking。 |
| 400 / reasoning effort | 模型不支持的 effort 等级会被启动校验拦截；若上游仍报错，检查 `support_efforts` 是否与上游实际支持一致，或用 `/effort` 换用较低等级。 |
| `first token timeout` | 上游迟迟不吐首字；调大模型/Provider 的 `first_token_timeout_ms`，或设 `0` 禁用；也可配置 `fallback_model`。 |
| `error decoding response body [kind=decode, kind=timeout]` | 流式读取超时：上游/代理断流或空闲超时。流式请求默认无总超时；若为 Provider 配置了 `request_timeout_ms`，检查是否打满该上限，并排查上游与代理稳定性。错误信息末尾的 `[stream idle_ms=… elapsed_ms=…]` 可用于定位：`idle_ms` 接近逐读空闲上限（默认 180000，可用 provider 级 `read_timeout_ms` 调整）→ 上游静默超过空闲上限（部分网关攒齐 tool call 参数一次性下发、长 thinking 不吐 token、代理断流）；`idle_ms` 很小而 `elapsed_ms` 接近 `request_timeout_ms` → 打满配置的总超时；两者都小 → 上游主动断开连接。 |
| 模型不调用工具 | 加入 `capabilities = ["tool_use"]`，并确认上游支持。 |
| 上下文过长 | `/compact`，开启 `auto_compact`，或降低 `compact_keep_last`。 |
| 项目指令/Skill 没生效 | 在工程目录运行 `kkagent --dump-system-prompt` 查看实际合成的系统提示词，确认 `AGENTS.md`、Skill 目录段是否注入。 |

### 模型密钥环境变量

如果终端里能调用模型，MCP 却返回 HTTP 401，先用 `kk doctor` 检查当前进程能否读取 `api_key_env` 指定的变量。缺失、空白或非 UTF-8 的值会触发提示。终端检查通过，只能说明当前终端启动的进程能读取变量。

例如，kk 配置中的 `[providers.oai]` 使用 `api_key_env = "OAI_API_KEY"` 时，按以下步骤检查 Codex stdio。

1. 确认启动 Codex 的环境已设置并导出 `OAI_API_KEY`。从桌面启动的应用可能没有继承终端配置。无需打印密钥。
2. 在 `~/.codex/config.toml` 已有的服务段中加入 `env_vars`。保留原有命令、参数和其他需要转发的变量。这里只填变量名。

   ```toml
   [mcp_servers.kkagent]
   command = "kk"
   args = ["mcp", "serve"]
   env_vars = ["OAI_API_KEY"]
   ```

3. 等正在执行的任务结束，运行 `kk server stop`，然后重启 Codex 并重试。MCP 可能复用已启动的后台服务，旧进程不会自动继承新环境。若手动启动后台服务，也要给它设置同一变量。

工作目录下的标准 `.env` 只加载允许列表中的变量，例如 `OPENAI_API_KEY`。自定义名称 `OAI_API_KEY` 不在列表中。避免把密钥写进项目文件。若变量已生效仍收到 401，检查密钥是否过期、是否匹配上游地址和账号。

## 工具

| 现象 | 原因与处理 |
|---|---|
| 写文件一直询问 | 当前是 `manual`；批准、添加精确规则或切换 `yolo`。 |
| Write/Edit 被拒绝 | 检查 Plan 模式、工作区边界和敏感文件策略。 |
| Bash 被硬阻断 | 命令被判为破坏性；改成可恢复的明确操作，不能靠 `auto` 绕过。 |
| Bash 超时但还在跑 | 可能已转后台；查看 `/tasks` 并按 ID stop。 |
| Grep 没有结果 | 检查 pattern、glob、工作目录和敏感/忽略路径。 |
| Web 搜索不可用 | 配置 `[services.web_search]`（provider / base_url / api_key_env），协议要求见[配置参考](configuration.md#服务)。 |
| 本地搜索/抓取服务连不上 | 多为系统代理劫持了 loopback / 私网请求（`http_proxy` 对 `127.0.0.1` 生效）；默认 `proxy = "auto"` 会自动绕过，仍失败可显式设 `proxy = "none"`，或检查 `NO_PROXY`，详见[代理策略](configuration.md#代理策略proxy)。 |
| Web fetch 拒绝地址 | 直连 GET 命中 SSRF/私网保护。若已配置 `[services.web_fetch]`，内网目标应由 provider 抓取；直连回落仍会拦截非公网地址。 |

## Server 与 SDK

| 现象 | 原因与处理 |
|---|---|
| HTTP `401` | Bearer token 与 Server 启动 token 不一致。 |
| HTTP `403` | token scope 不足，或 fs write / terminal API 未通过启动参数开启。 |
| HTTP `429` | 当前 token 达到每分钟请求限制；降低频率或调整 `--http-rate-limit`。 |
| 连接旧会话 | 检查 `--resume`、`--connect` 和仍运行的 Server。 |
| `server.sock` 连不上 | 确认无进程监听后再删除残留 endpoint 并重启。 |
| POST 后没有最终文本 | POST 只提交任务；连接 WS，并按 `session_id` 等事件。 |
| WS 断线后缺事件 | 事件流不保证重放；重新读取 session/snapshot。 |
| fs/terminal 返回 400 | 路径不可信、cwd 不存在或命令创建失败。 |
| terminal `429` | 删除已完成 terminal，降低并发。 |
| `/ready` 返回 503 | 检查 transcript DB；显式内存降级模式始终不进入 ready。 |

## ACP、MCP、Hooks

| 现象 | 原因与处理 |
|---|---|
| ACP JSON 解析失败 | stdout 被污染；日志只能写 stderr，并确保一行一个 frame。 |
| MCP stdio 启动失败 | 检查 PATH、args、env 和 `timeout_ms`。 |
| 远程 MCP 失败 | 检查 URL、TLS、headers、OAuth scope 和代理。 |
| 没有 MCP 工具 | 查看 `/mcp`，确认初始化和 tools/list 成功。 |
| Hook 没触发 | 检查事件名、JSON、可执行权限和发现路径。 |
| pre-tool 被阻断 | Hook 非零退出或返回 `block: true`；查看日志。 |

仍无法定位时，准备不含密钥的最小配置、最小仓库、完整命令、退出码、平台/架构、相关日志和稳定复现步骤，再判断问题属于配置、Provider、流解析、权限、工具还是前端。

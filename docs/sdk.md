# Agent SDK（`kkagent-sdk`）

把 kkagent 的 agent loop 当作库用：接入方自己定义工具、自己配模型，拿到收发的循环、上下文管理和审批。

```text
你的程序                      ← 会话记录、权限、数据库都在这一侧，路径由你定
   │  依赖 kkagent-sdk
   ▼
Agent loop（模型调用 → 工具调用 → 工具结果 → 下一轮）      ← 核心
   ├── 上下文投影 / token 计数 / 自动压缩
   ├── 审批回调（决定权在你的闭包里）
   ├── 你的工具            ← 你实现，不含任何内置工具
   └── 可选模块            ← 用不用你说了算：`session_store`（存对话）、`audit_log`、`data_dir`
```

## 核心与外围

SDK **只提供核心**：agent loop、模型调用、上下文管理（含压缩）。会话记录、权限、数据库这些都算外围，**由使用者自己管**；
SDK 能帮忙的部分做成**可选模块**，不开就不存在。默认情况下 SDK 不写任何文件、不开任何数据库、不读 `~/.kkagent`，
一个普通对话对磁盘零影响（有测试覆盖：`tests/no_footprint.rs`）。

| 外围 | 默认 | 你自己管 | 可选模块 | 路径 |
|---|---|---|---|---|
| 会话记录 | 只在内存里 | `messages()` → 自己落库；`restore_messages()` 接着聊 | `session_store(...)`：对话自动存进你给的 store，`Agent::resume(id)` 恢复 | 你选后端：`MemoryStore`、`storage::sqlite_store(path)`（需 `sqlite` feature）、或自己实现 `SessionStore` |
| 权限 | 每个对话独立；`ApproveAlways` 只在该对话内有效，不落盘 | 你的 `ApprovalHandler` 决定每次调用；想跨会话记住就在闭包里自己存 | —— | —— |
| 数据库 | 不开，也不编进来 | 用你自己的，实现 `SessionStore` 即可 | `storage::sqlite_store(path)`（`sqlite` feature，默认关） | 你给的那个文件（SQLite 的 `-wal`/`-shm` 在它旁边） |
| 审计日志 | 不写 | 自己在审批闭包里记 | `audit_log(path)` | 你给的文件 |
| 临时文件 | 不创建 | —— | `data_dir(dir)` 指定位置 | `<dir>/scratch/…`，按需创建，对话销毁时删除 |

「临时文件」只有编辑文件前的快照、超大工具输出这类场景才会用到；纯聊天和只带你自己工具的 agent 一个文件都不会写。

### 数据库是可拆的

存储全部藏在 trait 后面，SQLite 只是其中一个实现，而且是**可选的 cargo feature**，默认关：

| 抽象 | 管什么 | 内置实现 |
|---|---|---|
| `SessionStore` | 会话与消息 | `MemoryStore`；`SqliteSessionStore`（`sqlite`） |
| `ToolResultSink` | 超大工具输出落盘后的登记 | `TranscriptDb`（`sqlite`） |
| `UsageSink` | 每次模型调用的 token 用量 | `UsageStore`（`sqlite`） |
| `SubagentStore` | 后台子 Agent 的断点记录 | `SqliteSubagentStore`（`sqlite`） |

`kkagent-core`、`kkagent-protocol`、`kkagent-sdk` 各有一个 `sqlite` feature（都是默认关）；只有产品 crate（`kkagent` CLI、`kkagent-rpc`）把它打开。结果是：

- `kkagent-sdk` 和 `kkagent-ffi` 的依赖树里**没有** `rusqlite` / `libsqlite3-sys`，不用为目标平台交叉编译 C 数据库。`scripts/check-portable-core.sh`（CI 每次都跑，`make check-portable-core`）检查这一点，并在这个配置下构建、跑 C ABI 的测试。
- 要在 SDK 里用 SQLite 文件：`kkagent-sdk = { …, features = ["sqlite"] }`，然后 `storage::sqlite_store(path)`。
- 平台没有 SQLite（或你已有自己的数据库）：实现 `SessionStore`，用 `storage::conformance` 验证；核心不需要知道后面是什么。

### 其余可选部分：cargo feature 一览

不只是数据库。凡是要原生代码、网络库或重依赖的部分，都是 feature，**只开你要的**：

| feature（crate） | 默认 | 内容 | 关掉后 |
|---|---|---|---|
| `http`（`kkagent-sdk` / `kkagent-ffi`） | 开 | 内置 HTTPS 客户端（reqwest + rustls/`ring`），模型调用走它 | 编译进来的网络库、TLS、C 工具链都没有；**必须自己装 `HttpTransport`**（见下） |
| `image`（`kkagent-sdk` / `kkagent-ffi`） | 开 | 图片解码、缩放、重新压缩（视觉输入、`ReadMediaFile`） | 已在大小限制内的 PNG/JPEG/GIF/WebP 原样透传，需要缩放的报错并说明原因 |
| `sqlite`（`kkagent-sdk`） | 关 | SQLite 版会话、用量、导出 | 见上节 |
| `mcp`、`zip`、`web`（`kkagent-core`） | 关（SDK 不开） | MCP 服务器连接、插件压缩包与导出包、`Web` / 图片生成工具 | 配置类型还在，对应功能报错或不注册；`mcp` 未开时插件里的 MCP server 只打一条警告 |

`--no-default-features` 就是**可移植档**：`kkagent-sdk` 的依赖树 162 个 crate，全是纯 Rust，没有 `rusqlite`、reqwest、rustls/`ring`、`aws-lc`、cmake、rmcp、zip、image。`scripts/check-portable-core.sh`（CI 每次都跑，`make check-portable-core`）逐个 crate 检查两个档的依赖树，并分别构建、跑 C ABI 测试。

### 自带网络层（`HttpTransport`）

可移植档下模型客户端没有自己的网络栈；宿主也可能想让请求走 `URLSession` / `OkHttp` / 公司代理。装一个传输就行：
库负责拼请求、解析 SSE 流、重试和错误分类，宿主只管把字节送出去、把字节送回来。

```rust
use kkagent_sdk::llm::{HttpRequest, HttpResponse, HttpTransport, TransportError};

struct Mine;

#[async_trait::async_trait]
impl HttpTransport for Mine {
    async fn post(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
        // request.url / request.headers / request.body / request.timeouts
        // 返回状态码、响应头和一个流式的 body（`Stream<Item = Result<Bytes, TransportError>>`）
        todo!()
    }
}

// 进程级，调用时读取；装了它，内置客户端就不再被用到
kkagent_sdk::set_http_transport(Some(std::sync::Arc::new(Mine)));
```

- 状态码要如实返回：401/403 等会被当作不可重试的错误立即失败，429/5xx 才重试；错误体（至多约 16 KiB）会进入错误信息。
- 授权头等凭据在 `HeaderMap` 里已标记为 sensitive，不要打日志。
- 响应体要**边到边送**，不要攒完再给，否则看不到流式输出。

C ABI 的对应物是 `kk_set_http_transport`（头文件里「Host HTTP transport」一节）：一个同步回调，在库的工作线程上执行，
用 `kk_http_response_start` / `kk_http_response_chunk` / `kk_http_response_fail` 回送状态、响应体分片和失败原因；
`kk_http_response_chunk` 返回 `KK_ERR_CANCELLED` 表示库已不再需要这次响应（回合被中断），应终止请求并返回。
`crates/kkagent-ffi/tests/transport.rs` 是完整的使用示例（不开 `http` 也能跑）。

### 剩下的原生代码

可移植档里没有。默认档（`http` 开）只多一个 TLS 库 `ring`（需要 C 编译器，不需要 cmake / NASM）。
产品（`kkagent` CLI）连接 MCP 服务器时用的 rmcp 也已统一到 `ring`，`aws-lc` 不再出现在任何 crate 的依赖树里。

> 没拆成 feature 的两块：ACP（`kkagent-acp`）和 Bash/沙箱工具。它们是纯 Rust（`walkdir`、`which`、`libc`），没有原生依赖，在任何平台都能编译；
> SDK 本来就不注册它们，也不会启动外部进程，所以拆它们换不来可移植性，只会在 `kkagent-core` 里加上大量 `cfg`。

## 它给你什么

| 能力 | 说明 |
|---|---|
| agent loop | 多轮模型调用、并行工具执行（按文件访问冲突调度）、跨轮去重、步数上限 |
| 收与发 | 流式文本/思考增量、工具调用与结果、重试、用量、压缩通知 |
| 上下文管理 | 消息投影、token 计数（实测/估算）、超预算自动压缩、窗口占用查询、主动压缩 |
| 交互 | 审批回调、中断（Esc 语义）、模型提问与回答 |
| 会话 | 消息历史（可保存、可恢复）、`AGENTS.md` 可选加载 |
| 隔离 | 不读写 `~/.kkagent`，默认零落盘；会话记录、权限、数据库由你管，可选模块的路径由你指定（见「核心与外围」） |

## 它不给你什么（由你决定）

- **工具**：一个内置工具都不注册。要文件读写、Shell、TodoList，自己实现 `Tool` 或用 `kkagent-tools` 里的实现自行注册。
- **界面**：没有 TUI、没有 RPC/HTTP server、没有 slash command。
- **MCP / 插件 / 子 Agent / Goal 模式**：这些是 kkagent 产品层的装配，SDK 不碰。
- **人设**：`system_prompt` 由你给；不给则用 `DEFAULT_SYSTEM_PROMPT`，一段很短、不提任何工具名的中性提示（它不是编程助手，也不会让模型去找它没有的 Read/Grep）。无论哪种，后面都会附上工作区说明。

## 最小例子

```toml
[dependencies]
kkagent-sdk = { path = "../kkagent/crates/kkagent-sdk" }   # 或 git 依赖
tokio = { version = "1", features = ["full"] }
async-trait = "0.1"
serde_json = "1"
```

```rust
use std::sync::Arc;
use async_trait::async_trait;
use kkagent_sdk::{
    schema, Agent, ModelBuilder, ModelSpec, PermissionMode, ProviderSpec,
    Tool, ToolContext, ToolOutput,
};
use serde_json::Value;

struct WordCount;

#[async_trait]
impl Tool for WordCount {
    fn name(&self) -> &str { "word_count" }
    fn description(&self) -> &str { "Count the words in a text." }
    fn read_only(&self) -> bool { true }
    fn parameters_schema(&self) -> Value {
        schema!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"]
        })
    }
    async fn execute(&self, input: Value, _ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
        let text = input.get("text").and_then(Value::as_str).unwrap_or_default();
        Ok(ToolOutput::success(format!("{} words", text.split_whitespace().count())))
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = ModelBuilder::new()
        .provider(ProviderSpec::new("openai", "openai", std::env::var("OPENAI_API_KEY")?))
        .model(
            ModelSpec::new("gpt", "openai", "gpt-4o-mini")
                .with_context_window(128_000)
                .with_max_output(4_096)
                .with_capabilities(["tool_use"]),
        )
        .build()?;

    let agent = Agent::builder(config)
        .working_dir(".")
        .tool(Arc::new(WordCount))
        .permission_mode(PermissionMode::Auto)
        .system_prompt("You are a terse assistant. Use tools instead of guessing.")
        .build()
        .await?;

    let mut conversation = agent.conversation();
    let output = conversation
        .send_with("How many words are in 'the quick brown fox'?", |event| {
            if let kkagent_sdk::Event::Text(chunk) = event {
                print!("{chunk}");
            }
        })
        .await?;

    println!("\n\ntools used: {}", output.tool_calls.len());
    Ok(())
}
```

完整可运行版本见 [`crates/kkagent-sdk/examples/custom_tools.rs`](../crates/kkagent-sdk/examples/custom_tools.rs)。

## 核心概念

### `ModelBuilder`

把 provider 和模型写成结构体，产出 `AppConfig`：

```rust
let config = ModelBuilder::new()
    .provider(ProviderSpec::new("gateway", "openai", key).with_base_url("https://..."))
    .model(ModelSpec::new("fast", "gateway", "gpt-4o-mini")
        .with_context_window(128_000)
        .with_capabilities(["tool_use"]))
    .default_model("fast")
    .build()?;
```

- `provider_type` 用 `anthropic` / `openai` / `openai-responses` / `google` / `kimi`。
- 非 HTTP 的自定义 provider：见下面「自定义模型客户端」。
- `with_context_window` 决定自动压缩的触发点，**请务必设置**。不设时循环按 200 000 假定窗口：小窗口模型会撞上请求过长，大窗口模型会压得过早；`ContextUsage::window_declared` 会告诉你当前用的是假定值。

### 自定义模型客户端

模型不走 HTTP（本机推理、公司内部网关、测试替身）时，实现 `kkagent_sdk::llm::LlmProvider` 并注册一个类型名：

```rust
use kkagent_sdk::llm::{LlmProvider, LlmRequest, StreamEvent};
use tokio::sync::mpsc::Sender;

struct Local;

#[async_trait::async_trait]
impl LlmProvider for Local {
    async fn stream_chat(&self, request: LlmRequest, tx: Sender<StreamEvent>) -> anyhow::Result<()> {
        let _ = tx.send(StreamEvent::TextDelta("hello".into())).await;
        let _ = tx.send(StreamEvent::MessageEnd {
            usage: Default::default(),
            stop_reason: Some("end_turn".into()),
        }).await;
        Ok(())
    }
}

// 必须在 ModelBuilder::build() 之前注册
kkagent_sdk::register_provider(
    "local",
    std::sync::Arc::new(|_settings, _model| Ok(Box::new(Local) as Box<dyn LlmProvider>)),
)?;

let config = ModelBuilder::new()
    .provider(ProviderSpec::keyless("mine", "local"))
    .model(ModelSpec::new("m", "mine", "any-id").with_capabilities(["tool_use"]))
    .build()?;
```

- `register_provider` 同时登记模型客户端工厂和配置校验；只登记其中一个，`build()` 会报 `unsupported type`。
- 类型名进程内全局生效，不能覆盖内置类型（`anthropic` / `openai` / …）。
- 未注册的类型名仍会在 `build()` 时报错，拼写错误不会拖到运行时。

### `Agent` 与 `Conversation`

- `Agent` 持有模型配置、工具注册表和权限链，可重复使用。
- `Conversation` 是一条独立的消息历史，也有自己的权限状态：一个 conversation 里的 `ApproveAlways` 不会带到另一个。`agent.conversation()` 每次开一条新的。
- `send` 返回 `TurnOutput`（文本、思考、工具调用记录、错误、是否中断）。
- `send_with` 额外把每个 `Event` 交给回调，用于边运行边渲染。
- 一轮**失败**（重试耗尽、key 无效……）时 `send` / `send_with` 返回 `Err`，失败前产生的内容已经通过 `on_event` 交付 —— 要保留部分输出就用 `send_with`。
- `set_model` 可在下一轮换模型；`usage()` 返回累计 token。
- `messages()` / `restore_messages()` 保存与恢复历史，见下面「保存与恢复」。

### 工具

实现 `kkagent_sdk::Tool`：

| 方法 | 作用 |
|---|---|
| `name` / `description` / `parameters_schema` | 给模型看的定义 |
| `execute(input, ctx)` | 实际执行；`ctx.working_dir`、`ctx.interrupted` 可用 |
| `read_only` | 声明只读；只读工具在 manual 模式下不需要审批 |
| `accesses`（可选） | 声明文件访问范围，供并行调度判断冲突 |

名字必须唯一，重复会在 `build()` 时报错。

### 审批

`PermissionMode::Manual`（默认）下，需要审批的调用会走你装的处理函数：

```rust
use kkagent_sdk::{ApprovalHandler, ApprovalOutcome};

struct Ask;

#[async_trait::async_trait]
impl ApprovalHandler for Ask {
    async fn approve(&self, request: &kkagent_sdk::ApprovalRequest) -> ApprovalOutcome {
        // 弹窗、审计、按工具白名单放行……
        ApprovalOutcome::Approve
    }
}
```

不装处理函数时，所有需要审批的调用都会被拒绝，并给模型一条可读的说明。

`ApprovalOutcome`：`Approve`（只放行**这一次调用**）、`ApproveAlways`（本会话同类）、`Reject(reason)`、`Cancel`（中止本轮）。

`Approve` 的范围就是被问到的那一次调用：同一轮里模型随后再调同一个工具（哪怕参数不同），处理函数会再被问一次。
同一步里并行的多个调用也是各问各的，批准一个不会连带放行另一个。

### 事件

```rust
pub enum Event {
    Text(String),                 // 助手可见文本增量
    Thinking(String),             // 思考增量（模型支持时）
    ToolCall { id, name, input },
    ToolResult { id, name, output, is_error },
    Interrupted,
    Compacted { dropped_messages },
    Usage(TokenUsage),
    Retrying { attempt, reason, wait_seconds },
    TurnEnd,
    Error(String),
}
```

### 一轮进行中能做什么

`send` 期间，`Conversation` 在被这一轮使用。从事件回调里（或别的线程，经 FFI / Swift）能用的只有：

- `interruptor()` 取得的 `Interruptor`（中断）
- `answerer()` 取得的 `Answerer`（回答模型提问）

读取历史、用量、上下文占用，以及 `set_model` / `compact`，要等一轮结束后再调。C ABI 和 Swift 层对此是**显式的**：
一轮进行中调用它们不会等锁，而是立即返回 NULL / `KK_ERR_BUSY`（Swift：`usage()` / `messages()` / `contextUsage()`
返回 `nil`，`setModel` / `compact` 抛 `.busy`）。进行中要看用量，用事件流里的 `Event::Usage`。

### 中断

```rust
let interruptor = conversation.interruptor();
tokio::spawn(async move { interruptor.interrupt(); });
conversation.send_with(...).await?;
```

### 隔离性

嵌入的 agent 不碰 `~/.kkagent`，默认也不写任何别的地方：

- **权限**：每个 `Conversation` 用独立的权限链，不读 CLI 用户保存的 `permissions.toml`（工具名可能撞名），`ApproveAlways` 也不写回去、不带到别的 conversation。
- **会话**：记录只在内存里，不建会话目录、不写 `state.json`、不写撤销日志。要存，用 `messages()` 或可选的 `session_store`。
- **审计**：默认**不写**。`audit_log(path)` 指定一个文件才写。
- **临时文件**：`data_dir(path)` 决定临时文件放哪（`<path>/scratch/…`，不设则是系统临时目录下的 `kkagent-embedded`）。按需创建，`Conversation` 销毁时连同空的父目录一起删。**移动端建议设置**。
- **没有「持久化会话」开关**：旧的 `persist_sessions` 只存元数据、不存消息，已移除；FFI 里传 `"persist_sessions": true` 会直接报错而不是悄悄忽略。

`KKAGENT_HOME` 会改变库默认找的位置，但这些默认路径本来就不被嵌入的 agent 使用；集成测试把 `HOME`、`TMPDIR`、`KKAGENT_HOME` 都指到空目录并预置了「总是允许」规则，跑完整个对话（含工具审批、压缩、恢复）后断言这些目录仍然是空的（`tests/no_footprint.rs`），`tests/embedding.rs` 验证预置的权限规则既没被读也没被改。

### 保存与恢复

```rust
let saved = serde_json::to_string(conversation.messages())?;   // 自己落库
// ……进程重启后
let mut resumed = agent.conversation();
resumed.restore_messages(serde_json::from_str(&saved)?);
resumed.send("接着说").await?;
```

历史按原样放回去：保存的内容应停在一次完整交互后（没有等着结果的 assistant 工具调用）。恢复后第一次请求会重新实测 token，历史已经塞满窗口时会先压缩。

### 可选模块：`session_store`

不想自己搬运 `messages()` 时，可以把对话交给一个 `SessionStore`。SDK 不自带落盘位置，后端和路径都由你选：

```rust
use kkagent_sdk::storage::{self, SessionStore};

// 后端三选一：
let store = storage::sqlite_store("/path/you/choose/sessions.db")?;     // 一个 SQLite 文件（需要 `sqlite` feature）
// let store: Arc<dyn SessionStore> = Arc::new(storage::MemoryStore::new()); // 进程内
// let store: Arc<dyn SessionStore> = Arc::new(MyDbStore::new(pool));        // 你自己的数据库

let agent = Agent::builder(config).session_store(store).build().await?;

let mut chat = agent.conversation_with_id("order-42");   // id 是你的记录的主键
chat.send("hi").await?;                                   // 首条消息时在 store 里建会话，之后每条消息写一次

// ……重启后
let mut chat = agent.resume("order-42").await?;           // 历史从 store 里读回来
chat.send("接着说").await?;
```

- 写 store 失败不会中断这一轮（历史还在内存里），而是放进 `TurnOutput::store_error`，下一轮会重试；store 一开始就不可用、或 `conversation_with_id` 的 id 已存在，则 `send` 直接返回 `Err`，不会去调模型。
- 压缩前，loop 会先把压缩前的完整记录复制成一个归档会话 `<id>::compact-<n>`（`list_sessions` 不显示归档会话），被摘要掉的内容不会丢。
- 自己实现 `SessionStore` 时，用 `storage::conformance` 里的契约测试验证。
- 这个模块只管对话记录：权限和审计不在其中。

### 重试

模型调用失败时按 `max_attempts_per_step`（默认 10）和 `retry_base_delay`（默认 1 秒，指数退避）重试。重试也没用的错误 —— HTTP 400/401/403/404/405/410/422，也就是 key 无效、请求被拒 —— **立即失败**，不会按退避白等；429、5xx 和网络错误才重试。

### 进程级全局状态

- `register_provider` 注册的类型名在整个进程内生效：同进程里的两个 `Agent` 看得到彼此注册的类型，类型名冲突会报错。需要多个互不相干的自定义 provider 时，给类型名带上唯一前缀。
- `KKAGENT_HOME` / `kkagent_config` 的配置目录覆盖也是进程级的。SDK 的对话不读写它们（见「隔离性」，有测试覆盖），但如果你同时在进程里用了 kkagent 的其它部分，注意这一点。

## 与 kkagent 产品的关系

同一个 loop，两种装配：

| | kkagent CLI | kkagent-sdk |
|---|---|---|
| 工具 | 内置 Read/Write/Bash/MCP/子 Agent… | 只有你注册的 |
| 前端 | TUI / RPC / HTTP / ACP | 无，你自己画 |
| 会话存储 | `~/.kkagent` 下的 SQLite + session 目录 | 默认只在内存；要存用 `messages()` 或可选的 `session_store`，位置由你定 |
| 权限状态 | `~/.kkagent/permissions.toml`，跨会话 | 每个 conversation 独立，不读不写；跨会话记忆由你的审批闭包负责 |
| 审计日志 | 写 `~/.kkagent` | 默认不写；`audit_log(path)` 指定文件 |
| 人设与项目指令 | 内置默认 + `AGENTS.md` | 你给的 prompt（默认是中性提示）；`AGENTS.md` 要 `load_project_instructions(true)` 才读 |
| 审批 | TUI 弹窗 | 你的回调 |

## 上下文与压缩

自动压缩默认开启：下一次请求到窗口的 85%，或距窗口不足给回复预留的 50k tokens 时，循环在发请求**之前**先压缩一次。可以关掉自己控制，也可以随时主动压缩：

```rust
// 关掉自动压缩
let agent = Agent::builder(config)
    .compaction(CompactionPolicy::manual_only())
    .build().await?;

// 看窗口占用（不调模型，可每轮后刷新）
let usage = conversation.context_usage();
println!("{:?} (window declared: {})", usage.fill_ratio(), usage.window_declared);

// 主动压缩，instruction 控制摘要保留什么
let report = conversation.compact(Some("保留失败的测试名")).await?;
```

细调：`CompactionPolicy::default().with_trigger_ratio(0.7).with_reserved_output(16_000)`。

`context_usage()` 用循环自己的口径：**下一次请求**的大小（系统提示 + 工具 schema + 历史，取估算与 provider 上次实测的较大者）对比压缩判断用的窗口，所以它和自动压缩的触发点同步移动。`compact()` 走的是循环自己的压缩路径（同一个摘要模型、同样的善后），手动压缩后对话处于循环期望的状态；压缩过程中产生的状态事件不会漏进下一轮。

## 模型提问

SDK 默认不给模型任何内置工具，包括提问。要让模型能向用户提问，开 `enable_questions(true)`；模型调用 `AskUserQuestion` 时会产生 `Event::QuestionAsked`，用 `Answerer` 回答（自己注册了同名工具会在 `build()` 时报明确的错误）：

```rust
let answerer = conversation.answerer();   // 先取句柄，可在别的线程用
// ... 收到 Event::QuestionAsked { question_id, .. } 后
answerer.answer(question_id, vec!["a".into()], None);
```

`auto` 模式会拒绝 `AskUserQuestion`（自主运行的 agent 没人在旁边回答）；要提问用 `Manual`。

## 其他语言

Swift / Objective-C / iOS 用 [`sdk/swift`](../sdk/swift/README.md)：C ABI（`crates/kkagent-ffi`）
直接链接进 App，不需要子进程，也不需要 Rust 工具链进入 Xcode 构建。

```bash
./scripts/build-swift.sh        # 构建并暂存静态库
cd sdk/swift && swift test
```

其他语言可以直接用 `crates/kkagent-ffi/include/kkagent_ffi.h`：头文件是自描述的，边界上只有
C 字符串和 JSON。几点值得知道：

- 没有内置 HTTP 客户端的构建（`--no-default-features`）必须先 `kk_set_http_transport`，否则模型调用会报 `no HTTP transport`；见「自带网络层」。
- `options_json` 支持 `data_dir`、`audit_log`、`enable_questions`、`max_attempts_per_step`、`retry_base_delay_seconds`、`compaction`，与 Rust 构建器对应；会话记录由宿主自己管：`kk_conversation_messages` 取、`kk_conversation_restore_messages` 放回（`session_store` 是 Rust 侧的可选模块，C ABI 暂不暴露）。
- 工具回调在库的专用线程上执行（不占 async 运行时的工作线程），回调的返回值用 `kk_result_ok` / `kk_result_err` 构造，**归库所有、不要 free**。
- `kk_conversation_context_usage` 的 `max_tokens` 永远是数字，`window_declared` 说明它是真实窗口还是假定值。

## 验证

```bash
cargo test -p kkagent-sdk          # 含 tests/embedding.rs、tests/no_footprint.rs：隔离、零落盘、恢复、session_store、窗口占用、重试
cargo test -p kkagent-ffi          # C ABI 层，含工具/审批回环、宿主传输（不含 SQLite 的配置）
make check-portable-core           # SDK / C ABI 在默认档和 --no-default-features 档下的依赖树、构建与测试
cargo run -p kkagent-sdk --example custom_tools   # 需 KKAGENT_SDK_BASE_URL / API_KEY / MODEL
```

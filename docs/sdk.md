# Agent SDK（`kkagent-sdk`）

把 kkagent 的 agent loop 当作库用：接入方自己定义工具、自己配模型，拿到收发的循环、上下文管理和审批。

```text
你的程序
   │  依赖 kkagent-sdk
   ▼
Agent loop（模型调用 → 工具调用 → 工具结果 → 下一轮）
   ├── 上下文投影 / token 计数 / 自动压缩
   ├── 权限链与审批回调
   └── 你的工具            ← 你实现，不含任何内置工具
```

## 它给你什么

| 能力 | 说明 |
|---|---|
| agent loop | 多轮模型调用、并行工具执行（按文件访问冲突调度）、跨轮去重、步数上限 |
| 收与发 | 流式文本/思考增量、工具调用与结果、重试、用量、压缩通知 |
| 上下文管理 | 消息投影、token 计数（实测/估算）、超预算自动压缩、压缩前归档 |
| 交互 | 审批回调、中断（Esc 语义）、模型提问与回答 |
| 会话 | 消息历史、turn 检查点、`AGENTS.md` 可选加载 |

## 它不给你什么（由你决定）

- **工具**：一个内置工具都不注册。要文件读写、Shell、TodoList，自己实现 `Tool` 或用 `kkagent-tools` 里的实现自行注册。
- **界面**：没有 TUI、没有 RPC/HTTP server、没有 slash command。
- **MCP / 插件 / 子 Agent / Goal 模式**：这些是 kkagent 产品层的装配，SDK 不碰。
- **默认人设**：`system_prompt` 由你给；不给则用内置默认提示词。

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
- `with_context_window` 决定自动压缩的触发点；不设则不压缩。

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
- `Conversation` 是一条独立的消息历史。`agent.conversation()` 每次开一条新的。
- `send` 返回 `TurnOutput`（文本、思考、工具调用记录、错误、是否中断）。
- `send_with` 额外把每个 `Event` 交给回调，用于边运行边渲染。
- `set_model` 可在下一轮换模型；`usage()` 返回累计 token。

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

默认 `persist_sessions(false)`：会话目录建在系统临时目录，不进 `~/.kkagent` 的 session store，`Conversation` 析构时删除。要用 kkagent 的会话存储（例如希望 `kk` CLI 能 resume）才开 `persist_sessions(true)`。

## 与 kkagent 产品的关系

同一个 loop，两种装配：

| | kkagent CLI | kkagent-sdk |
|---|---|---|
| 工具 | 内置 Read/Write/Bash/MCP/子 Agent… | 只有你注册的 |
| 前端 | TUI / RPC / HTTP / ACP | 无，你自己画 |
| 会话存储 | SQLite + session 目录 | 临时目录，默认不落库 |
| 人设与项目指令 | 内置默认 + `AGENTS.md` | 你给的 prompt；`AGENTS.md` 默认不读 |
| 审批 | TUI 弹窗 | 你的回调 |

## 上下文与压缩

自动压缩默认开启（窗口 85% 触发，92% 硬拦）。可以关掉自己控制，也可以随时主动压缩：

```rust
// 关掉自动压缩
let agent = Agent::builder(config)
    .compaction(CompactionPolicy::manual_only())
    .build().await?;

// 看窗口占用（不调模型，可每轮后刷新）
let usage = conversation.context_usage();
println!("{:?}", usage.fill_ratio());

// 主动压缩，instruction 控制摘要保留什么
let report = conversation.compact(Some("保留失败的测试名")).await?;
```

细调：`CompactionPolicy::default().with_trigger_ratio(0.7).with_reserved_output(16_000)`。

## 模型提问

模型调用 `AskUserQuestion` 时会产生 `Event::QuestionAsked`，用 `Answerer` 回答：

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
C 字符串和 JSON。

## 验证

```bash
cargo test -p kkagent-sdk
cargo test -p kkagent-ffi          # C ABI 层，含工具/审批回环
cargo run -p kkagent-sdk --example custom_tools   # 需 KKAGENT_SDK_BASE_URL / API_KEY / MODEL
```

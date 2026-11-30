# KKAgent Swift 包

Swift / Objective-C / iOS 应用使用 kkagent agent loop 的入口。它是 [`kkagent-sdk`](../../crates/kkagent-sdk) 的 C ABI 包装：工具和模型都由你的 App 提供，kkagent 负责 agent loop、上下文管理与审批。

```text
你的 Swift App
   │  KKAgent（Swift 封装：async/await、类型化事件）
   ▼
kkagent-ffi（C ABI，静态库，链接进 App）
   │
   ▼
agent loop ── 上下文投影 / token 计数 / 自动压缩 / 权限链
   │
   └── 你的工具（Swift 闭包）
```

因为库直接链接进 App，**iOS 可用** —— 不需要子进程，也不需要 Rust 工具链进入 Xcode 构建。

## 为什么不是 SwiftPM 自动构建

SwiftPM 不会替你编译 Rust。静态库由仓库根目录的脚本构建并暂存：

```bash
./scripts/build-swift.sh              # 只构建本机架构（最快）
./scripts/build-swift.sh --ios        # iOS 真机 + 模拟器
./scripts/build-swift.sh --all-apple  # macOS (arm64+x86_64) + iOS
```

产物在 `sdk/swift/Vendor/`（已 gitignore，按需重新生成）。

## 用法

```swift
import KKAgent

let agent = try KKAgent(
    models: ModelConfig(
        providers: [
            ProviderSpec(name: "openai", kind: .openai, apiKey: apiKey)
        ],
        models: [
            ModelSpec(
                alias: "gpt",
                provider: "openai",
                model: "gpt-4o-mini",
                maxContextSize: 128_000   // 决定自动压缩触发点；不设则不压缩
            )
        ]
    ),
    tools: [
        ToolDefinition(
            name: "now_time",
            description: "Return the current timestamp.",
            readOnly: true
        ) { _ in
            ISO8601DateFormatter().string(from: Date())
        }
    ],
    options: AgentOptions(permissionMode: .auto)
)

let conversation = agent.newConversation()
let answer = try await conversation.send("现在几点？")
```

流式渲染：

```swift
for await event in conversation.stream("讲个故事") {
    switch event {
    case .text(let chunk):      print(chunk, terminator: "")
    case .toolCall(let name, let input, _): print("\n[tool] \(name)")
    case .error(let message):   print("\nerror: \(message)")
    default: break
    }
}
```

中断（`send` 挂起而不是阻塞，所以另起 task 调 `interrupt()` 有效）：

```swift
let conversation = agent.newConversation()
Task {
    try? await Task.sleep(for: .seconds(5))
    conversation.interrupt()
}
let answer = try await conversation.send("慢慢想")
```

## 上下文与压缩

自动压缩默认开启：上下文到模型窗口的 85% 时循环自己压缩，92% 时拒绝下一次请求直到压缩成功。

```swift
// 关掉自动压缩，改为自己决定时机
let agent = try KKAgent(
    models: config,
    options: AgentOptions(compaction: .manualOnly)
)

// 随时看窗口占用（不调模型，可每轮后刷新 UI）
if let usage = await conversation.contextUsage() {
    print("已用 \(usage.usedTokens) / 剩余 \(usage.remainingTokens ?? 0)，填充率 \(usage.fillRatio ?? 0)")
}

// 主动压缩，可指定摘要要保留什么
let report = try await conversation.compact(
    instruction: "保留失败的测试名和已改过的文件"
)
print("丢掉 \(report.droppedMessages) 条，保留 \(report.keptUserMessages) 条用户消息")
```

`ContextUsage` 的 `maxTokens` / `remainingTokens` / `fillRatio` 在模型未声明窗口时为 `nil`；`estimated`
表示数字是字符数估算而非 provider 实测。

细调策略：

```swift
AgentOptions(compaction: CompactionPolicy(
    auto: true,
    triggerRatio: 0.7,            // 更早压缩
    blockRatio: 0.9,              // 更晚才硬拦
    reservedOutputTokens: 16_000  // 给回复留的预算
))
```

## 模型提问

模型调用 `AskUserQuestion` 时，事件流里会出现 `.questionAsked`；用 `answer` 回复，轮次立即继续：

```swift
for await event in conversation.stream("帮我选个文件") {
    if case .questionAsked(let q) = event {
        // q.options 是选项，q.allowFreeText / q.allowMultiple 说明能否自由输入/多选
        try conversation.answer(questionID: q.questionID, options: [q.options[0].id])
    }
}
```

`answer` / `cancelQuestion` 是 `nonisolated`，可以在任意 task 调用，不会阻塞正在跑的那一轮。
**注意**：`permissionMode` 为 `.auto` 时循环会拒绝 `AskUserQuestion`（自主运行的 agent 没人在旁边回答），
要提问必须用 `.manual`。

## 中断

```swift
let conversation = agent.newConversation()
Task {
    try? await Task.sleep(for: .seconds(5))
    conversation.interrupt()
}
try await conversation.send("慢慢想")
```

## API 概览

| Swift | 作用 |
|---|---|
| `KKAgent(models:tools:options:approvals:)` | 构建 agent；配置错误抛 `KKAgentError.build` |
| `AgentOptions` | `workingDirectory`、`permissionMode`、`systemPrompt`、`maxStepsPerTurn`、`loadProjectInstructions`、`persistSessions` |
| `ToolDefinition` | 名字、描述、JSON Schema、`readOnly`、`run` 闭包 |
| `KKAgent.newConversation(model:)` | 开一条独立历史 |
| `KKConversation.send(_:onEvent:)` | 跑一轮，返回助手文本 |
| `KKConversation.stream(_:)` | `AsyncStream<KKEvent>` 逐事件消费 |
| `KKConversation.interrupt()` | 中断当前轮；同步、`nonisolated`，任意 task / 回调里都能调 |
| `KKConversation.usage()` | 累计 token；一轮进行中返回 `nil` |
| `KKConversation.messages()` | 历史（模型原始结构），便于自己落库；一轮进行中返回 `nil` |
| `KKConversation.contextUsage()` | 上下文窗口占用，不调模型；一轮进行中返回 `nil` |
| `KKConversation.setModel(_:)` | 切换模型；一轮进行中抛 `.busy` |
| `KKConversation.compact(instruction:)` | 主动压缩，返回丢了多少/摘要 |
| `KKConversation.answer(questionID:options:freeText:)` | 回答模型提问 |
| `KKConversation.cancelQuestion(questionID:)` | 忽略模型提问 |
| `ApprovalDecision` | `.approve` / `.approveAlways` / `.reject(reason)` / `.cancel` |

`KKEvent`：`.text`、`.thinking`、`.toolCall`、`.toolResult`、`.interrupted`、`.compacted`、`.usage`、`.retrying`、`.turnEnd`、`.error`。一轮结束时最后一条一定是 `.turnEnd` 或 `.error`。

## 语义要点

- **只注册你的工具**：不传 `tools` 就只有模型自身的知识，没有任何内置的 Read/Bash/Grep。
- **`permissionMode`**：`.manual`（默认）先问 `approvals` 闭包；不装闭包时一律拒绝，并把原因告诉模型。`.auto` / `.yolo` 直接放行。
- **`readOnly: true`** 的工具在 `.manual` 下无需审批。
- **会话隔离**：默认 `persistSessions: false`，会话目录在临时目录，不进 `~/.kkagent`。
- **模型密钥留在 App 进程内**，不经过任何外部进程。

## Android

同一套 C ABI 可以交叉编译成 Android `.so`，见 [../android/README.md](../android/README.md)。

## 限制与注意事项

- 目前 `KKAgent` 的工具闭包在库的工作线程上同步等待（内部用信号量桥接 async），**不要在里面做需要用户长时间确认的操作** —— 那会卡住整轮。需要交互时用 `approvals`（同样同步，但语义上是短决策），或把长操作拆成后台任务 + 只读状态查询工具。
- 一个 `KKConversation` 同时只能跑一轮；并发发送 `send` 会抛 `KKAgentError.busy`，`stream` 则以一条 `.error` 结束。
- **一轮进行中只有 `interrupt` / `answer` / `cancelQuestion` 可用**。`usage()` / `messages()` / `contextUsage()` / `compact` / `setModel` 读写的是这一轮正在用的历史，库不会为它们等锁：前三者返回 `nil`，后两者抛 `.busy`。进行中想看用量，用事件流里的 `.usage`；轮次结束后再读。
- **生命周期**：`KKConversation` 持有它的 `KKAgent`，所以先丢掉 `agent` 变量、只留 `conversation` 是安全的；`stream` 在轮次结束前也会持有 conversation。
- **取消流即中断**：取消消费 `stream` 的 task，或提前 `break` 出 `for await`，会中断这一轮。
- iOS 上 Rust 静态库需要 `--features panic-abort` 且发布构建；本仓库脚本默认用 `release` profile。
- 事件回调通过线程局部槽位路由到发起 `send` 的那一轮，所以同一个 App 里多个 conversation 并发是安全的，但 `onEvent` 闭包**不要**回调同一个 conversation。

## 测试

```bash
cargo test -p kkagent-ffi          # C ABI 层（含工具/审批回环），不需要网络
cd sdk/swift && swift test         # 类型层；连真实模型的用例需要 KKAGENT_SDK_* 环境变量
```

没有 `KKAGENT_SDK_*` 时，Swift 的联网用例会被跳过，配置校验相关的用例照常运行。

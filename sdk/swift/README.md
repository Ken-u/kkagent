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

产物在 `sdk/swift/Vendor/`（已 gitignore，按需重新生成）。iOS 真机和模拟器都是 arm64，没法 `lipo` 成一个库，
所以分开放在 `Vendor/ios/device` 和 `Vendor/ios/simulator`；装了完整 Xcode 时脚本还会打出
`Vendor/KKAgentFFI.xcframework`，在 App 工程里直接链接它即可。

> 本包目前用 `unsafeFlags(["-L", "Vendor"])` 链接静态库，SwiftPM 不允许**远程**依赖带 `unsafeFlags`：
> 用本地路径依赖（`.package(path:)`）或直接在 Xcode 里拖 XCFramework。要发布成可被 URL 依赖的包，
> 需要把 XCFramework 做成 `.binaryTarget` 并随 release 上传，这一步还没做。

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
                maxContextSize: 128_000   // 决定自动压缩触发点；务必设置，不设按 200 000 假定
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

自动压缩默认开启：下一次请求到模型窗口的 85%（或距窗口不足给回复预留的 50k）时，循环在发请求之前先压缩一次。

```swift
// 关掉自动压缩，改为自己决定时机
let agent = try KKAgent(
    models: config,
    options: AgentOptions(compaction: .manualOnly)
)

// 随时看窗口占用（不调模型，可每轮后刷新 UI）
if let usage = await conversation.contextUsage() {
    print("已用 \(usage.usedTokens) / 剩余 \(usage.remainingTokens)，填充率 \(usage.fillRatio)")
}

// 主动压缩，可指定摘要要保留什么
let report = try await conversation.compact(
    instruction: "保留失败的测试名和已改过的文件"
)
print("丢掉 \(report.droppedMessages) 条，保留 \(report.keptUserMessages) 条用户消息")
```

`ContextUsage` 用循环自己的口径：**下一次请求**的大小（系统提示 + 工具 schema + 历史）对比压缩判断用的窗口，
所以它和自动压缩的触发点同步移动。`maxTokens` 永远是数字；模型没设 `maxContextSize` 时它是循环假定的
200 000，此时 `windowDeclared == false`，百分比只能当参考 —— 在 `ModelSpec` 里写上真实窗口才有意义。
`estimated` 为 `true` 表示还没有 provider 实测值，数字是估算。

细调策略：

```swift
AgentOptions(compaction: CompactionPolicy(
    auto: true,
    triggerRatio: 0.7,            // 更早压缩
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
**注意**：模型默认**看不到** `AskUserQuestion`，要在选项里写 `enableQuestions: true`；并且
`permissionMode` 为 `.auto` 时循环会拒绝它（自主运行的 agent 没人在旁边回答），要提问必须用 `.manual`。

## 存哪里、审计什么

库只提供核心（agent loop、模型调用、上下文管理）。**会话记录、权限、数据库都是你的 App 自己的事**，库默认什么都不写：
一个普通对话不产生任何文件，不读写 `~/.kkagent`，不开数据库，不记审计。

```swift
AgentOptions(
    dataDirectory: cachesPath,                    // 可选：临时文件放这里（按需创建，对话结束即删）
    auditLogPath: appSupportPath + "/audit.jsonl" // 可选：不设就不审计
)
```

- **会话记录**：每轮之后 `conversation.messages()` 自己落库，重启后 `restoreMessages(_:)` 接着聊（见下）。
- **权限**：你的 `approvals` 闭包决定每一次调用；`.approveAlways` 只在那一个 conversation 内有效，**不会持久化**，也不读
  `~/.kkagent/permissions.toml`（CLI 用户保存的「总是允许」不会带进来）。要跨会话记住，在你的闭包里自己存。
- **路径**：只有 `dataDirectory`（临时文件，只有「编辑文件前的快照」「超大工具输出」这类才会用到）和 `auditLogPath`
  两处可选落盘，位置都由你给。

## 保存与恢复对话

```swift
let saved = await conversation.messages() ?? []   // 自己落库
// ……App 重启后
let resumed = agent.newConversation()
try await resumed.restoreMessages(saved)
_ = try await resumed.send("接着说")
```

保存的历史应停在一次完整的交互后（没有等着结果的 assistant 工具调用）。格式不对会抛 `.invalidArgument`，
原历史不变；一轮进行中会抛 `.busy`。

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
| `AgentOptions` | `workingDirectory`、`permissionMode`、`systemPrompt`、`maxStepsPerTurn`、`loadProjectInstructions`、`dataDirectory`、`auditLogPath`、`enableQuestions`、`maxAttemptsPerStep`、`retryBaseDelaySeconds`、`compaction` |
| `ToolDefinition` | 名字、描述、JSON Schema、`readOnly`、`run` 闭包 |
| `KKAgent.newConversation(model:)` | 开一条独立历史 |
| `KKConversation.send(_:onEvent:)` | 跑一轮，返回助手文本 |
| `KKConversation.stream(_:)` | `AsyncStream<KKEvent>` 逐事件消费 |
| `KKConversation.interrupt()` | 中断当前轮；同步、`nonisolated`，任意 task / 回调里都能调 |
| `KKConversation.usage()` | 累计 token；一轮进行中返回 `nil` |
| `KKConversation.messages()` | 历史（模型原始结构），便于自己落库；一轮进行中返回 `nil` |
| `KKConversation.restoreMessages(_:)` | 用保存的历史恢复对话；一轮进行中抛 `.busy` |
| `KKConversation.contextUsage()` | 上下文窗口占用，不调模型；一轮进行中返回 `nil` |
| `KKConversation.setModel(_:)` | 切换模型；一轮进行中抛 `.busy` |
| `KKConversation.compact(instruction:)` | 主动压缩，返回丢了多少/摘要 |
| `KKConversation.answer(questionID:options:freeText:)` | 回答模型提问 |
| `KKConversation.cancelQuestion(questionID:)` | 忽略模型提问 |
| `ApprovalDecision` | `.approve` / `.approveAlways` / `.reject(reason)` / `.cancel` |
| `KKAgent.useURLSession(_:)` / `KKAgent.setHTTPTransport(_:)` | 让模型请求走 `URLSession`（或你自己的 `HTTPTransport`）；进程级。见「自带网络层」 |

`KKEvent`：`.text`、`.thinking`、`.toolCall`、`.toolResult`、`.interrupted`、`.compacted`、`.usage`、`.retrying`、`.turnEnd`、`.error`。一轮结束时最后一条一定是 `.turnEnd` 或 `.error`。

## 语义要点

- **只注册你的工具**：不传 `tools` 就只有模型自身的知识，没有任何内置的 Read/Bash/Grep。
- **`permissionMode`**：`.manual`（默认）先问 `approvals` 闭包；不装闭包时一律拒绝，并把原因告诉模型。`.auto` / `.yolo` 直接放行。
- **`readOnly: true`** 的工具在 `.manual` 下无需审批。
- **默认提示词是中性的**：不给 `systemPrompt` 时用一段很短、不提任何工具名的提示（它不是编程助手）；给了自己的提示词也会在后面附上工作区说明。`loadProjectInstructions: true` 才会读工作目录里的 `AGENTS.md`。
- **会话隔离**：库不保存会话记录、不开数据库、不读写 `~/.kkagent`，也不写审计日志（除非给了 `auditLogPath`）；对话历史用 `messages()` / `restoreMessages(_:)` 自己管。
- **重试**：HTTP 400/401/403/404/405/410/422 这类重试也没用的错误立即失败，不会白等；429、5xx、网络错误按 `maxAttemptsPerStep` / `retryBaseDelaySeconds` 重试。
- **模型密钥留在 App 进程内**，不经过任何外部进程。

## 自带网络层（可选）

默认库用自带的 HTTPS 客户端（rustls + ring）。想让请求走系统网络栈（代理、证书、VPN 设置都照常生效），或者想让二进制里**不带 TLS 库和图片编解码库**，
只用一行：

```swift
KKAgent.useURLSession()          // 或 .useURLSession(myConfiguredSession)
```

不带自带客户端的构建：

```bash
KKAGENT_FFI_FLAGS=--no-default-features ./scripts/build-swift.sh --ios
```

这种库没有任何网络栈，**必须**先 `useURLSession()` 或 `setHTTPTransport(_:)`，否则模型调用会报 `no HTTP transport`。
自定义传输实现 `HTTPTransport`：收到 `HTTPTransportRequest`（url、headers、body、超时），
先 `response.start(status:headers:)`，再对每一段响应体调用 `response.send(_:)`（边到边送，流式输出靠它），抛错即失败；
服务端状态码要如实返回（401 等立即失败，429/5xx 才重试）。

## Android

同一套 C ABI 可以交叉编译成 Android `.so`，见 [../android/README.md](../android/README.md)。

## 限制与注意事项

- `KKAgent` 的工具闭包在库的一个专用线程上同步等待（内部用信号量桥接 async）。慢工具只拖慢它自己，不会卡住库的 async 运行时；但这一轮要等它返回，所以**不要在里面做需要用户长时间确认的操作**。需要交互时用 `approvals`（同样同步，但语义上是短决策），或把长操作拆成后台任务 + 只读状态查询工具。轮次被中断时，已经在跑的工具闭包不会被打断，它会跑完，结果被丢弃。
- 一个 `KKConversation` 同时只能跑一轮；并发发送 `send` 会抛 `KKAgentError.busy`，`stream` 则以一条 `.error` 结束。
- **一轮进行中只有 `interrupt` / `answer` / `cancelQuestion` 可用**。`usage()` / `messages()` / `contextUsage()` / `compact` / `setModel` 读写的是这一轮正在用的历史，库不会为它们等锁：前三者返回 `nil`，后两者抛 `.busy`。进行中想看用量，用事件流里的 `.usage`；轮次结束后再读。
- **生命周期**：`KKConversation` 持有它的 `KKAgent`，所以先丢掉 `agent` 变量、只留 `conversation` 是安全的；`stream` 在轮次结束前也会持有 conversation。
- **取消流即中断**：取消消费 `stream` 的 task，或提前 `break` 出 `for await`，会中断这一轮。
- iOS 构建用 `release` profile（脚本默认）；库在边界上用 `catch_unwind` 兜住 panic，所以**不要**给它设 `panic = "abort"`，否则 panic 会直接杀掉 App，而不是变成 `KK_ERR_PANIC`。
- 事件回调通过线程局部槽位路由到发起 `send` 的那一轮，所以同一个 App 里多个 conversation 并发是安全的，但 `onEvent` 闭包**不要**回调同一个 conversation。

## 测试

```bash
cargo test -p kkagent-ffi          # C ABI 层（含工具/审批回环、宿主传输），不需要网络
cd sdk/swift && swift test         # 类型层；连真实模型的用例需要 KKAGENT_SDK_* 环境变量
```

没有 `KKAGENT_SDK_*` 时，Swift 的联网用例会被跳过，配置校验相关的用例照常运行。

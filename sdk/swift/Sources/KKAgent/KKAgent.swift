import Foundation
import KKAgentC

// MARK: - Errors

/// Everything the library can fail with.
public enum KKAgentError: Error, LocalizedError {
    /// Building the agent failed: bad model config, duplicate tool name, …
    case build(String)
    /// A turn failed: model error, tool error, transport failure.
    case turn(String)
    /// A turn is already running.
    case busy
    /// The caller passed something the library rejected.
    case invalidArgument(String)
    /// The Rust side panicked. Not expected; please report it.
    case panic(String)

    public var errorDescription: String? {
        switch self {
        case .build(let message): return "agent build failed: \(message)"
        case .turn(let message): return "turn failed: \(message)"
        case .busy: return "a turn is already running on this conversation"
        case .invalidArgument(let message): return "invalid argument: \(message)"
        case .panic(let message): return "internal panic: \(message)"
        }
    }
}

// MARK: - Model configuration

/// A provider endpoint.
public struct ProviderSpec: Sendable {
    public enum Kind: String, Sendable {
        case anthropic
        case openai
        /// OpenAI's `/v1/responses` dialect.
        case openaiResponses = "openai-responses"
        case google
        case kimi
    }

    public var name: String
    public var kind: Kind
    /// `nil` for a provider that needs no key (a local gateway).
    public var apiKey: String?
    public var baseURL: String?
    public var customHeaders: [String: String]

    public init(
        name: String,
        kind: Kind,
        apiKey: String? = nil,
        baseURL: String? = nil,
        customHeaders: [String: String] = [:]
    ) {
        self.name = name
        self.kind = kind
        self.apiKey = apiKey
        self.baseURL = baseURL
        self.customHeaders = customHeaders
    }
}

/// One model the agent may run.
public struct ModelSpec: Sendable {
    /// Alias conversations ask for.
    public var alias: String
    /// Provider `name` this model belongs to.
    public var provider: String
    /// Upstream model id on the wire.
    public var model: String
    /// Context window in tokens. Drives auto-compaction; always set it. Without
    /// it the loop assumes 200 000 (`ContextUsage.windowDeclared` is then `false`).
    public var maxContextSize: Int?
    /// Max output tokens per request.
    public var maxOutputSize: Int?
    /// Capability hints: `tool_use`, `thinking`, `image_in`, `no_tools`.
    public var capabilities: [String]

    public init(
        alias: String,
        provider: String,
        model: String,
        maxContextSize: Int? = nil,
        maxOutputSize: Int? = nil,
        capabilities: [String] = ["tool_use"]
    ) {
        self.alias = alias
        self.provider = provider
        self.model = model
        self.maxContextSize = maxContextSize
        self.maxOutputSize = maxOutputSize
        self.capabilities = capabilities
    }
}

/// Model configuration for one agent.
public struct ModelConfig: Sendable {
    public var providers: [ProviderSpec]
    public var models: [ModelSpec]
    /// Alias a conversation starts on; defaults to the first model.
    public var defaultModel: String?

    public init(
        providers: [ProviderSpec],
        models: [ModelSpec],
        defaultModel: String? = nil
    ) {
        self.providers = providers
        self.models = models
        self.defaultModel = defaultModel ?? models.first?.alias
    }

    func jsonObject() -> [String: Any] {
        var providersJSON: [[String: Any]] = []
        for provider in providers {
            var entry: [String: Any] = ["name": provider.name, "type": provider.kind.rawValue]
            if let key = provider.apiKey { entry["api_key"] = key }
            if let url = provider.baseURL { entry["base_url"] = url }
            if !provider.customHeaders.isEmpty {
                entry["custom_headers"] = provider.customHeaders
            }
            providersJSON.append(entry)
        }

        var modelsJSON: [[String: Any]] = []
        for model in models {
            var entry: [String: Any] = [
                "alias": model.alias,
                "provider": model.provider,
                "model": model.model,
                "capabilities": model.capabilities,
            ]
            if let size = model.maxContextSize { entry["max_context_size"] = size }
            if let size = model.maxOutputSize { entry["max_output_size"] = size }
            modelsJSON.append(entry)
        }

        var root: [String: Any] = ["providers": providersJSON, "models": modelsJSON]
        if let defaultModel { root["default_model"] = defaultModel }
        return root
    }
}

// MARK: - Tools

/// A tool the host implements.
///
/// `run` is called on a library worker thread and must return before the turn
/// can continue; throwing reports an error the model can read.
public struct ToolDefinition: Sendable {
    public var name: String
    public var description: String
    /// JSON schema for the arguments.
    public var parameters: [String: Any]
    /// Read-only tools need no approval in `.manual` mode.
    public var readOnly: Bool
    public var run: @Sendable (_ input: [String: Any]) async throws -> String

    public init(
        name: String,
        description: String,
        parameters: [String: Any] = ["type": "object", "properties": [String: Any]()],
        readOnly: Bool = false,
        run: @escaping @Sendable (_ input: [String: Any]) async throws -> String
    ) {
        self.name = name
        self.description = description
        self.parameters = parameters
        self.readOnly = readOnly
        self.run = run
    }

    /// Variant for a tool that cannot fail.
    public init(
        name: String,
        description: String,
        parameters: [String: Any] = ["type": "object", "properties": [String: Any]()],
        readOnly: Bool = false,
        run: @escaping @Sendable (_ input: [String: Any]) async -> String
    ) {
        // Typed as throwing on purpose: an untyped closure that cannot throw
        // would resolve to this very initializer and recurse until the stack
        // overflows.
        let throwingRun: @Sendable (_ input: [String: Any]) async throws -> String = { input in
            await run(input)
        }
        self.init(
            name: name,
            description: description,
            parameters: parameters,
            readOnly: readOnly,
            run: throwingRun
        )
    }

    func jsonObject() -> [String: Any] {
        [
            "name": name,
            "description": description,
            "parameters": parameters,
            "read_only": readOnly,
        ]
    }
}

// MARK: - Events

/// What a turn produces.
public enum KKEvent: Sendable {
    /// A chunk of the visible answer.
    case text(String)
    /// A chunk of reasoning, when the model exposes it.
    case thinking(String)
    /// The model asked for a tool, before it runs.
    case toolCall(id: String, name: String, input: [String: Any])
    /// A tool finished. `output` is what the model sees.
    case toolResult(id: String, name: String, output: String, isError: Bool)
    /// The turn was interrupted.
    case interrupted
    /// Context was compacted because the window filled up.
    case compacted(droppedMessages: Int)
    /// Cumulative token usage after the latest model call.
    case usage(inputTokens: Int, outputTokens: Int, cacheReadTokens: Int, cacheCreationTokens: Int)
    /// The model is being retried.
    case retrying(attempt: Int, reason: String, waitSeconds: Int)
    /// The model asked a question and waits for the answer.
    ///
    /// Reply with `KKConversation.answer(questionID:options:freeText:)` from any
    /// task; the turn resumes when the answer arrives.
    case questionAsked(QuestionPayload)
    /// The turn finished normally.
    case turnEnd
    /// The turn failed.
    case error(String)

    init?(json: [String: Any]) {
        guard let type = json["type"] as? String else { return nil }
        switch type {
        case "text":
            self = .text(json["text"] as? String ?? "")
        case "thinking":
            self = .thinking(json["text"] as? String ?? "")
        case "tool_call":
            self = .toolCall(
                id: json["id"] as? String ?? "",
                name: json["name"] as? String ?? "",
                input: json["input"] as? [String: Any] ?? [:]
            )
        case "tool_result":
            self = .toolResult(
                id: json["id"] as? String ?? "",
                name: json["name"] as? String ?? "",
                output: json["output"] as? String ?? "",
                isError: json["is_error"] as? Bool ?? false
            )
        case "interrupted":
            self = .interrupted
        case "compacted":
            self = .compacted(droppedMessages: json["dropped_messages"] as? Int ?? 0)
        case "usage":
            self = .usage(
                inputTokens: json["input_tokens"] as? Int ?? 0,
                outputTokens: json["output_tokens"] as? Int ?? 0,
                cacheReadTokens: json["cache_read_input_tokens"] as? Int ?? 0,
                cacheCreationTokens: json["cache_creation_input_tokens"] as? Int ?? 0
            )
        case "retrying":
            self = .retrying(
                attempt: json["attempt"] as? Int ?? 0,
                reason: json["reason"] as? String ?? "",
                waitSeconds: json["wait_seconds"] as? Int ?? 0
            )
        case "question_asked":
            self = .questionAsked(
                QuestionPayload(
                    questionID: json["question_id"] as? String ?? "",
                    text: json["text"] as? String ?? "",
                    options: (json["options"] as? [[String: Any]] ?? []).map {
                        QuestionOption(
                            id: $0["id"] as? String ?? "",
                            label: $0["label"] as? String ?? ""
                        )
                    },
                    allowFreeText: json["allow_free_text"] as? Bool ?? false,
                    allowMultiple: json["allow_multiple"] as? Bool ?? false
                )
            )
        case "turn_end":
            self = .turnEnd
        case "error":
            self = .error(json["message"] as? String ?? "")
        default:
            return nil
        }
    }
}

/// A question the model asked the user.
public struct QuestionPayload: Sendable {
    public var questionID: String
    public var text: String
    public var options: [QuestionOption]
    public var allowFreeText: Bool
    public var allowMultiple: Bool
}

/// One selectable answer.
public struct QuestionOption: Sendable, Identifiable {
    public var id: String
    public var label: String

    public init(id: String, label: String) {
        self.id = id
        self.label = label
    }
}

/// How full the context window is, in the loop's own accounting: the size of
/// the next request (system prompt, tool schemas and history) against the
/// window the compaction decision uses. It moves exactly when automatic
/// compaction would trigger, and is safe to poll after every turn.
public struct ContextUsage: Sendable {
    public var usedTokens: Int
    /// The window compaction is judged against. When the model declares none
    /// (`windowDeclared == false`) this is the loop's assumed 200 000.
    public var maxTokens: Int
    /// `false` when the model config sets no `maxContextSize`, so `maxTokens` is
    /// an assumption rather than the model's real window. Set it on the
    /// `ModelSpec` to make the percentage meaningful.
    public var windowDeclared: Bool
    public var reservedOutputTokens: Int
    public var remainingTokens: Int
    /// `0.0...1.0` of the window in use.
    public var fillRatio: Double

    /// True when the numbers are heuristic (chars/4), not measured from a
    /// provider response.
    public var estimated: Bool
}

/// When the loop compacts history by itself.
public struct CompactionPolicy: Sendable {
    /// Compact automatically. `false` leaves that to `compact()`.
    public var auto: Bool
    /// Fraction of the window that triggers compaction.
    public var triggerRatio: Double
    /// Tokens withheld from the history budget for the reply.
    public var reservedOutputTokens: Int

    public init(
        auto: Bool = true,
        triggerRatio: Double = 0.85,
        reservedOutputTokens: Int = 50_000
    ) {
        self.auto = auto
        self.triggerRatio = triggerRatio
        self.reservedOutputTokens = reservedOutputTokens
    }

    /// Never compact automatically.
    public static var manualOnly: CompactionPolicy {
        CompactionPolicy(auto: false)
    }

    func jsonObject() -> [String: Any] {
        var root: [String: Any] = [
            "auto": auto,
            "trigger_ratio": triggerRatio,
            "reserved_output_tokens": reservedOutputTokens,
        ]
        return root
    }
}

/// What a manual compaction did.
public struct CompactionReport: Sendable {
    public var droppedMessages: Int
    public var keptUserMessages: Int
    public var summary: String
    public var summarizerModel: String?

    public var isNoop: Bool { droppedMessages == 0 }
}

/// What the host decided about a tool call that needs approval.
public enum ApprovalDecision: Sendable {
    case approve
    /// Approve matching calls for the rest of the session.
    case approveAlways
    /// Refuse; the reason is shown to the model.
    case reject(String)
    /// Stop the turn.
    case cancel

    var wireValue: String {
        switch self {
        case .approve: return "approve"
        case .approveAlways: return "approve_always"
        case .reject(let reason): return "reject:\(reason)"
        case .cancel: return "cancel"
        }
    }
}

/// A request for the host's permission.
public struct ApprovalRequest: Sendable {
    public var approvalID: String
    public var toolName: String
    public var action: String
    public var input: [String: Any]

    init?(json: [String: Any]) {
        guard let toolName = json["tool_name"] as? String else { return nil }
        self.approvalID = json["approval_id"] as? String ?? ""
        self.toolName = toolName
        self.action = json["action"] as? String ?? toolName
        self.input = json["input"] as? [String: Any] ?? [:]
    }
}

// MARK: - Options

/// How the agent is wired.
public struct AgentOptions: Sendable {
    public enum PermissionMode: String, Sendable {
        /// Ask the approval handler before a tool runs.
        case manual
        /// Approve everything.
        case auto
        /// Approve everything, including sensitive paths.
        case yolo
    }

    public var workingDirectory: String
    public var permissionMode: PermissionMode
    public var systemPrompt: String?
    public var maxStepsPerTurn: Int?
    /// Read `AGENTS.md` from the working directory into the system prompt.
    public var loadProjectInstructions: Bool
    /// Where the library puts its scratch files, created on demand and deleted
    /// with the conversation (snapshots taken before a file edit, oversized
    /// tool output). A plain conversation writes nothing at all. The library
    /// keeps no session records: save `messages()` yourself. An app should set
    /// this (for example to a caches directory); without it the temp directory
    /// is used.
    public var dataDirectory: String?
    /// Append an audit record per tool call to this file. `nil` (the default)
    /// writes none.
    public var auditLogPath: String?
    /// Give the model the built-in question tool; questions arrive as
    /// `.questionAsked` events and are answered with `answer(...)`.
    public var enableQuestions: Bool
    /// Attempts per model call before the turn fails (default 10). Errors that
    /// retrying cannot fix, such as an invalid API key, fail at once.
    public var maxAttemptsPerStep: Int?
    /// Base of the exponential retry delay, in seconds (default 1).
    public var retryBaseDelaySeconds: Int?
    /// Automatic compaction settings.
    public var compaction: CompactionPolicy

    public init(
        workingDirectory: String = FileManager.default.currentDirectoryPath,
        permissionMode: PermissionMode = .manual,
        systemPrompt: String? = nil,
        maxStepsPerTurn: Int? = nil,
        loadProjectInstructions: Bool = false,
        dataDirectory: String? = nil,
        auditLogPath: String? = nil,
        enableQuestions: Bool = false,
        maxAttemptsPerStep: Int? = nil,
        retryBaseDelaySeconds: Int? = nil,
        compaction: CompactionPolicy = CompactionPolicy()
    ) {
        self.dataDirectory = dataDirectory
        self.auditLogPath = auditLogPath
        self.enableQuestions = enableQuestions
        self.maxAttemptsPerStep = maxAttemptsPerStep
        self.retryBaseDelaySeconds = retryBaseDelaySeconds
        self.compaction = compaction
        self.workingDirectory = workingDirectory
        self.permissionMode = permissionMode
        self.systemPrompt = systemPrompt
        self.maxStepsPerTurn = maxStepsPerTurn
        self.loadProjectInstructions = loadProjectInstructions
    }

    func jsonObject() -> [String: Any] {
        var root: [String: Any] = [
            "working_dir": workingDirectory,
            "permission_mode": permissionMode.rawValue,
            "load_project_instructions": loadProjectInstructions,
            "enable_questions": enableQuestions,
        ]
        if let dataDirectory { root["data_dir"] = dataDirectory }
        if let auditLogPath { root["audit_log"] = auditLogPath }
        if let maxAttemptsPerStep { root["max_attempts_per_step"] = maxAttemptsPerStep }
        if let retryBaseDelaySeconds { root["retry_base_delay_seconds"] = retryBaseDelaySeconds }
        if let systemPrompt { root["system_prompt"] = systemPrompt }
        if let maxStepsPerTurn { root["max_steps_per_turn"] = maxStepsPerTurn }
        root["compaction"] = compaction.jsonObject()
        return root
    }
}

// MARK: - Agent

/// An agent: model configuration, tools and policy, ready to run conversations.
///
/// ```swift
/// let agent = try KKAgent(
///     models: ModelConfig(
///         providers: [ProviderSpec(name: "openai", kind: .openai, apiKey: key)],
///         models: [ModelSpec(alias: "gpt", provider: "openai", model: "gpt-4o-mini",
///                            maxContextSize: 128_000)]
///     ),
///     tools: [ToolDefinition(name: "lookup", description: "Look something up") { _ in
///         "found it"
///     }],
///     options: AgentOptions(permissionMode: .auto)
/// )
///
/// let conversation = agent.newConversation()
/// let answer = try await conversation.send("hi")
/// ```
public final class KKAgent: @unchecked Sendable {
    private let handle: OpaquePointer
    /// Keeps the callback state alive: the C side holds an unretained pointer.
    private let context: CallbackContext

    public init(
        models: ModelConfig,
        tools: [ToolDefinition] = [],
        options: AgentOptions = AgentOptions(),
        approvals: (@Sendable (ApprovalRequest) -> ApprovalDecision)? = nil
    ) throws {
        let context = CallbackContext(tools: tools, approvals: approvals)
        let userData = Unmanaged.passUnretained(context).toOpaque()

        let configJSON = try Self.encode(models.jsonObject(), label: "model config")
        let toolsJSON = try Self.encode(tools.map { $0.jsonObject() }, label: "tools")
        let optionsJSON = try Self.encode(options.jsonObject(), label: "options")

        let handle = configJSON.withCString { configPtr in
            toolsJSON.withCString { toolsPtr in
                optionsJSON.withCString { optionsPtr in
                    kk_agent_new(
                        configPtr,
                        toolsPtr,
                        optionsPtr,
                        kkagent_tool_trampoline,
                        userData,
                        kkagent_event_trampoline,
                        userData,
                        kkagent_approval_trampoline,
                        userData
                    )
                }
            }
        }

        guard let handle else {
            throw KKAgentError.build(Self.lastError())
        }
        self.handle = handle
        self.context = context
    }

    deinit {
        kk_agent_free(handle)
    }

    /// Start a conversation. Pass `model` to pin it to a specific alias.
    public func newConversation(model: String? = nil) -> KKConversation {
        var conversation: OpaquePointer?
        if let model {
            conversation = model.withCString { kk_conversation_new(handle, $0) }
        } else {
            conversation = kk_conversation_new(handle, nil)
        }
        guard let conversation else {
            // The typed API cannot produce a bad handle or alias, so this only
            // fires if the library is misused; surface it loudly.
            preconditionFailure("could not create a conversation: \(Self.lastError())")
        }
        return KKConversation(handle: conversation, agent: self)
    }

    /// Number of tools the model can call.
    public var toolCount: Int {
        Int(kk_agent_tool_count(handle))
    }

    /// Model alias new conversations start on.
    public var defaultModel: String? {
        guard let raw = kk_agent_default_model(handle) else { return nil }
        defer { kk_string_free(raw) }
        return String(cString: raw)
    }

    static func encode(_ object: Any, label: String) throws -> String {
        guard JSONSerialization.isValidJSONObject(object) else {
            throw KKAgentError.invalidArgument("\(label) is not JSON-serializable")
        }
        let data = try JSONSerialization.data(withJSONObject: object)
        guard let text = String(data: data, encoding: .utf8) else {
            throw KKAgentError.invalidArgument("\(label) is not valid UTF-8")
        }
        return text
    }

    static func lastError() -> String {
        guard let raw = kk_last_error() else { return "unknown error" }
        defer { kk_string_free(raw) }
        return String(cString: raw)
    }
}

// MARK: - Conversation

/// One message history plus the turn driver.
///
/// A conversation runs one turn at a time. `send` suspends rather than blocking
/// the caller, so `interrupt()` stays reachable from another task.
public actor KKConversation {
    private let box: CHandle
    /// The C handle. The library synchronises access to it itself, which is
    /// what lets `interrupt`, `answer` and friends be `nonisolated`.
    private nonisolated var handle: OpaquePointer { box.pointer }
    /// The conversation's tools, approvals and event routing live in the
    /// agent's callback state, which the C side only borrows. Holding the agent
    /// here keeps that state alive for as long as any turn can still call it,
    /// even if the app drops its own `KKAgent` reference first.
    private let agent: KKAgent

    init(handle: OpaquePointer, agent: KKAgent) {
        self.box = CHandle(pointer: handle)
        self.agent = agent
    }

    deinit {
        kk_conversation_free(handle)
    }

    /// Send a user message and run the turn to completion, returning the
    /// assistant's visible answer.
    ///
    /// `onEvent` observes every event as it happens. It runs off the actor's
    /// executor, so it must not call back into this conversation.
    @discardableResult
    public func send(
        _ text: String,
        onEvent: (@Sendable (KKEvent) -> Void)? = nil
    ) async throws -> String {
        // The C call blocks until the turn ends. Running it on the actor's
        // executor would make `interrupt()` unreachable, so it goes to a
        // background queue and the actor suspends.
        let box = self.box
        let collector = EventCollector(onEvent: onEvent)

        // The library keeps the failure reason per thread, so it is read on the
        // thread that made the call, not after the await (which may resume on
        // another one and find nothing).
        let (code, reason): (Int32, String?) = await withCheckedContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                EventCollector.current.withValue(collector) {
                    let result = text.withCString { kk_conversation_send(box.pointer, $0) }
                    continuation.resume(returning: (result, result == KK_OK ? nil : KKAgent.lastError()))
                }
            }
        }

        switch code {
        case KK_OK:
            return collector.finalText
        case KK_ERR_BUSY:
            throw KKAgentError.busy
        case KK_ERR_INVALID_ARGUMENT:
            throw KKAgentError.invalidArgument(reason ?? "unknown error")
        case KK_ERR_PANIC:
            throw KKAgentError.panic(reason ?? "unknown error")
        default:
            throw KKAgentError.turn(reason ?? "unknown error")
        }
    }

    /// Stream a turn as an async sequence of events.
    ///
    /// ```swift
    /// for await event in conversation.stream("hi") {
    ///     if case .text(let chunk) = event { print(chunk, terminator: "") }
    /// }
    /// ```
    ///
    /// The last element is always `.turnEnd` or `.error`, including when the
    /// turn could not start (for example because one is already running).
    /// Cancelling the consuming task, or leaving the `for await` loop early,
    /// interrupts the turn.
    public nonisolated func stream(_ text: String) -> AsyncStream<KKEvent> {
        // The closure below owns the conversation until the turn is over, so
        // dropping the last outside reference mid-stream cannot free the
        // handle (or the agent state its callbacks use) under a running turn.
        let conversation = self
        return AsyncStream { continuation in
            continuation.onTermination = { @Sendable reason in
                if case .cancelled = reason {
                    conversation.interrupt()
                }
            }
            DispatchQueue.global(qos: .userInitiated).async {
                let collector = EventCollector { event in
                    continuation.yield(event)
                }
                let code = EventCollector.current.withValue(collector) {
                    text.withCString { kk_conversation_send(conversation.handle, $0) }
                }
                // A failed turn normally reports itself through an `.error`
                // event already. Add one only when it did not (a refused
                // start, an internal panic), so the stream always ends with
                // exactly one terminal event.
                if code != KK_OK && !collector.sawTerminal {
                    let message: String
                    switch code {
                    case KK_ERR_BUSY: message = KKAgentError.busy.localizedDescription
                    default: message = KKAgent.lastError()
                    }
                    continuation.yield(.error(message))
                }
                continuation.finish()
            }
        }
    }

    /// Stop the running turn at its next safe point.
    ///
    /// `nonisolated` and synchronous, so it works from any task or callback,
    /// including while `send` is suspended. A call with no turn running is
    /// discarded when the next turn starts.
    public nonisolated func interrupt() {
        _ = kk_conversation_interrupt(handle)
    }

    /// Cumulative token usage, or `nil` while a turn is running (the numbers
    /// are only consistent between turns).
    public func usage() -> (input: Int, output: Int, cacheRead: Int, cacheCreation: Int)? {
        guard let raw = kk_conversation_usage(handle) else { return nil }
        defer { kk_string_free(raw) }
        guard
            let data = String(cString: raw).data(using: .utf8),
            let json = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
        else { return nil }
        return (
            json["input_tokens"] as? Int ?? 0,
            json["output_tokens"] as? Int ?? 0,
            json["cache_read_input_tokens"] as? Int ?? 0,
            json["cache_creation_input_tokens"] as? Int ?? 0
        )
    }

    /// Message history in the model's own shape, for persisting elsewhere, or
    /// `nil` while a turn is running.
    public func messages() -> [[String: Any]]? {
        guard let raw = kk_conversation_messages(handle) else { return nil }
        defer { kk_string_free(raw) }
        guard
            let data = String(cString: raw).data(using: .utf8),
            let array = (try? JSONSerialization.jsonObject(with: data)) as? [[String: Any]]
        else { return nil }
        return array
    }

    /// Replace the history with `messages`, as returned earlier by
    /// `messages()` and saved by the app, so a conversation can continue after
    /// a restart. Pass a history that ends on a complete exchange.
    ///
    /// Throws `.busy` while a turn is running, and `.invalidArgument` (history
    /// untouched) when `messages` is not such an array.
    public func restoreMessages(_ messages: [[String: Any]]) throws {
        guard
            JSONSerialization.isValidJSONObject(messages),
            let data = try? JSONSerialization.data(withJSONObject: messages),
            let text = String(data: data, encoding: .utf8)
        else {
            throw KKAgentError.invalidArgument("messages is not JSON-serialisable")
        }
        let code = text.withCString { kk_conversation_restore_messages(handle, $0) }
        switch code {
        case KK_OK: return
        case KK_ERR_BUSY: throw KKAgentError.busy
        default: throw KKAgentError.invalidArgument(KKAgent.lastError())
        }
    }

    /// Current context-window usage, or `nil` while a turn is running.
    /// No provider call: safe after every turn.
    public func contextUsage() -> ContextUsage? {
        guard let raw = kk_conversation_context_usage(handle) else { return nil }
        defer { kk_string_free(raw) }
        guard
            let data = String(cString: raw).data(using: .utf8),
            let json = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
        else { return nil }
        return ContextUsage(
            usedTokens: json["used_tokens"] as? Int ?? 0,
            maxTokens: json["max_tokens"] as? Int ?? 0,
            windowDeclared: json["window_declared"] as? Bool ?? false,
            reservedOutputTokens: json["reserved_output_tokens"] as? Int ?? 0,
            remainingTokens: json["remaining_tokens"] as? Int ?? 0,
            fillRatio: json["fill_ratio"] as? Double ?? 0,
            estimated: json["estimated"] as? Bool ?? true
        )
    }

    /// Compact the history now, optionally steering what the summary keeps.
    ///
    /// `nonisolated` so a UI can compact from any task; it returns `.busy` when a
    /// turn is running.
    public nonisolated func compact(instruction: String? = nil) async throws -> CompactionReport {
        let box = self.box
        return try await withCheckedThrowingContinuation { continuation in
            DispatchQueue.global(qos: .utility).async {
                var report: UnsafeMutablePointer<CChar>?
                let code: Int32 = withOptionalCString(instruction) { instructionPtr in
                    kk_conversation_compact(box.pointer, instructionPtr, &report)
                }
                switch code {
                case KK_OK:
                    var result = CompactionReport(
                        droppedMessages: 0,
                        keptUserMessages: 0,
                        summary: "",
                        summarizerModel: nil
                    )
                    if let report {
                        if
                            let data = String(cString: report).data(using: .utf8),
                            let json = (try? JSONSerialization.jsonObject(with: data))
                                as? [String: Any]
                        {
                            result = CompactionReport(
                                droppedMessages: json["dropped_messages"] as? Int ?? 0,
                                keptUserMessages: json["kept_user_messages"] as? Int ?? 0,
                                summary: json["summary"] as? String ?? "",
                                summarizerModel: json["summarizer_model"] as? String
                            )
                        }
                        kk_string_free(report)
                    }
                    continuation.resume(returning: result)
                case KK_ERR_BUSY:
                    continuation.resume(throwing: KKAgentError.busy)
                default:
                    continuation.resume(throwing: KKAgentError.turn(KKAgent.lastError()))
                }
            }
        }
    }

    /// Answer the model's `questionAsked` event. Safe from any task.
    public nonisolated func answer(
        questionID: String,
        options: [String] = [],
        freeText: String? = nil
    ) throws {
        let selected = (try? JSONSerialization.data(withJSONObject: options))
            .flatMap { String(data: $0, encoding: .utf8) } ?? "[]"
        let code: Int32 = questionID.withCString { questionPtr in
            selected.withCString { selectedPtr in
                withOptionalCString(freeText) { freePtr in
                    kk_conversation_answer_question(handle, questionPtr, selectedPtr, freePtr)
                }
            }
        }
        if code != KK_OK {
            throw KKAgentError.invalidArgument(KKAgent.lastError())
        }
    }

    /// Dismiss the model's question.
    public nonisolated func cancelQuestion(questionID: String) throws {
        let code = questionID.withCString {
            kk_conversation_cancel_question(handle, $0)
        }
        if code != KK_OK {
            throw KKAgentError.invalidArgument(KKAgent.lastError())
        }
    }

    /// Switch the model alias used from the next turn on. Throws `.busy` while
    /// a turn is running.
    public func setModel(_ alias: String) throws {
        let code = alias.withCString { kk_conversation_set_model(handle, $0) }
        switch code {
        case KK_OK: return
        case KK_ERR_BUSY: throw KKAgentError.busy
        default: throw KKAgentError.invalidArgument(KKAgent.lastError())
        }
    }
}

// MARK: - Event plumbing

/// A C handle that is safe to use from any thread: the Rust side serialises
/// access itself. Wrapping it lets an actor expose it to `nonisolated` members.
struct CHandle: @unchecked Sendable {
    let pointer: OpaquePointer
}

/// Bridges the C event callback to a Swift closure.
///
/// The C event callback carries the agent's user-data pointer, not the
/// conversation's, and the library runs each turn on the thread that called
/// `kk_conversation_send`. So the collector for the running turn is published in
/// thread-local storage for the duration of that call.
final class EventCollector: @unchecked Sendable {
    static let current = ThreadLocalBox<EventCollector>()

    private let lock = NSLock()
    private var text = ""
    private var terminal = false
    private let onEvent: (@Sendable (KKEvent) -> Void)?

    init(onEvent: (@Sendable (KKEvent) -> Void)?) {
        self.onEvent = onEvent
    }

    /// True once `.turnEnd` or `.error` went through.
    var sawTerminal: Bool {
        lock.lock()
        defer { lock.unlock() }
        return terminal
    }

    var finalText: String {
        lock.lock()
        defer { lock.unlock() }
        return text
    }

    func receive(_ event: KKEvent) {
        lock.lock()
        switch event {
        case .text(let chunk): text += chunk
        case .turnEnd, .error: terminal = true
        default: break
        }
        lock.unlock()
        onEvent?(event)
    }
}

/// Run `body` with a C string for `value`, or NULL when it is nil.
func withOptionalCString<R>(_ value: String?, _ body: (UnsafePointer<CChar>?) -> R) -> R {
    guard let value else { return body(nil) }
    return value.withCString { body($0) }
}

/// Minimal thread-local storage.
final class ThreadLocalBox<T>: @unchecked Sendable {
    private let key = ProcessInfo.processInfo.globallyUniqueString

    var value: T? {
        get { Thread.current.threadDictionary[key] as? T }
        set { Thread.current.threadDictionary[key] = newValue }
    }

    func withValue<R>(_ value: T, _ body: () -> R) -> R {
        let previous = self.value
        self.value = value
        defer { self.value = previous }
        return body()
    }
}

// MARK: - Per-agent callback state

/// Everything the C callbacks need, reachable from their user-data pointer.
final class CallbackContext: @unchecked Sendable {
    private let tools: [String: ToolDefinition]
    private let approvals: (@Sendable (ApprovalRequest) -> ApprovalDecision)?
    private let lock = NSLock()
    /// Buffers handed to the C side. The library copies a payload before the
    /// callback returns, but keeping them valid rules out a use-after-free if a
    /// future version reads lazily.
    private var scratch: [UnsafeMutablePointer<CChar>] = []

    init(
        tools: [ToolDefinition],
        approvals: (@Sendable (ApprovalRequest) -> ApprovalDecision)?
    ) {
        self.tools = Dictionary(tools.map { ($0.name, $0) }, uniquingKeysWith: { first, _ in first })
        self.approvals = approvals
    }

    /// Run a tool from the library's worker thread.
    ///
    /// Blocks that thread until the async tool body finishes — that is the
    /// contract: the turn cannot continue before the tool answers.
    func runTool(_ name: String, inputJSON: String) -> UnsafeMutablePointer<CChar>? {
        guard let tool = tools[name] else {
            return makeResult(content: "no tool named \(name) is registered", isError: true)
        }
        let input = (try? JSONSerialization.jsonObject(with: Data(inputJSON.utf8)))
            as? [String: Any] ?? [:]

        final class Box: @unchecked Sendable {
            var value = ""
            var isError = false
        }
        let box = Box()
        let semaphore = DispatchSemaphore(value: 0)
        Task.detached {
            do {
                box.value = try await tool.run(input)
            } catch {
                box.value = "\(error)"
                box.isError = true
            }
            semaphore.signal()
        }
        semaphore.wait()
        return makeResult(content: box.value, isError: box.isError)
    }

    func decideApproval(_ requestJSON: String) -> UnsafeMutablePointer<CChar>? {
        guard
            let data = requestJSON.data(using: .utf8),
            let json = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
            let request = ApprovalRequest(json: json)
        else {
            return makeCString("reject:malformed approval request")
        }
        // No handler means deny: the safe default for an embedded agent.
        guard let approvals else {
            return makeCString(
                ApprovalDecision.reject(
                    "This tool needs approval and the app installed no approval handler."
                ).wireValue
            )
        }
        return makeCString(approvals(request).wireValue)
    }

    private func makeResult(content: String, isError: Bool) -> UnsafeMutablePointer<CChar>? {
        let payload: [String: Any] = ["content": content, "is_error": isError]
        guard
            let data = try? JSONSerialization.data(withJSONObject: payload),
            let text = String(data: data, encoding: .utf8)
        else {
            return makeCString(#"{"content":"tool result was not serializable","is_error":true}"#)
        }
        return makeCString(text)
    }

    private func makeCString(_ text: String) -> UnsafeMutablePointer<CChar>? {
        guard let buffer = strdup(text) else { return nil }
        lock.lock()
        scratch.append(buffer)
        // Bound the growth of a long-lived agent.
        if scratch.count > 512 {
            for old in scratch.prefix(256) { free(old) }
            scratch.removeFirst(256)
        }
        lock.unlock()
        return buffer
    }

    deinit {
        for buffer in scratch { free(buffer) }
    }
}

// MARK: - C trampolines

private func context(from userData: UnsafeMutableRawPointer?) -> CallbackContext? {
    guard let userData else { return nil }
    return Unmanaged<CallbackContext>.fromOpaque(userData).takeUnretainedValue()
}

let kkagent_tool_trampoline: KkToolFn = { userData, toolName, inputJSON in
    guard let context = context(from: userData), let toolName, let inputJSON else {
        return nil
    }
    // The C side declares `const char *`; the buffer stays owned by `context`.
    return context.runTool(
        String(cString: toolName),
        inputJSON: String(cString: inputJSON)
    ).map { UnsafePointer($0) }
}

let kkagent_event_trampoline: KkEventFn = { _, eventJSON in
    guard let eventJSON, let collector = EventCollector.current.value else { return }
    let text = String(cString: eventJSON)
    guard
        let data = text.data(using: .utf8),
        let json = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
        let event = KKEvent(json: json)
    else { return }
    collector.receive(event)
}

let kkagent_approval_trampoline: KkApprovalFn = { userData, requestJSON in
    guard let context = context(from: userData), let requestJSON else { return nil }
    return context.decideApproval(String(cString: requestJSON)).map { UnsafePointer($0) }
}

import XCTest
@testable import KKAgent

/// These tests need a reachable model endpoint. They are skipped unless
/// `KKAGENT_SDK_BASE_URL`, `KKAGENT_SDK_API_KEY` and `KKAGENT_SDK_MODEL` are
/// set, so `swift test` works offline and in CI.
///
/// The important assertions here are the wiring ones: a bad config surfaces as
/// a typed Swift error, tools reach the model, and the event stream is typed.
final class KKAgentTests: XCTestCase {

    private var baseURL: String? { ProcessInfo.processInfo.environment["KKAGENT_SDK_BASE_URL"] }
    private var apiKey: String? { ProcessInfo.processInfo.environment["KKAGENT_SDK_API_KEY"] }
    private var upstream: String? { ProcessInfo.processInfo.environment["KKAGENT_SDK_MODEL"] }

    private var liveConfig: ModelConfig? {
        guard let baseURL, let apiKey, let upstream else { return nil }
        return ModelConfig(
            providers: [
                ProviderSpec(name: "gw", kind: .anthropic, apiKey: apiKey, baseURL: baseURL)
            ],
            models: [
                ModelSpec(
                    alias: "m",
                    provider: "gw",
                    model: upstream,
                    maxContextSize: 200_000,
                    maxOutputSize: 2_000
                )
            ]
        )
    }

    // MARK: - Wiring, no network

    func testInvalidConfigThrowsTypedError() {
        let empty = ModelConfig(providers: [], models: [])
        XCTAssertThrowsError(
            try KKAgent(models: empty)
        ) { error in
            guard case KKAgentError.build(let message) = error else {
                return XCTFail("expected a build error, got \(error)")
            }
            XCTAssertTrue(message.contains("at least one model"), message)
        }
    }

    func testUnknownProviderIsRejected() {
        let config = ModelConfig(
            providers: [],
            models: [ModelSpec(alias: "m", provider: "missing", model: "x")]
        )
        XCTAssertThrowsError(try KKAgent(models: config)) { error in
            guard case KKAgentError.build(let message) = error else {
                return XCTFail("expected a build error, got \(error)")
            }
            XCTAssertTrue(message.contains("unknown provider"), message)
        }
    }

    func testDuplicateToolNamesAreRejected() {
        let config = ModelConfig(
            providers: [ProviderSpec(name: "p", kind: .openai, apiKey: "k")],
            models: [ModelSpec(alias: "m", provider: "p", model: "x")]
        )
        let tool = ToolDefinition(name: "same", description: "one") { _ in "a" }
        XCTAssertThrowsError(
            try KKAgent(models: config, tools: [tool, tool])
        ) { error in
            guard case KKAgentError.build(let message) = error else {
                return XCTFail("expected a build error, got \(error)")
            }
            XCTAssertTrue(message.contains("same"), message)
        }
    }

    func testToolCountAndDefaultModelReflectConfiguration() throws {
        let config = ModelConfig(
            providers: [ProviderSpec(name: "p", kind: .openai, apiKey: "k")],
            models: [ModelSpec(alias: "primary", provider: "p", model: "x")]
        )
        let agent = try KKAgent(
            models: config,
            tools: [
                ToolDefinition(name: "a", description: "a") { _ in "" },
                ToolDefinition(name: "b", description: "b") { _ in "" },
            ]
        )
        XCTAssertEqual(agent.toolCount, 2)
        XCTAssertEqual(agent.defaultModel, "primary")
    }

    // MARK: - Live turns

    func testCustomToolRunsAndItsResultReachesTheModel() async throws {
        let config = try XCTUnwrap(liveConfig, "set KKAGENT_SDK_* to run live tests")
        let agent = try KKAgent(
            models: config,
            tools: [
                ToolDefinition(
                    name: "now_time",
                    description: "Return a fixed timestamp string.",
                    readOnly: true
                ) { _ in
                    "2026-01-01T00:00:00Z"
                }
            ],
            options: AgentOptions(permissionMode: .auto),
            approvals: { _ in .approve }
        )

        let conversation = agent.newConversation()
        let answer = try await conversation.send(
            "Call now_time and reply with only its result."
        )
        XCTAssertTrue(answer.contains("2026-01-01"), answer)
    }

    func testStreamYieldsTypedEvents() async throws {
        let config = try XCTUnwrap(liveConfig, "set KKAGENT_SDK_* to run live tests")
        let agent = try KKAgent(
            models: config,
            options: AgentOptions(permissionMode: .auto)
        )
        let conversation = agent.newConversation()

        var sawText = false
        var sawEnd = false
        for await event in conversation.stream("Say exactly: pong") {
            switch event {
            case .text: sawText = true
            case .turnEnd: sawEnd = true
            case .error(let message): XCTFail("turn failed: \(message)")
            default: break
            }
        }
        XCTAssertTrue(sawText, "expected at least one text event")
        XCTAssertTrue(sawEnd, "expected a turnEnd event")
    }

    func testUsageGrowsAfterATurn() async throws {
        let config = try XCTUnwrap(liveConfig, "set KKAGENT_SDK_* to run live tests")
        let agent = try KKAgent(models: config, options: AgentOptions(permissionMode: .auto))
        let conversation = agent.newConversation()
        _ = try await conversation.send("Reply with one word.")
        let measured = await conversation.usage()
        let usage = try XCTUnwrap(measured, "usage is readable between turns")
        XCTAssertGreaterThan(usage.input, 0)
        XCTAssertGreaterThan(usage.output, 0)
    }
}

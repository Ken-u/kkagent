import XCTest
@testable import KKAgent

/// The host carries the model calls: nothing here opens a socket (the endpoint
/// is `model.invalid`), and the answer streams back through the transport.
final class HTTPTransportTests: XCTestCase {

    override func tearDown() {
        KKAgent.setHTTPTransport(nil)
        super.tearDown()
    }

    private static func sse(_ parts: [String]) -> [String] {
        parts.map { "data: {\"choices\":[{\"delta\":{\"content\":\"\($0)\"}}]}\n\n" }
            + ["data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n", "data: [DONE]\n\n"]
    }

    private func agent(attempts: Int? = nil) throws -> KKAgent {
        try KKAgent(
            models: ModelConfig(
                providers: [
                    ProviderSpec(
                        name: "fake",
                        kind: .openai,
                        apiKey: "sk-host",
                        baseURL: "https://model.invalid/v1",
                        customHeaders: ["x-team": "blue"]
                    )
                ],
                models: [ModelSpec(alias: "m", provider: "fake", model: "test-model", maxContextSize: 200_000)]
            ),
            options: AgentOptions(
                permissionMode: .auto,
                maxAttemptsPerStep: attempts,
                retryBaseDelaySeconds: attempts == nil ? nil : 1
            )
        )
    }

    // MARK: - A transport written by the app

    private final class Canned: HTTPTransport, @unchecked Sendable {
        private let lock = NSLock()
        private var seen: [HTTPTransportRequest] = []
        let status: Int
        let chunks: [String]

        init(status: Int = 200, chunks: [String]) {
            self.status = status
            self.chunks = chunks
        }

        var requests: [HTTPTransportRequest] {
            lock.lock()
            defer { lock.unlock() }
            return seen
        }

        func post(_ request: HTTPTransportRequest, to response: HTTPTransportResponse) async throws {
            lock.lock()
            seen.append(request)
            lock.unlock()
            try response.start(status: status, headers: ["content-type": "text/event-stream"])
            for chunk in chunks {
                try response.send(Data(chunk.utf8))
            }
        }
    }

    func testTheAppsTransportCarriesTheCallAndStreamsTheAnswerBack() async throws {
        let transport = Canned(chunks: Self.sse(["hel", "lo host"]))
        KKAgent.setHTTPTransport(transport)

        let answer = try await agent().newConversation().send("hi")
        XCTAssertEqual(answer, "hello host")

        let request = try XCTUnwrap(transport.requests.first)
        XCTAssertEqual(request.url.absoluteString, "https://model.invalid/v1/chat/completions")
        XCTAssertEqual(request.headers["authorization"], "Bearer sk-host")
        XCTAssertEqual(request.headers["x-team"], "blue")
        XCTAssertEqual(request.connectTimeout, 30)
        XCTAssertEqual(request.readIdleTimeout, 180)
        XCTAssertNil(request.totalTimeout)
        let body = try XCTUnwrap(
            JSONSerialization.jsonObject(with: request.body) as? [String: Any]
        )
        XCTAssertEqual(body["model"] as? String, "test-model")
        XCTAssertEqual(body["stream"] as? Bool, true)
    }

    func testTheServersStatusIsReportedAndNotRetriedWhenItIsPermanent() async throws {
        let transport = Canned(status: 401, chunks: [#"{"error":"bad key from the app"}"#])
        KKAgent.setHTTPTransport(transport)

        do {
            _ = try await agent().newConversation().send("hi")
            XCTFail("a rejected key must fail the turn")
        } catch {
            let message = "\(error)"
            XCTAssertTrue(message.contains("401"), message)
            XCTAssertTrue(message.contains("bad key from the app"), message)
        }
        XCTAssertEqual(transport.requests.count, 1)
    }

    func testAThrowingTransportFailsTheTurnWithItsMessage() async throws {
        struct Offline: HTTPTransport, LocalizedError {
            var errorDescription: String? { "the network is down" }
            func post(_ request: HTTPTransportRequest, to response: HTTPTransportResponse) async throws {
                throw self
            }
        }
        KKAgent.setHTTPTransport(Offline())

        // One attempt: a network error is retried with a backoff otherwise.
        let conversation = try agent(attempts: 1).newConversation()
        do {
            _ = try await conversation.send("hi")
            XCTFail("an unreachable network must fail the turn")
        } catch {
            XCTAssertTrue("\(error)".contains("the network is down"), "\(error)")
        }
    }

    // MARK: - The URLSession one

    private final class StubProtocol: URLProtocol {
        static var chunks: [String] = []
        static var authorization: String?

        override class func canInit(with request: URLRequest) -> Bool { true }
        override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

        override func startLoading() {
            Self.authorization = request.value(forHTTPHeaderField: "authorization")
            let response = HTTPURLResponse(
                url: request.url!,
                statusCode: 200,
                httpVersion: "HTTP/1.1",
                headerFields: ["Content-Type": "text/event-stream"]
            )!
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            for chunk in Self.chunks {
                client?.urlProtocol(self, didLoad: Data(chunk.utf8))
            }
            client?.urlProtocolDidFinishLoading(self)
        }

        override func stopLoading() {}
    }

    func testURLSessionTransportStreamsTheBodyThrough() async throws {
        StubProtocol.chunks = Self.sse(["via ", "URLSession"])
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [StubProtocol.self]
        KKAgent.useURLSession(URLSession(configuration: configuration))

        let answer = try await agent().newConversation().send("hi")
        XCTAssertEqual(answer, "via URLSession")
        XCTAssertEqual(StubProtocol.authorization, "Bearer sk-host")
    }
}

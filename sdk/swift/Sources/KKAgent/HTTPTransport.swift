import Foundation
import KKAgentC

// MARK: - Host-supplied network layer

/// A model call, as the library describes it.
public struct HTTPTransportRequest: Sendable {
    public var url: URL
    /// Credentials are in here (`authorization`, `x-api-key`, …): do not log it.
    public var headers: [String: String]
    /// JSON, or a multipart form for file uploads.
    public var body: Data
    public var connectTimeout: TimeInterval
    /// Longest silence between two pieces of the response before giving up.
    public var readIdleTimeout: TimeInterval?
    /// Longest the whole exchange may take; `nil` for no limit.
    public var totalTimeout: TimeInterval?
}

/// Where a transport puts the answer. Valid only inside `HTTPTransport.post`.
public final class HTTPTransportResponse: @unchecked Sendable {
    private let handle: OpaquePointer
    private let lock = NSLock()
    private var finished = false
    private var started = false

    fileprivate init(handle: OpaquePointer) {
        self.handle = handle
    }

    /// Send the status and headers. Call once, before any `send`.
    public func start(status: Int, headers: [String: String] = [:]) throws {
        try whileActive {
            let json = try KKAgent.encode(headers, label: "response headers")
            let code = json.withCString { kk_http_response_start(handle, Int32(status), $0) }
            try Self.check(code, what: "start")
            started = true
        }
    }

    /// Send the next piece of the body as soon as it arrives: streaming output
    /// depends on it. Throws `CancellationError` once the library no longer wants
    /// the response (the turn was interrupted): stop and return.
    public func send(_ data: Data) throws {
        if data.isEmpty { return }
        try whileActive {
            guard started else {
                throw KKAgentError.invalidArgument("send called before start")
            }
            let code = data.withUnsafeBytes { raw -> Int32 in
                let base = raw.bindMemory(to: UInt8.self).baseAddress
                return kk_http_response_chunk(handle, base, raw.count)
            }
            try Self.check(code, what: "send")
        }
    }

    fileprivate func fail(_ message: String) {
        lock.lock()
        defer { lock.unlock() }
        guard !finished else { return }
        message.withCString { kk_http_response_fail(handle, $0) }
    }

    /// After this, the library's pointer may be gone: refuse further use.
    fileprivate func finish() {
        lock.lock()
        finished = true
        lock.unlock()
    }

    private func whileActive(_ body: () throws -> Void) throws {
        lock.lock()
        defer { lock.unlock() }
        guard !finished else {
            throw KKAgentError.invalidArgument("the response is no longer valid")
        }
        try body()
    }

    private static func check(_ code: Int32, what: String) throws {
        switch code {
        case KK_OK: return
        case KK_ERR_CANCELLED: throw CancellationError()
        default: throw KKAgentError.invalidArgument("HTTP response \(what) was rejected (code \(code))")
        }
    }
}

/// Carries the model calls instead of the library's built-in HTTPS client, which
/// a build without the `http` feature does not even have. The library builds the
/// request and parses the answer; the transport only moves the bytes.
public protocol HTTPTransport: Sendable {
    /// Perform the POST. Call `response.start` once with the status and headers,
    /// then `response.send` for every piece of the body as it arrives, then
    /// return. Throw to fail: the message ends up in the error the agent
    /// reports, and `CancellationError` means the library asked you to stop.
    ///
    /// Report the server's status as it is: 401 and friends fail the turn at
    /// once, 429 and 5xx are retried. Redirects, proxies and certificate checks
    /// are yours.
    func post(_ request: HTTPTransportRequest, to response: HTTPTransportResponse) async throws
}

/// A transport over `URLSession`: the system's proxy settings, certificate store
/// and VPN apply, and no TLS library has to be compiled into the app.
public struct URLSessionTransport: HTTPTransport {
    private let session: URLSession

    public init(session: URLSession = .shared) {
        self.session = session
    }

    public func post(_ request: HTTPTransportRequest, to response: HTTPTransportResponse) async throws {
        var urlRequest = URLRequest(url: request.url)
        urlRequest.httpMethod = "POST"
        urlRequest.httpBody = request.body
        for (name, value) in request.headers {
            urlRequest.setValue(value, forHTTPHeaderField: name)
        }
        // `timeoutInterval` is the longest silence between two packets, which is
        // what the library's idle timeout means.
        urlRequest.timeoutInterval = request.readIdleTimeout ?? 24 * 60 * 60

        let (bytes, urlResponse) = try await session.bytes(for: urlRequest)
        guard let http = urlResponse as? HTTPURLResponse else {
            throw KKAgentError.turn("the response was not an HTTP response")
        }
        var headers: [String: String] = [:]
        for (name, value) in http.allHeaderFields {
            if let name = name as? String, let value = value as? String {
                headers[name.lowercased()] = value
            }
        }
        try response.start(status: http.statusCode, headers: headers)

        // Hand over whole lines (an SSE event ends in a blank line) or 8 KiB,
        // whichever comes first, so tokens are not held back.
        var buffer = Data()
        for try await byte in bytes {
            buffer.append(byte)
            if byte == 0x0A || buffer.count >= 8 * 1024 {
                try response.send(buffer)
                buffer.removeAll(keepingCapacity: true)
            }
        }
        try response.send(buffer)
    }
}

// MARK: - Installing it

extension KKAgent {
    /// Carry every model call of this process through `transport`. Pass `nil` to
    /// go back to the library's built-in client (when the library has one).
    ///
    /// Process-wide, and it applies to agents that already exist. A build of the
    /// library without the built-in client (`KKAGENT_FFI_FLAGS=--no-default-features
    /// ./scripts/build-swift.sh`) cannot reach the network without this.
    public static func setHTTPTransport(_ transport: HTTPTransport?) {
        HTTPTransportRegistry.shared.install(transport)
    }

    /// Shorthand for `setHTTPTransport(URLSessionTransport(session: session))`.
    public static func useURLSession(_ session: URLSession = .shared) {
        setHTTPTransport(URLSessionTransport(session: session))
    }
}

/// What the C callback's user-data pointer refers to.
private final class TransportBox: @unchecked Sendable {
    let transport: HTTPTransport
    init(_ transport: HTTPTransport) { self.transport = transport }
}

private final class HTTPTransportRegistry: @unchecked Sendable {
    static let shared = HTTPTransportRegistry()

    private let lock = NSLock()
    /// Every box ever installed. The library keeps an unretained pointer to the
    /// current one and a turn may still be using a replaced one, so none is
    /// released; there are a handful at most.
    private var boxes: [TransportBox] = []

    func install(_ transport: HTTPTransport?) {
        lock.lock()
        defer { lock.unlock() }
        guard let transport else {
            _ = kk_set_http_transport(nil, nil)
            return
        }
        let box = TransportBox(transport)
        boxes.append(box)
        let userData = Unmanaged.passUnretained(box).toOpaque()
        _ = kk_set_http_transport(kkagent_http_trampoline, userData)
    }
}

// MARK: - C trampoline

private let kkagent_http_trampoline: KkHttpFn = { userData, requestJSON, body, bodyLength, response in
    guard let userData, let requestJSON, let response else { return 1 }
    let box = Unmanaged<TransportBox>.fromOpaque(userData).takeUnretainedValue()
    let responder = HTTPTransportResponse(handle: response)
    defer { responder.finish() }

    guard
        let json = (try? JSONSerialization.jsonObject(with: Data(String(cString: requestJSON).utf8)))
            as? [String: Any],
        let urlText = json["url"] as? String,
        let url = URL(string: urlText)
    else {
        responder.fail("the library sent a request the transport could not read")
        return 1
    }
    let timeouts = json["timeouts"] as? [String: Any] ?? [:]
    func seconds(_ key: String) -> TimeInterval? {
        (timeouts[key] as? NSNumber).map { $0.doubleValue / 1000 }
    }
    let request = HTTPTransportRequest(
        url: url,
        headers: json["headers"] as? [String: String] ?? [:],
        body: body.map { Data(bytes: $0, count: bodyLength) } ?? Data(),
        connectTimeout: seconds("connect_ms") ?? 30,
        readIdleTimeout: seconds("read_idle_ms"),
        totalTimeout: seconds("total_ms")
    )

    // The callback is synchronous by contract; the transport is async. The
    // library runs this on a thread of its own, so blocking it is fine.
    final class Outcome: @unchecked Sendable { var code: Int32 = 0 }
    let outcome = Outcome()
    let semaphore = DispatchSemaphore(value: 0)
    Task.detached {
        do {
            try await box.transport.post(request, to: responder)
        } catch is CancellationError {
            outcome.code = Int32(KK_ERR_CANCELLED)
        } catch {
            responder.fail(error.localizedDescription)
            outcome.code = 1
        }
        semaphore.signal()
    }
    semaphore.wait()
    return outcome.code
}

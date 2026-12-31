# kkagent ACP Go SDK (`sdk/go`)

Official zero-dependency Go SDK for driving `kkagent acp` over bidirectional stdio JSON-RPC 2.0 (ACP v1 + `_kkagent/*` embedding-host extensions).

## Features

- `acp.Client`: full bidirectional JSON-RPC client with `context.Context` cancellation propagation (`$/cancel_request`), host tools (`_kkagent/tool/call` / `_kkagent/tool/cancel`), pre-execution tool review (`_kkagent/tool/review`), host storage (`_kkagent/store/*`), and host LLM (`_kkagent/llm/*`).
- `acp.WorkerManager`: supervises one isolated `kkagent acp` worker process + isolated workspace directory per active session, with concurrency cap and transparent cold reload via `session/load`.
- `acp.MemoryStore`: concurrency-safe reference implementation of `acp.HostStore`.

## Running Tests

```bash
cd sdk/go
KKAGENT_BIN=../../target/debug/kkagent go test -v ./...
```

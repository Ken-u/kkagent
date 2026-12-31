# kkagent-host-sdk (Rust SDK)

Official Rust async bidirectional ACP v1 + `_kkagent/*` host SDK and `AcpWorkerManager` built directly on top of the leaf wire crate `kkagent-host` (without pulling in the agent runtime).

## Features

- `AcpHostClient`: async bidirectional stdio JSON-RPC 2.0 client for `kkagent acp`
- `AcpWorkerManager`: one isolated `kkagent acp` OS worker + isolated workspace directory per active session, with transparent `session/load` reload from `HostStore`
- `HostStore` trait + `MemoryHostStore` reference implementation

## Running Tests

```bash
cargo build -p kkagent
cargo test -p kkagent-host-sdk -- --nocapture
```

# kkagent-acp (Python SDK)

Official zero-dependency Python 3.9+ SDK for driving `kkagent acp` over bidirectional stdio JSON-RPC 2.0 (ACP v1 + `_kkagent/*` embedding-host extensions).

## Features

- **`AcpHostClient`**: full async bidirectional client supporting:
  - `initialize` with `_meta["kkagent/host"]` capability & `protocolVersion` negotiation
  - `session/new`, `session/load`, `session/resume`, `session/list`, `session/close`, `session/prompt`, `session/cancel`, `session/set_mode`, `session/set_model`, `models/list`
  - Host tools (`_kkagent/tool/call`, `_kkagent/tool/cancel`, `$/cancel_request`)
  - Pre-execution tool review (`_kkagent/tool/review`)
  - Host-backed storage (`_kkagent/store/*`) + reference `MemoryHostStore`
  - Host-driven LLM calls (`_kkagent/llm/{start,next,cancel}`)
  - Streaming `session/update` callbacks
- **`AcpWorkerManager`**: multi-user, multi-session supervisor that spawns one isolated `kkagent acp` worker process + isolated workspace directory per active session, reaps idle workers to reclaim RAM, and transparently reloads sessions from `HostStore` on the next prompt.

## Quickstart (Document Library Backend Pattern)

```python
import asyncio
from kkagent_acp import (
    AcpWorkerManager,
    ExtensionOverrides,
    HostSessionMeta,
    HostToolSpec,
    MemoryHostStore,
    ToolCallRequest,
)


async def main() -> None:
    store = MemoryHostStore()  # Replace with your PostgreSQL/MySQL HostStore adapter
    async with AcpWorkerManager(
        binary="kkagent",
        config_path="/etc/kkagent/config.toml",
        workspace_root="/var/lib/doclib/workspaces",
        store=store,
        max_workers=32,
        idle_timeout_secs=300,
    ) as mgr:
        mgr.register_tool(
            HostToolSpec(
                name="doclib_search",
                description="Search documents in the document library",
                input_schema={
                    "type": "object",
                    "properties": {"query": {"type": "string"}},
                    "required": ["query"],
                },
                read_only=True,
                approval="host",
            ),
            lambda req: f"Search results for {req.input['query']} in session {req.session_id}",
        )

        sess = await mgr.create_session(
            namespace="user-42",
            host_meta=HostSessionMeta(
                role="project_evaluator",
                tool_allowlist=["Read", "Write", "Glob", "Grep", "doclib_search"],
                extensions=ExtensionOverrides(
                    load_project_instructions=False,
                    load_hooks=False,
                    load_plugins=False,
                ),
                permission_mode="auto",
            ),
        )

        result = await mgr.prompt(
            sess.session_id,
            "Evaluate the project requirements and draft a proposal in proposal.md.",
            on_update=lambda ev: print(ev.text, end="", flush=True)
            if ev.update_type == "agent_message_chunk" and ev.text
            else None,
        )
        print("\nDone:", result.stop_reason)


asyncio.run(main())
```

## Running Tests

```bash
KKAGENT_BIN=../../target/debug/kkagent python3 -m unittest discover -s tests -v
```

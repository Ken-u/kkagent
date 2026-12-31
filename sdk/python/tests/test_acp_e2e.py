from __future__ import annotations

import asyncio
import json
import os
import tempfile
import unittest
from pathlib import Path
from typing import Any, Dict, List

from kkagent_acp import (
    AcpHostClient,
    AcpWorkerManager,
    ExtensionOverrides,
    HostLlmHandler,
    HostSessionMeta,
    HostToolSpec,
    MemoryHostStore,
    SessionUpdateEvent,
    ToolCallRequest,
    ToolReviewReply,
    ToolReviewRequest,
    ToolReviewSpec,
)


def _find_kkagent_binary() -> str:
    env_bin = os.environ.get("KKAGENT_BIN")
    if env_bin and os.path.isfile(env_bin):
        return env_bin
    repo_root = Path(__file__).resolve().parents[3]
    for candidate in (
        repo_root / "target" / "debug" / "kkagent",
        repo_root / "target" / "debug" / "kkagent.exe",
        repo_root / "target" / "release" / "kkagent",
        repo_root / "target" / "release" / "kkagent.exe",
    ):
        if candidate.is_file():
            return str(candidate)
    raise unittest.SkipTest("kkagent binary not built; set KKAGENT_BIN or run cargo build -p kkagent")


def _write_host_config(config_path: Path, workspace_root: Path) -> None:
    root_json = json.dumps(str(workspace_root))
    config_path.write_text(
        f"""
default_model = "host-mock"
trusted_workspaces = [{root_json}]

[providers.host]
type = "host"

[models.host-mock]
provider = "host"
model = "mock-model"
max_context_size = 128000

[models.host-fast]
provider = "host"
model = "mock-fast"
max_context_size = 128000

[tools]
path_guard_mode = "strict"

[sandbox]
mode = "process"

[storage]
backend = "host"

[extensions]
load_project_instructions = false
load_hooks = false
load_plugins = false

[agent_roles.evaluator]
system_prompt = "You are a project evaluator."
prompt_mode = "replace"
tools = ["Read", "Write", "doclib_search", "doclib_write"]
permission_mode = "auto"
""".strip()
        + "\n",
        encoding="utf-8",
    )


class ScriptedHostLlm(HostLlmHandler):
    """Deterministic host-side LLM that drives tool calls and replies without network."""

    def __init__(self) -> None:
        self._next_id = 1
        self._streams: Dict[str, List[Dict[str, Any]]] = {}
        self.seen_requests: List[Dict[str, Any]] = []

    async def start(self, params: Dict[str, Any]) -> Dict[str, Any]:
        self.seen_requests.append(params)
        stream_id = f"py-stream-{self._next_id}"
        self._next_id += 1
        messages = params.get("messages") or []
        last_msg = messages[-1] if messages else {}
        last_content = last_msg.get("content") or []

        # If the previous message already carries a tool_result, emit the final text.
        tool_results = [
            b for b in last_content if isinstance(b, dict) and b.get("type") == "tool_result"
        ]
        if tool_results:
            summary = " | ".join(
                f"{'ERR' if b.get('is_error') else 'OK'}:{b.get('content', '')}"
                for b in tool_results
            )
            events = [
                {"type": "text_delta", "text": f"FINAL({summary})"},
                {
                    "type": "message_end",
                    "usage": {"inputTokens": 12, "outputTokens": 6},
                    "stopReason": "end_turn",
                },
            ]
        else:
            user_text = ""
            for b in last_content:
                if isinstance(b, dict) and b.get("type") == "text":
                    user_text += str(b.get("text", ""))
            if "DENY_ME" in user_text:
                tool_name = "Write"
                tool_args = {"path": "blocked.txt", "content": "should not be written"}
            elif "HISTORY_CHECK" in user_text:
                events = [
                    {"type": "text_delta", "text": f"HISTORY_LEN={len(messages)}"},
                    {
                        "type": "message_end",
                        "usage": {"inputTokens": 15, "outputTokens": 5},
                        "stopReason": "end_turn",
                    },
                ]
                self._streams[stream_id] = events
                return {"streamId": stream_id}
            else:
                tool_name = "doclib_search"
                tool_args = {"query": user_text.strip()}

            call_id = f"call-{self._next_id}"
            events = [
                {"type": "tool_use_start", "id": call_id, "name": tool_name},
                {
                    "type": "tool_use_input_delta",
                    "id": call_id,
                    "delta": json.dumps(tool_args),
                },
                {"type": "tool_use_end", "id": call_id},
                {
                    "type": "message_end",
                    "usage": {"inputTokens": 10, "outputTokens": 8},
                    "stopReason": "tool_use",
                },
            ]

        self._streams[stream_id] = events
        return {"streamId": stream_id}

    async def next(self, params: Dict[str, Any]) -> Dict[str, Any]:
        stream_id = str(params.get("streamId", ""))
        events = self._streams.pop(stream_id, [])
        return {"events": events, "done": True}


class AcpPythonSdkE2ETest(unittest.TestCase):
    def test_host_tools_review_and_storage_e2e(self) -> None:
        binary = _find_kkagent_binary()

        async def _run() -> None:
            with tempfile.TemporaryDirectory(prefix="kk-py-acp-") as tmp:
                tmp_path = Path(tmp).resolve()
                ws_dir = tmp_path / "ws-1"
                ws_dir.mkdir(parents=True)
                cfg_path = tmp_path / "config.toml"
                _write_host_config(cfg_path, tmp_path)

                store = MemoryHostStore()
                llm = ScriptedHostLlm()
                reviewed: List[ToolReviewRequest] = []
                executed_writes: List[ToolCallRequest] = []

                async def review(req: ToolReviewRequest) -> ToolReviewReply:
                    reviewed.append(req)
                    if req.name == "Write":
                        return ToolReviewReply.deny("write blocked by host reviewer")
                    return ToolReviewReply.allow()

                async with AcpHostClient(
                    binary,
                    config_path=str(cfg_path),
                    storage="host",
                    env={"KKAGENT_HOME": str(tmp_path / "kkagent-home")},
                    store=store,
                    store_events=True,
                    llm=llm,
                    on_tool_review=review,
                ) as client:
                    client.register_tool(
                        HostToolSpec(
                            name="doclib_search",
                            description="Search project docs",
                            input_schema={
                                "type": "object",
                                "properties": {"query": {"type": "string"}},
                                "required": ["query"],
                            },
                            read_only=True,
                        ),
                        lambda req: f"hit:{req.input.get('query')}@{Path(req.cwd).name}",
                    )
                    client.register_tool(
                        HostToolSpec(
                            name="doclib_write",
                            description="Write doc",
                            read_only=False,
                        ),
                        lambda req: (executed_writes.append(req), "written")[1],
                    )

                    init = await client.initialize()
                    assert init.host_capabilities is not None
                    self.assertEqual(init.host_capabilities.protocol_version, 1)
                    self.assertTrue(init.host_capabilities.tools)
                    self.assertTrue(init.host_capabilities.tool_review)
                    self.assertTrue(init.host_capabilities.llm)
                    self.assertTrue(init.host_capabilities.store.sessions)
                    self.assertTrue(init.host_capabilities.store.events)

                    sess = await client.session_new(
                        str(ws_dir),
                        host_meta=HostSessionMeta(
                            role="evaluator",
                            extensions=ExtensionOverrides(
                                load_project_instructions=False,
                                load_hooks=False,
                                load_plugins=False,
                            ),
                            tool_review=ToolReviewSpec(mode="all"),
                        ),
                    )
                    sid = sess["sessionId"]

                    # Verify standard ACP v1 configOptions + models/list + set_config_option.
                    cfg_opts = {o["category"]: o for o in sess.get("configOptions", [])}
                    self.assertEqual(cfg_opts["model"]["currentValue"], "host-mock")
                    self.assertIn("thought_level", cfg_opts)
                    catalog = await client.models_list()
                    model_ids = [m.get("id") or m.get("alias") for m in catalog.get("models", [])]
                    self.assertIn("host-fast", model_ids)
                    updated_cfg = await client.session_set_config_option(sid, "model", "host-fast")
                    updated_map = {o["category"]: o for o in updated_cfg.get("configOptions", [])}
                    self.assertEqual(updated_map["model"]["currentValue"], "host-fast")
                    thought_cfg = await client.session_set_config_option(sid, "thought_level", "high")
                    thought_map = {o["category"]: o for o in thought_cfg.get("configOptions", [])}
                    self.assertEqual(thought_map["thought_level"]["currentValue"], "high")

                    updates: List[SessionUpdateEvent] = []
                    res = await client.session_prompt(
                        sid, "project-alpha", on_update=updates.append, timeout=30.0
                    )
                    self.assertEqual(res.stop_reason, "end_turn")
                    self.assertIn("hit:project-alpha@ws-1", res.text)
                    self.assertEqual(llm.seen_requests[0]["model"], "mock-fast")
                    self.assertTrue(
                        any(u.update_type == "agent_message_chunk" for u in updates)
                    )

                    # Denied built-in Write must not touch disk.
                    res2 = await client.session_prompt(sid, "DENY_ME", timeout=30.0)
                    self.assertEqual(res2.stop_reason, "end_turn")
                    self.assertFalse((ws_dir / "blocked.txt").exists())
                    self.assertIn("write blocked by host reviewer", res2.text)
                    self.assertTrue(any(r.name == "Write" for r in reviewed))

                    # Verify host store captured the session & messages.
                    stored_sess = await store.get_session(sid)
                    self.assertIsNotNone(stored_sess)
                    stored_msgs = await store.load_messages(sid)
                    self.assertGreaterEqual(len(stored_msgs), 4)

                    await client.session_close(sid)

        asyncio.run(_run())

    def test_worker_manager_multi_session_isolation_and_reload(self) -> None:
        binary = _find_kkagent_binary()

        async def _run() -> None:
            with tempfile.TemporaryDirectory(prefix="kk-py-mgr-") as tmp:
                tmp_path = Path(tmp).resolve()
                ws_root = tmp_path / "workspaces"
                ws_root.mkdir(parents=True)
                cfg_path = tmp_path / "config.toml"
                _write_host_config(cfg_path, ws_root)

                store = MemoryHostStore()
                llm = ScriptedHostLlm()

                async with AcpWorkerManager(
                    binary,
                    workspace_root=ws_root,
                    config_path=str(cfg_path),
                    env={"KKAGENT_HOME": str(tmp_path / "kkagent-home")},
                    store=store,
                    llm=llm,
                    max_workers=4,
                    idle_timeout_secs=60.0,
                ) as mgr:
                    mgr.register_tool(
                        HostToolSpec(
                            name="doclib_search",
                            description="Search docs",
                            read_only=True,
                        ),
                        lambda req: f"ws={Path(req.cwd).parent.name}:{req.input.get('query')}",
                    )

                    meta = HostSessionMeta(
                        role="evaluator",
                        tool_allowlist=["Read", "doclib_search"],
                        extensions=ExtensionOverrides(
                            load_project_instructions=False,
                            load_hooks=False,
                            load_plugins=False,
                        ),
                    )
                    s_a, s_b = await asyncio.gather(
                        mgr.create_session(namespace="user-a", host_meta=meta),
                        mgr.create_session(namespace="user-b", host_meta=meta),
                    )
                    self.assertNotEqual(s_a.workspace, s_b.workspace)

                    r_a, r_b = await asyncio.gather(
                        mgr.prompt(s_a.session_id, "doc-A", timeout=30.0),
                        mgr.prompt(s_b.session_id, "doc-B", timeout=30.0),
                    )
                    self.assertIn("ws=user-a:doc-A", r_a.text)
                    self.assertIn("ws=user-b:doc-B", r_b.text)

                    # Suspend user-a's worker process, then send a new prompt:
                    # manager must spawn a fresh worker and session/load from HostStore.
                    await mgr.suspend_worker(s_a.session_id)
                    self.assertIsNone(s_a.client)

                    r_a2 = await mgr.prompt(s_a.session_id, "HISTORY_CHECK", timeout=30.0)
                    self.assertEqual(r_a2.stop_reason, "end_turn")
                    # Prior turn messages + new user message => > 1 message in LLM context.
                    self.assertIn("HISTORY_LEN=", r_a2.text)
                    hist_len = int(r_a2.text.split("HISTORY_LEN=")[1].strip())
                    self.assertGreaterEqual(hist_len, 3)

                    await mgr.close_session(s_a.session_id, remove_workspace=True)
                    self.assertFalse(Path(s_a.workspace).exists())

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()

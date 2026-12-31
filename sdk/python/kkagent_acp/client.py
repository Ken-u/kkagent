from __future__ import annotations

import asyncio
import inspect
import json
import os
from typing import Any, Awaitable, Callable, Dict, List, Optional, Sequence, Tuple, Union

from .store import HostStore, dispatch_store_request
from .types import (
    ERROR_INTERNAL,
    ERROR_METHOD_NOT_FOUND,
    HOST_META_KEY,
    HOST_PROTOCOL_VERSION,
    METHOD_HOST_LLM_CANCEL,
    METHOD_HOST_LLM_NEXT,
    METHOD_HOST_LLM_START,
    METHOD_HOST_TOOL_CALL,
    METHOD_HOST_TOOL_CANCEL,
    METHOD_HOST_TOOL_REVIEW,
    METHOD_STORE_PREFIX,
    AcpRpcError,
    HostCapabilities,
    HostSessionMeta,
    HostStoreCapabilities,
    HostToolSpec,
    InitializeResult,
    PromptResult,
    SessionUpdateEvent,
    ToolCallRequest,
    ToolCallResult,
    ToolReviewReply,
    ToolReviewRequest,
)

ToolHandler = Callable[
    [ToolCallRequest],
    Union[Any, Awaitable[Any]],
]
ReviewHandler = Callable[
    [ToolReviewRequest],
    Union[ToolReviewReply, Dict[str, Any], Awaitable[Union[ToolReviewReply, Dict[str, Any]]]],
]
PermissionHandler = Callable[
    [Dict[str, Any]],
    Union[Dict[str, Any], Awaitable[Dict[str, Any]]],
]
InputHandler = Callable[
    [Dict[str, Any]],
    Union[Dict[str, Any], Awaitable[Dict[str, Any]]],
]
UpdateHandler = Callable[
    [SessionUpdateEvent],
    Union[None, Awaitable[None]],
]


class HostLlmHandler:
    """Base class for serving `_kkagent/llm/{start,next,cancel}` calls."""

    async def start(self, params: Dict[str, Any]) -> Dict[str, Any]:
        raise AcpRpcError(ERROR_METHOD_NOT_FOUND, "host llm start not implemented")

    async def next(self, params: Dict[str, Any]) -> Dict[str, Any]:
        raise AcpRpcError(ERROR_METHOD_NOT_FOUND, "host llm next not implemented")

    async def cancel(self, stream_id: str) -> None:
        return None


async def _maybe_await(value: Any) -> Any:
    if inspect.isawaitable(value):
        return await value
    return value


def _normalize_tool_result(raw: Any) -> Dict[str, Any]:
    if isinstance(raw, ToolCallResult):
        return raw.to_wire()
    if isinstance(raw, dict) and ("content" in raw or "isError" in raw):
        return raw
    if isinstance(raw, str):
        return {"content": raw}
    return {"content": json.dumps(raw, ensure_ascii=False)}


class AcpHostClient:
    """Async bidirectional JSON-RPC 2.0 client for `kkagent acp`.

    Handles standard ACP v1 calls (client -> agent) and `_kkagent/*` host
    extension callbacks (agent -> client) concurrently over a single stdio
    subprocess transport.
    """

    def __init__(
        self,
        binary: str = "kkagent",
        *,
        config_path: Optional[str] = None,
        role: Optional[str] = None,
        storage: Optional[str] = None,
        no_project_instructions: bool = False,
        no_hooks: bool = False,
        no_plugins: bool = False,
        extra_args: Optional[Sequence[str]] = None,
        env: Optional[Dict[str, str]] = None,
        cwd: Optional[str] = None,
        client_name: str = "kkagent-python-sdk",
        client_version: str = "0.1.0",
        store: Optional[HostStore] = None,
        store_events: bool = False,
        llm: Optional[HostLlmHandler] = None,
        on_tool_review: Optional[ReviewHandler] = None,
        on_permission: Optional[PermissionHandler] = None,
        on_input: Optional[InputHandler] = None,
        on_update: Optional[UpdateHandler] = None,
        stderr_handler: Optional[Callable[[str], None]] = None,
    ) -> None:
        self.binary = binary
        self.config_path = config_path
        self.role = role
        self.storage = storage
        self.no_project_instructions = no_project_instructions
        self.no_hooks = no_hooks
        self.no_plugins = no_plugins
        self.extra_args = list(extra_args or [])
        self.env = env
        self.cwd = cwd
        self.client_name = client_name
        self.client_version = client_version
        self.store = store
        self.store_events = store_events
        self.llm = llm
        self.on_tool_review = on_tool_review
        self.on_permission = on_permission
        self.on_input = on_input
        self.on_update = on_update
        self.stderr_handler = stderr_handler

        self._tools: Dict[str, Tuple[HostToolSpec, ToolHandler]] = {}
        self._proc: Optional[asyncio.subprocess.Process] = None
        self._reader_task: Optional[asyncio.Task[None]] = None
        self._stderr_task: Optional[asyncio.Task[None]] = None
        self._write_lock = asyncio.Lock()
        self._next_id = 1
        self._pending: Dict[str, asyncio.Future[Any]] = {}
        self._inflight_incoming: Dict[str, asyncio.Task[None]] = {}
        self._inflight_tools: Dict[Tuple[str, str], asyncio.Task[None]] = {}
        self._session_update_listeners: Dict[str, List[UpdateHandler]] = {}
        self._closed = False
        self._stderr_lines: List[str] = []

    def register_tool(
        self,
        spec: HostToolSpec,
        handler: ToolHandler,
    ) -> None:
        """Register a host tool exposed to sessions via `_meta['kkagent/host'].hostTools`."""
        self._tools[spec.name] = (spec, handler)

    def tool_specs(self) -> List[HostToolSpec]:
        return [spec for spec, _ in self._tools.values()]

    @property
    def stderr_tail(self) -> str:
        return "\n".join(self._stderr_lines[-50:])

    @property
    def is_running(self) -> bool:
        return self._proc is not None and self._proc.returncode is None and not self._closed

    def _build_args(self) -> List[str]:
        args: List[str] = []
        if self.config_path:
            args.extend(["--config", self.config_path])
        args.append("acp")
        if self.role:
            args.extend(["--role", self.role])
        if self.no_project_instructions:
            args.append("--no-project-instructions")
        if self.no_hooks:
            args.append("--no-hooks")
        if self.no_plugins:
            args.append("--no-plugins")
        if self.storage:
            args.extend(["--storage", self.storage])
        args.extend(self.extra_args)
        return args

    async def start(self) -> None:
        if self._proc is not None:
            return
        env = dict(os.environ)
        if self.env:
            env.update(self.env)
        self._proc = await asyncio.create_subprocess_exec(
            self.binary,
            *self._build_args(),
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            cwd=self.cwd,
            env=env,
            limit=16 * 1024 * 1024,
        )
        self._reader_task = asyncio.create_task(self._read_stdout_loop())
        self._stderr_task = asyncio.create_task(self._read_stderr_loop())

    async def initialize(
        self,
        capabilities: Optional[HostCapabilities] = None,
        *,
        timeout: float = 30.0,
    ) -> InitializeResult:
        if self._proc is None:
            await self.start()
        if capabilities is None:
            capabilities = HostCapabilities(
                tools=bool(self._tools),
                tool_review=self.on_tool_review is not None,
                llm=self.llm is not None,
                store=HostStoreCapabilities(
                    sessions=self.store is not None,
                    events=self.store is not None and self.store_events,
                ),
                protocol_version=HOST_PROTOCOL_VERSION,
            )
        params: Dict[str, Any] = {
            "protocolVersion": 1,
            "clientInfo": {
                "name": self.client_name,
                "version": self.client_version,
            },
            "_meta": {HOST_META_KEY: capabilities.to_wire()},
        }
        raw = await self.request("initialize", params, timeout=timeout)
        meta = (raw.get("_meta") or {}).get(HOST_META_KEY)
        host_caps = HostCapabilities.from_wire(meta) if isinstance(meta, dict) else None
        if capabilities.protocol_version is not None:
            if host_caps is None or host_caps.protocol_version != capabilities.protocol_version:
                raise RuntimeError(
                    f"kkagent binary did not echo expected host protocolVersion "
                    f"{capabilities.protocol_version} (got {host_caps})"
                )
        return InitializeResult(
            protocol_version=int(raw.get("protocolVersion", 1)),
            agent_info=dict(raw.get("agentInfo") or {}),
            agent_capabilities=dict(raw.get("agentCapabilities") or {}),
            host_capabilities=host_caps,
            raw=raw,
        )

    async def __aenter__(self) -> AcpHostClient:
        await self.start()
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        await self.close()

    async def session_new(
        self,
        cwd: str,
        *,
        host_meta: Optional[HostSessionMeta] = None,
        mcp_servers: Optional[List[Dict[str, Any]]] = None,
        initial_message: Optional[Any] = None,
        include_registered_tools: bool = True,
        timeout: float = 30.0,
    ) -> Dict[str, Any]:
        params = self._session_params(
            cwd=cwd,
            host_meta=host_meta,
            mcp_servers=mcp_servers,
            include_registered_tools=include_registered_tools,
        )
        if initial_message is not None:
            params["initialMessage"] = initial_message
        return await self.request("session/new", params, timeout=timeout)

    async def session_load(
        self,
        session_id: str,
        cwd: str,
        *,
        host_meta: Optional[HostSessionMeta] = None,
        mcp_servers: Optional[List[Dict[str, Any]]] = None,
        replay: bool = False,
        include_registered_tools: bool = True,
        timeout: float = 30.0,
    ) -> Dict[str, Any]:
        meta = self._clone_meta_with_replay(host_meta, replay)
        params = self._session_params(
            cwd=cwd,
            host_meta=meta,
            mcp_servers=mcp_servers,
            include_registered_tools=include_registered_tools,
        )
        params["sessionId"] = session_id
        return await self.request("session/load", params, timeout=timeout)

    async def session_resume(
        self,
        session_id: str,
        cwd: str,
        *,
        host_meta: Optional[HostSessionMeta] = None,
        mcp_servers: Optional[List[Dict[str, Any]]] = None,
        include_registered_tools: bool = True,
        timeout: float = 30.0,
    ) -> Dict[str, Any]:
        params = self._session_params(
            cwd=cwd,
            host_meta=host_meta,
            mcp_servers=mcp_servers,
            include_registered_tools=include_registered_tools,
        )
        params["sessionId"] = session_id
        return await self.request("session/resume", params, timeout=timeout)

    async def session_list(
        self, cwd: Optional[str] = None, *, timeout: float = 30.0
    ) -> Dict[str, Any]:
        params: Dict[str, Any] = {}
        if cwd is not None:
            params["cwd"] = cwd
        return await self.request("session/list", params, timeout=timeout)

    async def session_close(self, session_id: str, *, timeout: float = 30.0) -> Dict[str, Any]:
        return await self.request("session/close", {"sessionId": session_id}, timeout=timeout)

    async def session_delete(self, session_id: str, *, timeout: float = 30.0) -> Dict[str, Any]:
        return await self.request("session/delete", {"sessionId": session_id}, timeout=timeout)

    async def session_set_mode(
        self, session_id: str, mode_id: str, *, timeout: float = 30.0
    ) -> Dict[str, Any]:
        return await self.request(
            "session/set_mode",
            {"sessionId": session_id, "modeId": mode_id},
            timeout=timeout,
        )

    async def session_set_model(
        self, session_id: str, model_id: str, *, timeout: float = 30.0
    ) -> Dict[str, Any]:
        return await self.request(
            "session/set_model",
            {"sessionId": session_id, "modelId": model_id},
            timeout=timeout,
        )

    async def session_set_config_option(
        self, session_id: str, config_id: str, value: str, *, timeout: float = 30.0
    ) -> Dict[str, Any]:
        return await self.request(
            "session/set_config_option",
            {"sessionId": session_id, "configId": config_id, "value": value},
            timeout=timeout,
        )

    async def models_list(self, *, timeout: float = 30.0) -> Dict[str, Any]:
        return await self.request("models/list", {}, timeout=timeout)

    async def session_cancel(self, session_id: str) -> None:
        await self.notify("session/cancel", {"sessionId": session_id})

    async def session_prompt(
        self,
        session_id: str,
        prompt: Union[str, List[Dict[str, Any]]],
        *,
        on_update: Optional[UpdateHandler] = None,
        timeout: Optional[float] = None,
    ) -> PromptResult:
        blocks = (
            [{"type": "text", "text": prompt}]
            if isinstance(prompt, str)
            else list(prompt)
        )
        updates: List[SessionUpdateEvent] = []
        text_parts: List[str] = []

        async def _capture(event: SessionUpdateEvent) -> None:
            updates.append(event)
            if event.update_type == "agent_message_chunk" and event.text is not None:
                text_parts.append(event.text)
            if on_update is not None:
                await _maybe_await(on_update(event))

        listeners = self._session_update_listeners.setdefault(session_id, [])
        listeners.append(_capture)
        try:
            raw = await self.request(
                "session/prompt",
                {"sessionId": session_id, "prompt": blocks},
                timeout=timeout,
            )
            return PromptResult(
                stop_reason=str(raw.get("stopReason", "end_turn")),
                text="".join(text_parts),
                updates=updates,
                raw=raw,
            )
        finally:
            try:
                listeners.remove(_capture)
            except ValueError:
                pass
            if not listeners:
                self._session_update_listeners.pop(session_id, None)

    async def request(
        self,
        method: str,
        params: Optional[Dict[str, Any]] = None,
        *,
        timeout: Optional[float] = 60.0,
    ) -> Dict[str, Any]:
        if self._proc is None or self._proc.stdin is None:
            raise RuntimeError("AcpHostClient is not started")
        req_id = self._next_id
        self._next_id += 1
        key = str(req_id)
        loop = asyncio.get_running_loop()
        fut: asyncio.Future[Any] = loop.create_future()
        self._pending[key] = fut
        payload = {
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params if params is not None else {},
        }
        try:
            await self._write_json(payload)
            if timeout is None:
                result = await fut
            else:
                result = await asyncio.wait_for(fut, timeout=timeout)
            return result if isinstance(result, dict) else {"value": result}
        finally:
            self._pending.pop(key, None)

    async def notify(self, method: str, params: Optional[Dict[str, Any]] = None) -> None:
        if self._proc is None or self._proc.stdin is None:
            raise RuntimeError("AcpHostClient is not started")
        payload = {
            "jsonrpc": "2.0",
            "method": method,
            "params": params if params is not None else {},
        }
        await self._write_json(payload)

    async def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        for task in list(self._inflight_incoming.values()):
            task.cancel()
        self._inflight_incoming.clear()
        self._inflight_tools.clear()

        if self._proc is not None:
            if self._proc.stdin is not None and not self._proc.stdin.is_closing():
                try:
                    self._proc.stdin.close()
                except Exception:
                    pass
            try:
                await asyncio.wait_for(self._proc.wait(), timeout=3.0)
            except asyncio.TimeoutError:
                self._proc.terminate()
                try:
                    await asyncio.wait_for(self._proc.wait(), timeout=2.0)
                except asyncio.TimeoutError:
                    self._proc.kill()
                    await self._proc.wait()

        for task in (self._reader_task, self._stderr_task):
            if task is not None:
                task.cancel()
                try:
                    await task
                except BaseException:
                    pass
        self._fail_pending(RuntimeError("ACP connection closed"))

    def _clone_meta_with_replay(
        self, host_meta: Optional[HostSessionMeta], replay: bool
    ) -> HostSessionMeta:
        if host_meta is None:
            return HostSessionMeta(replay=replay)
        return HostSessionMeta(
            role=host_meta.role,
            tool_allowlist=list(host_meta.tool_allowlist)
            if host_meta.tool_allowlist is not None
            else None,
            host_tools=list(host_meta.host_tools),
            extensions=host_meta.extensions,
            permission_mode=host_meta.permission_mode,
            tool_review=host_meta.tool_review,
            replay=replay if host_meta.replay is None else host_meta.replay,
        )

    def _session_params(
        self,
        *,
        cwd: str,
        host_meta: Optional[HostSessionMeta],
        mcp_servers: Optional[List[Dict[str, Any]]],
        include_registered_tools: bool,
    ) -> Dict[str, Any]:
        params: Dict[str, Any] = {
            "cwd": cwd,
            "mcpServers": list(mcp_servers or []),
        }
        meta = host_meta or HostSessionMeta()
        wire_meta = meta.to_wire()
        if include_registered_tools and self._tools:
            existing_names = {t.get("name") for t in wire_meta.get("hostTools", [])}
            extra = [
                spec.to_wire()
                for name, (spec, _) in self._tools.items()
                if name not in existing_names
            ]
            if extra:
                wire_meta.setdefault("hostTools", []).extend(extra)
        if wire_meta:
            params["_meta"] = {HOST_META_KEY: wire_meta}
        return params

    async def _write_json(self, obj: Dict[str, Any]) -> None:
        assert self._proc is not None and self._proc.stdin is not None
        line = (json.dumps(obj, separators=(",", ":"), ensure_ascii=False) + "\n").encode("utf-8")
        async with self._write_lock:
            self._proc.stdin.write(line)
            await self._proc.stdin.drain()

    def _fail_pending(self, exc: Exception) -> None:
        for fut in list(self._pending.values()):
            if not fut.done():
                fut.set_exception(exc)
        self._pending.clear()

    async def _read_stderr_loop(self) -> None:
        assert self._proc is not None and self._proc.stderr is not None
        while True:
            raw = await self._proc.stderr.readline()
            if not raw:
                break
            line = raw.decode("utf-8", errors="replace").rstrip("\r\n")
            self._stderr_lines.append(line)
            if len(self._stderr_lines) > 200:
                del self._stderr_lines[:-200]
            if self.stderr_handler is not None:
                try:
                    self.stderr_handler(line)
                except Exception:
                    pass

    async def _read_stdout_loop(self) -> None:
        assert self._proc is not None and self._proc.stdout is not None
        try:
            while True:
                raw = await self._proc.stdout.readline()
                if not raw:
                    break
                text = raw.decode("utf-8", errors="replace").strip()
                if not text:
                    continue
                try:
                    msg = json.loads(text)
                except json.JSONDecodeError:
                    continue
                if not isinstance(msg, dict):
                    continue
                if "method" not in msg and "id" in msg:
                    self._handle_response(msg)
                elif "method" in msg and msg.get("id") is None:
                    asyncio.create_task(self._handle_notification(msg))
                elif "method" in msg and "id" in msg:
                    req_id = msg["id"]
                    key = str(req_id)
                    task = asyncio.create_task(self._handle_incoming_request(req_id, msg))
                    self._inflight_incoming[key] = task
        finally:
            self._fail_pending(
                RuntimeError(
                    f"kkagent acp process exited (code={self._proc.returncode}): {self.stderr_tail}"
                )
            )

    def _handle_response(self, msg: Dict[str, Any]) -> None:
        key = str(msg.get("id"))
        fut = self._pending.get(key)
        if fut is None or fut.done():
            return
        if "error" in msg and msg["error"] is not None:
            err = msg["error"]
            if isinstance(err, dict):
                fut.set_exception(
                    AcpRpcError(
                        int(err.get("code", ERROR_INTERNAL)),
                        str(err.get("message", "unknown error")),
                        err.get("data"),
                    )
                )
            else:
                fut.set_exception(AcpRpcError(ERROR_INTERNAL, str(err)))
        else:
            fut.set_result(msg.get("result"))

    async def _handle_notification(self, msg: Dict[str, Any]) -> None:
        method = str(msg.get("method", ""))
        params = msg.get("params") if isinstance(msg.get("params"), dict) else {}
        if method == "session/update":
            sid = str(params.get("sessionId", ""))
            update = params.get("update") if isinstance(params.get("update"), dict) else {}
            event = SessionUpdateEvent(
                session_id=sid,
                update_type=str(update.get("sessionUpdate", "")),
                raw=update,
            )
            if self.on_update is not None:
                try:
                    await _maybe_await(self.on_update(event))
                except Exception:
                    pass
            for listener in list(self._session_update_listeners.get(sid, [])):
                try:
                    await _maybe_await(listener(event))
                except Exception:
                    pass
        elif method == METHOD_HOST_TOOL_CANCEL:
            key = (str(params.get("sessionId", "")), str(params.get("toolCallId", "")))
            task = self._inflight_tools.pop(key, None)
            if task is not None:
                task.cancel()
        elif method == METHOD_HOST_LLM_CANCEL:
            if self.llm is not None:
                await self.llm.cancel(str(params.get("streamId", "")))
        elif method == "$/cancel_request":
            key = str(params.get("id", ""))
            task = self._inflight_incoming.pop(key, None)
            if task is not None:
                task.cancel()

    async def _handle_incoming_request(self, req_id: Any, msg: Dict[str, Any]) -> None:
        key = str(req_id)
        method = str(msg.get("method", ""))
        params = msg.get("params") if isinstance(msg.get("params"), dict) else {}
        tool_key: Optional[Tuple[str, str]] = None
        if method == METHOD_HOST_TOOL_CALL:
            tool_key = (str(params.get("sessionId", "")), str(params.get("toolCallId", "")))
            cur = asyncio.current_task()
            if cur is not None:
                self._inflight_tools[tool_key] = cur
        try:
            result = await self._dispatch_incoming(method, params)
            await self._write_json({"jsonrpc": "2.0", "id": req_id, "result": result})
        except asyncio.CancelledError:
            try:
                await self._write_json(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {"code": -32800, "message": "request cancelled"},
                    }
                )
            except Exception:
                pass
        except (ConnectionResetError, BrokenPipeError):
            pass
        except AcpRpcError as exc:
            try:
                await self._write_json(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {"code": exc.code, "message": exc.message},
                    }
                )
            except (ConnectionResetError, BrokenPipeError):
                pass
        except Exception as exc:
            try:
                await self._write_json(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {"code": ERROR_INTERNAL, "message": str(exc)},
                    }
                )
            except (ConnectionResetError, BrokenPipeError):
                pass
        finally:
            self._inflight_incoming.pop(key, None)
            if tool_key is not None:
                self._inflight_tools.pop(tool_key, None)

    async def _dispatch_incoming(self, method: str, params: Dict[str, Any]) -> Any:
        if method == METHOD_HOST_TOOL_CALL:
            req = ToolCallRequest.from_wire(params)
            entry = self._tools.get(req.name)
            if entry is None:
                return ToolCallResult(
                    content=f"Unknown host tool: {req.name}", is_error=True
                ).to_wire()
            _, handler = entry
            try:
                raw = await _maybe_await(handler(req))
                return _normalize_tool_result(raw)
            except Exception as exc:
                return ToolCallResult(content=str(exc), is_error=True).to_wire()

        if method == METHOD_HOST_TOOL_REVIEW:
            if self.on_tool_review is None:
                return ToolReviewReply.deny("no tool reviewer configured").to_wire()
            req = ToolReviewRequest.from_wire(params)
            try:
                reply = await _maybe_await(self.on_tool_review(req))
                if isinstance(reply, ToolReviewReply):
                    return reply.to_wire()
                if isinstance(reply, dict):
                    return reply
                return ToolReviewReply.deny("invalid tool review reply").to_wire()
            except Exception as exc:
                return ToolReviewReply.deny(f"tool review error: {exc}").to_wire()

        if method.startswith(METHOD_STORE_PREFIX):
            if self.store is None:
                raise AcpRpcError(ERROR_METHOD_NOT_FOUND, "host store not configured")
            return await dispatch_store_request(self.store, method, params)

        if method == METHOD_HOST_LLM_START:
            if self.llm is None:
                raise AcpRpcError(ERROR_METHOD_NOT_FOUND, "host llm not configured")
            return await self.llm.start(params)

        if method == METHOD_HOST_LLM_NEXT:
            if self.llm is None:
                raise AcpRpcError(ERROR_METHOD_NOT_FOUND, "host llm not configured")
            return await self.llm.next(params)

        if method == "session/request_permission":
            if self.on_permission is not None:
                return await _maybe_await(self.on_permission(params))
            options = params.get("options") or []
            for opt in options:
                if isinstance(opt, dict) and opt.get("kind") in ("reject_once", "reject_always"):
                    return {"outcome": {"outcome": "selected", "optionId": opt.get("optionId")}}
            return {"outcome": {"outcome": "cancelled"}}

        if method == "session/request_input":
            if self.on_input is not None:
                return await _maybe_await(self.on_input(params))
            return {"answers": {}}

        raise AcpRpcError(ERROR_METHOD_NOT_FOUND, f"Method not found: {method}")

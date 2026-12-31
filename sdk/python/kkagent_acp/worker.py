from __future__ import annotations

import asyncio
import os
import re
import shutil
import time
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Sequence, Tuple, Union

from .client import (
    AcpHostClient,
    HostLlmHandler,
    InputHandler,
    PermissionHandler,
    ReviewHandler,
    ToolHandler,
    UpdateHandler,
)
from .store import HostStore
from .types import HostSessionMeta, HostToolSpec, PromptResult

_SAFE_SEGMENT_RE = re.compile(r"^[A-Za-z0-9._-]{1,128}$")


@dataclass
class ManagedSession:
    session_id: str
    workspace: str
    host_meta: Optional[HostSessionMeta] = None
    mcp_servers: List[Dict[str, Any]] = field(default_factory=list)
    client: Optional[AcpHostClient] = None
    last_active: float = field(default_factory=time.monotonic)
    busy: bool = False
    lock: asyncio.Lock = field(default_factory=asyncio.Lock)


class AcpWorkerManager:
    """Multi-user, multi-session supervisor running one isolated `kkagent acp`
    worker process per active session.

    - Each session gets its own OS process + isolated workspace directory.
    - Idle workers are reaped after `idle_timeout_secs`, freeing RAM while
      preserving session history in the shared `HostStore`.
    - Subsequent prompts to a reaped session automatically spawn a fresh
      worker and restore state via `session/load` (`replay=False`).
    """

    def __init__(
        self,
        binary: str = "kkagent",
        *,
        workspace_root: Optional[Union[str, Path]] = None,
        store: Optional[HostStore] = None,
        store_events: bool = False,
        config_path: Optional[str] = None,
        role: Optional[str] = None,
        storage: Optional[str] = None,
        no_project_instructions: bool = False,
        no_hooks: bool = False,
        no_plugins: bool = False,
        extra_args: Optional[Sequence[str]] = None,
        env: Optional[Dict[str, str]] = None,
        llm: Optional[HostLlmHandler] = None,
        on_tool_review: Optional[ReviewHandler] = None,
        on_permission: Optional[PermissionHandler] = None,
        on_input: Optional[InputHandler] = None,
        max_workers: int = 32,
        idle_timeout_secs: float = 300.0,
        reap_interval_secs: float = 30.0,
        stderr_handler: Optional[Callable[[str, str], None]] = None,
    ) -> None:
        self.binary = binary
        self.workspace_root = Path(workspace_root).resolve() if workspace_root else None
        self.store = store
        self.store_events = store_events
        self.config_path = config_path
        self.role = role
        self.storage = storage or ("host" if store is not None else None)
        self.no_project_instructions = no_project_instructions
        self.no_hooks = no_hooks
        self.no_plugins = no_plugins
        self.extra_args = list(extra_args or [])
        self.env = env
        self.llm = llm
        self.on_tool_review = on_tool_review
        self.on_permission = on_permission
        self.on_input = on_input
        self.max_workers = max(1, max_workers)
        self.idle_timeout_secs = idle_timeout_secs
        self.reap_interval_secs = reap_interval_secs
        self.stderr_handler = stderr_handler

        self._tools: Dict[str, Tuple[HostToolSpec, ToolHandler]] = {}
        self._sessions: Dict[str, ManagedSession] = {}
        self._semaphore = asyncio.Semaphore(self.max_workers)
        self._reaper_task: Optional[asyncio.Task[None]] = None
        self._closed = False

    def register_tool(self, spec: HostToolSpec, handler: ToolHandler) -> None:
        """Register a host tool available to every managed worker."""
        self._tools[spec.name] = (spec, handler)

    def start_reaper(self) -> None:
        if self._reaper_task is None and self.idle_timeout_secs > 0:
            self._reaper_task = asyncio.create_task(self._reaper_loop())

    async def __aenter__(self) -> AcpWorkerManager:
        self.start_reaper()
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        await self.close_all()

    def _allocate_workspace(
        self, workspace: Optional[Union[str, Path]], namespace: Optional[str] = None
    ) -> str:
        if workspace is not None:
            path = Path(workspace).resolve()
            if self.workspace_root is not None:
                try:
                    path.relative_to(self.workspace_root)
                except ValueError as exc:
                    raise ValueError(
                        f"workspace {path} escapes configured workspace_root {self.workspace_root}"
                    ) from exc
            path.mkdir(parents=True, exist_ok=True)
            return str(path)
        if self.workspace_root is None:
            raise ValueError("either `workspace` or `workspace_root` must be provided")
        base = self.workspace_root
        if namespace is not None:
            if not _SAFE_SEGMENT_RE.match(namespace):
                raise ValueError(f"unsafe workspace namespace: {namespace!r}")
            base = base / namespace
        path = (base / uuid.uuid4().hex).resolve()
        path.mkdir(parents=True, exist_ok=True)
        return str(path)

    async def _spawn_worker(self, tag: str) -> AcpHostClient:
        await self._semaphore.acquire()
        stderr_cb = (
            (lambda line: self.stderr_handler(tag, line))
            if self.stderr_handler is not None
            else None
        )
        client = AcpHostClient(
            self.binary,
            config_path=self.config_path,
            role=self.role,
            storage=self.storage,
            no_project_instructions=self.no_project_instructions,
            no_hooks=self.no_hooks,
            no_plugins=self.no_plugins,
            extra_args=self.extra_args,
            env=self.env,
            store=self.store,
            store_events=self.store_events,
            llm=self.llm,
            on_tool_review=self.on_tool_review,
            on_permission=self.on_permission,
            on_input=self.on_input,
            stderr_handler=stderr_cb,
        )
        for spec, handler in self._tools.values():
            client.register_tool(spec, handler)
        try:
            await client.start()
            await client.initialize()
            return client
        except BaseException:
            await client.close()
            self._semaphore.release()
            raise

    async def _release_worker(self, managed: ManagedSession) -> None:
        client = managed.client
        managed.client = None
        if client is not None:
            try:
                await client.close()
            finally:
                self._semaphore.release()

    async def create_session(
        self,
        *,
        workspace: Optional[Union[str, Path]] = None,
        namespace: Optional[str] = None,
        model: Optional[str] = None,
        host_meta: Optional[HostSessionMeta] = None,
        mcp_servers: Optional[List[Dict[str, Any]]] = None,
        timeout: float = 30.0,
    ) -> ManagedSession:
        """Create a new isolated session backed by its own `kkagent acp` worker."""
        cwd = self._allocate_workspace(workspace, namespace=namespace)
        client = await self._spawn_worker(os.path.basename(cwd))
        try:
            res = await client.session_new(
                cwd,
                host_meta=host_meta,
                mcp_servers=mcp_servers,
                timeout=timeout,
            )
            sid = str(res["sessionId"])
            if model is not None:
                await client.session_set_model(sid, model, timeout=timeout)
        except BaseException:
            await client.close()
            self._semaphore.release()
            raise

        managed = ManagedSession(
            session_id=sid,
            workspace=cwd,
            host_meta=host_meta,
            mcp_servers=list(mcp_servers or []),
            client=client,
        )
        self._sessions[sid] = managed
        return managed

    async def prompt(
        self,
        session_id: str,
        prompt: Union[str, List[Dict[str, Any]]],
        *,
        on_update: Optional[UpdateHandler] = None,
        timeout: Optional[float] = None,
        workspace: Optional[Union[str, Path]] = None,
        host_meta: Optional[HostSessionMeta] = None,
    ) -> PromptResult:
        """Send a prompt to `session_id`, transparently reviving its worker if reaped."""
        managed = self._sessions.get(session_id)
        if managed is None:
            # Cold resume after a supervisor restart: look up workspace from store or argument.
            cwd: Optional[str] = str(Path(workspace).resolve()) if workspace else None
            if cwd is None and self.store is not None:
                record = await self.store.get_session(session_id)
                if record is not None:
                    cwd = record.get("workingDir")
            if not cwd:
                raise KeyError(f"unknown session_id {session_id!r} (pass workspace or use HostStore)")
            managed = ManagedSession(
                session_id=session_id,
                workspace=cwd,
                host_meta=host_meta,
            )
            self._sessions[session_id] = managed

        async with managed.lock:
            managed.busy = True
            managed.last_active = time.monotonic()
            try:
                if managed.client is None or not managed.client.is_running:
                    await self._release_worker(managed)
                    client = await self._spawn_worker(session_id)
                    try:
                        await client.session_load(
                            session_id,
                            managed.workspace,
                            host_meta=managed.host_meta,
                            mcp_servers=managed.mcp_servers,
                            replay=False,
                        )
                    except BaseException:
                        await client.close()
                        self._semaphore.release()
                        raise
                    managed.client = client
                result = await managed.client.session_prompt(
                    session_id, prompt, on_update=on_update, timeout=timeout
                )
                managed.last_active = time.monotonic()
                return result
            finally:
                managed.busy = False
                managed.last_active = time.monotonic()

    async def _ensure_worker_locked(self, managed: ManagedSession) -> AcpHostClient:
        if managed.client is None or not managed.client.is_running:
            await self._release_worker(managed)
            client = await self._spawn_worker(managed.session_id)
            try:
                await client.session_load(
                    managed.session_id,
                    managed.workspace,
                    host_meta=managed.host_meta,
                    mcp_servers=managed.mcp_servers,
                    replay=False,
                )
            except BaseException:
                await client.close()
                self._semaphore.release()
                raise
            managed.client = client
        return managed.client

    async def set_model(
        self, session_id: str, model_id: str, *, timeout: float = 30.0
    ) -> Dict[str, Any]:
        managed = self._sessions[session_id]
        async with managed.lock:
            client = await self._ensure_worker_locked(managed)
            res = await client.session_set_model(session_id, model_id, timeout=timeout)
            managed.last_active = time.monotonic()
            return res

    async def set_mode(
        self, session_id: str, mode_id: str, *, timeout: float = 30.0
    ) -> Dict[str, Any]:
        managed = self._sessions[session_id]
        async with managed.lock:
            client = await self._ensure_worker_locked(managed)
            res = await client.session_set_mode(session_id, mode_id, timeout=timeout)
            managed.last_active = time.monotonic()
            return res

    async def set_config_option(
        self, session_id: str, config_id: str, value: str, *, timeout: float = 30.0
    ) -> Dict[str, Any]:
        managed = self._sessions[session_id]
        async with managed.lock:
            client = await self._ensure_worker_locked(managed)
            res = await client.session_set_config_option(
                session_id, config_id, value, timeout=timeout
            )
            managed.last_active = time.monotonic()
            return res

    async def models_list(self, session_id: str, *, timeout: float = 30.0) -> Dict[str, Any]:
        managed = self._sessions[session_id]
        async with managed.lock:
            client = await self._ensure_worker_locked(managed)
            return await client.models_list(timeout=timeout)

    async def cancel(self, session_id: str) -> None:
        managed = self._sessions.get(session_id)
        if managed is not None and managed.client is not None and managed.client.is_running:
            await managed.client.session_cancel(session_id)

    async def suspend_worker(self, session_id: str) -> None:
        """Stop the OS worker for `session_id` while keeping its session record
        so a future `prompt()` transparently reloads it from `HostStore`."""
        managed = self._sessions.get(session_id)
        if managed is None:
            return
        async with managed.lock:
            if managed.client is not None:
                try:
                    if managed.client.is_running:
                        await managed.client.session_close(session_id, timeout=5.0)
                except Exception:
                    pass
                await self._release_worker(managed)

    async def close_session(
        self, session_id: str, *, remove_workspace: bool = False
    ) -> None:
        managed = self._sessions.pop(session_id, None)
        if managed is None:
            return
        async with managed.lock:
            if managed.client is not None:
                try:
                    if managed.client.is_running:
                        await managed.client.session_close(session_id, timeout=5.0)
                except Exception:
                    pass
                await self._release_worker(managed)
        if remove_workspace and os.path.isdir(managed.workspace):
            shutil.rmtree(managed.workspace, ignore_errors=True)

    async def reap_idle(self) -> int:
        """Shut down workers idle longer than `idle_timeout_secs`."""
        if self.idle_timeout_secs <= 0:
            return 0
        now = time.monotonic()
        reaped = 0
        for managed in list(self._sessions.values()):
            if managed.busy or managed.client is None:
                continue
            if now - managed.last_active >= self.idle_timeout_secs:
                async with managed.lock:
                    if (
                        not managed.busy
                        and managed.client is not None
                        and now - managed.last_active >= self.idle_timeout_secs
                    ):
                        await self._release_worker(managed)
                        reaped += 1
        return reaped

    async def _reaper_loop(self) -> None:
        while not self._closed:
            await asyncio.sleep(self.reap_interval_secs)
            try:
                await self.reap_idle()
            except Exception:
                pass

    async def close_all(self) -> None:
        self._closed = True
        if self._reaper_task is not None:
            self._reaper_task.cancel()
            try:
                await self._reaper_task
            except BaseException:
                pass
            self._reaper_task = None
        for sid in list(self._sessions.keys()):
            await self.close_session(sid, remove_workspace=False)

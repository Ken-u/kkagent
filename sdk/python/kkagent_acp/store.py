from __future__ import annotations

import asyncio
from datetime import datetime, timezone
from typing import Any, Dict, List, Optional, Protocol, runtime_checkable

from .types import (
    ERROR_INVALID_PARAMS,
    ERROR_METHOD_NOT_FOUND,
    STORE_EVENTS_APPEND,
    STORE_EVENTS_LATEST_SEQ,
    STORE_EVENTS_SINCE,
    STORE_MESSAGES_APPEND,
    STORE_MESSAGES_LOAD,
    STORE_MESSAGES_REPLACE,
    STORE_SESSION_CREATE,
    STORE_SESSION_DELETE,
    STORE_SESSION_FORK,
    STORE_SESSION_GET,
    STORE_SESSION_LIST,
    STORE_SESSION_UPDATE,
    STORE_TOOL_RESULT_RECORD,
    AcpRpcError,
    SessionExistsError,
    SessionNotFoundError,
)


def _now_rfc3339() -> str:
    return datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")


@runtime_checkable
class HostStore(Protocol):
    """Interface for serving `_kkagent/store/*` requests from a host database."""

    async def create_session(self, session_id: str, model: str, working_dir: str) -> None: ...
    async def get_session(self, session_id: str) -> Optional[Dict[str, Any]]: ...
    async def list_sessions(self, limit: int) -> List[Dict[str, Any]]: ...
    async def update_session(self, session_id: str, patch: Dict[str, Any]) -> None: ...
    async def delete_session(self, session_id: str) -> None: ...
    async def fork_session(
        self, source_session_id: str, session_id: str, message_limit: Optional[int]
    ) -> None: ...
    async def append_messages(
        self, session_id: str, messages: List[Dict[str, Any]]
    ) -> None: ...
    async def replace_messages(
        self,
        session_id: str,
        messages: List[Dict[str, Any]],
        summary: Optional[str],
    ) -> None: ...
    async def load_messages(self, session_id: str) -> List[Dict[str, Any]]: ...
    async def record_tool_result(
        self, session_id: str, record: Dict[str, Any]
    ) -> None: ...
    async def append_event(self, session_id: str, event: Any) -> int: ...
    async def events_since(
        self, session_id: str, after_seq: int, limit: int
    ) -> List[Dict[str, Any]]: ...
    async def latest_event_seq(self, session_id: str) -> int: ...


class MemoryHostStore:
    """Thread/async-safe in-memory implementation of the `_kkagent/store/*` contract.

    Suitable for tests, single-node prototypes, and as a reference implementation
    when building a PostgreSQL / MySQL / SQLite adapter in your backend.
    """

    def __init__(self) -> None:
        self._lock = asyncio.Lock()
        self._sessions: Dict[str, Dict[str, Any]] = {}
        self._messages: Dict[str, List[Dict[str, Any]]] = {}
        self._tool_results: Dict[str, List[Dict[str, Any]]] = {}
        self._events: Dict[str, List[Dict[str, Any]]] = {}
        self._next_msg_id = 1
        self._next_event_seq = 1

    async def create_session(self, session_id: str, model: str, working_dir: str) -> None:
        async with self._lock:
            if session_id in self._sessions:
                raise SessionExistsError(session_id)
            now = _now_rfc3339()
            self._sessions[session_id] = {
                "sessionId": session_id,
                "title": None,
                "model": model,
                "fallbackModel": None,
                "workingDir": working_dir,
                "createdAt": now,
                "updatedAt": now,
                "messageCount": 0,
                "isArchived": False,
                "parentSessionId": None,
            }
            self._messages[session_id] = []
            self._tool_results[session_id] = []
            self._events.setdefault(session_id, [])

    async def get_session(self, session_id: str) -> Optional[Dict[str, Any]]:
        async with self._lock:
            sess = self._sessions.get(session_id)
            return dict(sess) if sess is not None else None

    async def list_sessions(self, limit: int) -> List[Dict[str, Any]]:
        async with self._lock:
            active = [
                dict(s)
                for s in self._sessions.values()
                if not s.get("isArchived", False)
            ]
            active.sort(key=lambda s: s.get("updatedAt", ""), reverse=True)
            return active[: max(limit, 0)]

    async def update_session(self, session_id: str, patch: Dict[str, Any]) -> None:
        async with self._lock:
            sess = self._sessions.get(session_id)
            if sess is None:
                raise SessionNotFoundError(session_id)
            if "title" in patch and patch["title"] is not None:
                sess["title"] = patch["title"]
            if "model" in patch and patch["model"] is not None:
                sess["model"] = patch["model"]
            if "fallbackModel" in patch:
                sess["fallbackModel"] = patch["fallbackModel"]
            if "archived" in patch and patch["archived"] is not None:
                sess["isArchived"] = bool(patch["archived"])
            if "parentSessionId" in patch and patch["parentSessionId"] is not None:
                sess["parentSessionId"] = patch["parentSessionId"]
            sess["updatedAt"] = _now_rfc3339()

    async def delete_session(self, session_id: str) -> None:
        async with self._lock:
            if session_id not in self._sessions:
                raise SessionNotFoundError(session_id)
            self._sessions.pop(session_id, None)
            self._messages.pop(session_id, None)
            self._tool_results.pop(session_id, None)

    async def fork_session(
        self, source_session_id: str, session_id: str, message_limit: Optional[int]
    ) -> None:
        async with self._lock:
            source = self._sessions.get(source_session_id)
            if source is None:
                raise SessionNotFoundError(source_session_id)
            if session_id in self._sessions:
                raise SessionExistsError(session_id)
            src_msgs = self._messages.get(source_session_id, [])
            if message_limit is not None:
                src_msgs = src_msgs[:message_limit]
            now = _now_rfc3339()
            copied: List[Dict[str, Any]] = []
            for m in src_msgs:
                copied.append(
                    {
                        "id": self._next_msg_id,
                        "role": m["role"],
                        "contentJson": m["contentJson"],
                        "tokenCount": m.get("tokenCount"),
                        "createdAt": m.get("createdAt", now),
                    }
                )
                self._next_msg_id += 1
            self._sessions[session_id] = {
                "sessionId": session_id,
                "title": source.get("title"),
                "model": source["model"],
                "fallbackModel": source.get("fallbackModel"),
                "workingDir": source["workingDir"],
                "createdAt": now,
                "updatedAt": now,
                "messageCount": len(copied),
                "isArchived": False,
                "parentSessionId": source_session_id,
            }
            self._messages[session_id] = copied
            self._tool_results[session_id] = []
            self._events.setdefault(session_id, [])

    async def append_messages(
        self, session_id: str, messages: List[Dict[str, Any]]
    ) -> None:
        async with self._lock:
            sess = self._sessions.get(session_id)
            if sess is None:
                raise SessionNotFoundError(session_id)
            now = _now_rfc3339()
            bucket = self._messages.setdefault(session_id, [])
            for m in messages:
                bucket.append(
                    {
                        "id": self._next_msg_id,
                        "role": m["role"],
                        "contentJson": m["contentJson"],
                        "tokenCount": None,
                        "createdAt": now,
                    }
                )
                self._next_msg_id += 1
            sess["messageCount"] = len(bucket)
            sess["updatedAt"] = now

    async def replace_messages(
        self,
        session_id: str,
        messages: List[Dict[str, Any]],
        summary: Optional[str],
    ) -> None:
        _ = summary
        async with self._lock:
            sess = self._sessions.get(session_id)
            if sess is None:
                raise SessionNotFoundError(session_id)
            now = _now_rfc3339()
            replaced: List[Dict[str, Any]] = []
            for m in messages:
                replaced.append(
                    {
                        "id": self._next_msg_id,
                        "role": m["role"],
                        "contentJson": m["contentJson"],
                        "tokenCount": None,
                        "createdAt": now,
                    }
                )
                self._next_msg_id += 1
            self._messages[session_id] = replaced
            sess["messageCount"] = len(replaced)
            sess["updatedAt"] = now

    async def load_messages(self, session_id: str) -> List[Dict[str, Any]]:
        async with self._lock:
            if session_id not in self._sessions:
                raise SessionNotFoundError(session_id)
            return [dict(m) for m in self._messages.get(session_id, [])]

    async def record_tool_result(
        self, session_id: str, record: Dict[str, Any]
    ) -> None:
        async with self._lock:
            if session_id not in self._sessions:
                raise SessionNotFoundError(session_id)
            self._tool_results.setdefault(session_id, []).append(dict(record))

    async def append_event(self, session_id: str, event: Any) -> int:
        async with self._lock:
            seq = self._next_event_seq
            self._next_event_seq += 1
            self._events.setdefault(session_id, []).append(
                {"seq": seq, "event": event}
            )
            return seq

    async def events_since(
        self, session_id: str, after_seq: int, limit: int
    ) -> List[Dict[str, Any]]:
        async with self._lock:
            items = [
                dict(e)
                for e in self._events.get(session_id, [])
                if e["seq"] > after_seq
            ]
            return items[: max(limit, 0)]

    async def latest_event_seq(self, session_id: str) -> int:
        async with self._lock:
            bucket = self._events.get(session_id, [])
            return int(bucket[-1]["seq"]) if bucket else 0


async def dispatch_store_request(
    store: HostStore, method: str, params: Dict[str, Any]
) -> Dict[str, Any]:
    """Dispatch one `_kkagent/store/*` JSON-RPC request to a `HostStore`."""

    def req_str(key: str) -> str:
        val = params.get(key)
        if not isinstance(val, str):
            raise AcpRpcError(ERROR_INVALID_PARAMS, f"`{key}` must be a string")
        return val

    if method == STORE_SESSION_CREATE:
        await store.create_session(
            req_str("sessionId"), req_str("model"), req_str("workingDir")
        )
        return {}
    if method == STORE_SESSION_GET:
        session = await store.get_session(req_str("sessionId"))
        return {"session": session}
    if method == STORE_SESSION_LIST:
        limit = int(params.get("limit", 100))
        sessions = await store.list_sessions(limit)
        return {"sessions": sessions}
    if method == STORE_SESSION_UPDATE:
        patch = params.get("patch")
        if not isinstance(patch, dict):
            raise AcpRpcError(ERROR_INVALID_PARAMS, "`patch` must be an object")
        await store.update_session(req_str("sessionId"), patch)
        return {}
    if method == STORE_SESSION_DELETE:
        await store.delete_session(req_str("sessionId"))
        return {}
    if method == STORE_SESSION_FORK:
        raw_limit = params.get("messageLimit")
        limit = int(raw_limit) if raw_limit is not None else None
        await store.fork_session(
            req_str("sourceSessionId"), req_str("sessionId"), limit
        )
        return {}
    if method == STORE_MESSAGES_APPEND:
        messages = params.get("messages")
        if not isinstance(messages, list):
            raise AcpRpcError(ERROR_INVALID_PARAMS, "`messages` must be an array")
        await store.append_messages(req_str("sessionId"), messages)
        return {}
    if method == STORE_MESSAGES_REPLACE:
        messages = params.get("messages")
        if not isinstance(messages, list):
            raise AcpRpcError(ERROR_INVALID_PARAMS, "`messages` must be an array")
        summary = params.get("summary")
        await store.replace_messages(
            req_str("sessionId"),
            messages,
            str(summary) if summary is not None else None,
        )
        return {}
    if method == STORE_MESSAGES_LOAD:
        messages = await store.load_messages(req_str("sessionId"))
        return {"messages": messages}
    if method == STORE_TOOL_RESULT_RECORD:
        record = params.get("record")
        if not isinstance(record, dict):
            raise AcpRpcError(ERROR_INVALID_PARAMS, "`record` must be an object")
        sid = str(params.get("sessionId") or record.get("sessionId", ""))
        await store.record_tool_result(sid, record)
        return {}
    if method == STORE_EVENTS_APPEND:
        seq = await store.append_event(req_str("sessionId"), params.get("event"))
        return {"seq": seq}
    if method == STORE_EVENTS_SINCE:
        after_seq = int(params.get("afterSeq", 0))
        limit = int(params.get("limit", 1000))
        events = await store.events_since(req_str("sessionId"), after_seq, limit)
        return {"events": events}
    if method == STORE_EVENTS_LATEST_SEQ:
        seq = await store.latest_event_seq(req_str("sessionId"))
        return {"seq": seq}

    raise AcpRpcError(ERROR_METHOD_NOT_FOUND, f"Method not found: {method}")

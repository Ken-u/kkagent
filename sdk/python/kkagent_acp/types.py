from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Dict, List, Optional, Union

HOST_META_KEY = "kkagent/host"
HOST_PROTOCOL_VERSION = 1

METHOD_HOST_TOOL_CALL = "_kkagent/tool/call"
METHOD_HOST_TOOL_CANCEL = "_kkagent/tool/cancel"
METHOD_HOST_TOOL_REVIEW = "_kkagent/tool/review"
METHOD_STORE_PREFIX = "_kkagent/store/"
METHOD_HOST_LLM_START = "_kkagent/llm/start"
METHOD_HOST_LLM_NEXT = "_kkagent/llm/next"
METHOD_HOST_LLM_CANCEL = "_kkagent/llm/cancel"

STORE_SESSION_CREATE = "_kkagent/store/session/create"
STORE_SESSION_GET = "_kkagent/store/session/get"
STORE_SESSION_LIST = "_kkagent/store/session/list"
STORE_SESSION_UPDATE = "_kkagent/store/session/update"
STORE_SESSION_DELETE = "_kkagent/store/session/delete"
STORE_SESSION_FORK = "_kkagent/store/session/fork"
STORE_MESSAGES_APPEND = "_kkagent/store/messages/append"
STORE_MESSAGES_REPLACE = "_kkagent/store/messages/replace"
STORE_MESSAGES_LOAD = "_kkagent/store/messages/load"
STORE_TOOL_RESULT_RECORD = "_kkagent/store/toolResult/record"
STORE_EVENTS_APPEND = "_kkagent/store/events/append"
STORE_EVENTS_SINCE = "_kkagent/store/events/since"
STORE_EVENTS_LATEST_SEQ = "_kkagent/store/events/latestSeq"

ERROR_SESSION_NOT_FOUND = -32002
ERROR_SESSION_EXISTS = -32003
ERROR_INVALID_PARAMS = -32602
ERROR_METHOD_NOT_FOUND = -32601
ERROR_INTERNAL = -32603


class AcpRpcError(Exception):
    """JSON-RPC error returned by kkagent or raised by a host callback."""

    def __init__(self, code: int, message: str, data: Any = None) -> None:
        super().__init__(f"RPC error {code}: {message}")
        self.code = code
        self.message = message
        self.data = data


class SessionNotFoundError(AcpRpcError):
    def __init__(self, session_id: str) -> None:
        super().__init__(ERROR_SESSION_NOT_FOUND, f"session not found: {session_id}")


class SessionExistsError(AcpRpcError):
    def __init__(self, session_id: str) -> None:
        super().__init__(ERROR_SESSION_EXISTS, f"session already exists: {session_id}")


@dataclass
class HostStoreCapabilities:
    sessions: bool = False
    events: bool = False

    def to_wire(self) -> Dict[str, Any]:
        return {"sessions": self.sessions, "events": self.events}


@dataclass
class HostCapabilities:
    tools: bool = False
    tool_review: bool = False
    llm: bool = False
    store: HostStoreCapabilities = field(default_factory=HostStoreCapabilities)
    protocol_version: Optional[int] = HOST_PROTOCOL_VERSION

    def to_wire(self) -> Dict[str, Any]:
        out: Dict[str, Any] = {
            "tools": self.tools,
            "toolReview": self.tool_review,
            "llm": self.llm,
            "store": self.store.to_wire(),
        }
        if self.protocol_version is not None:
            out["protocolVersion"] = self.protocol_version
        return out

    @classmethod
    def from_wire(cls, data: Dict[str, Any]) -> HostCapabilities:
        store_raw = data.get("store") or {}
        return cls(
            tools=bool(data.get("tools", False)),
            tool_review=bool(data.get("toolReview", False)),
            llm=bool(data.get("llm", False)),
            store=HostStoreCapabilities(
                sessions=bool(store_raw.get("sessions", False)),
                events=bool(store_raw.get("events", False)),
            ),
            protocol_version=data.get("protocolVersion"),
        )


@dataclass
class HostToolSpec:
    name: str
    description: str = ""
    input_schema: Dict[str, Any] = field(
        default_factory=lambda: {"type": "object", "properties": {}}
    )
    read_only: bool = False
    approval: str = "host"  # "host" | "ask"
    timeout_secs: Optional[int] = None

    def to_wire(self) -> Dict[str, Any]:
        out: Dict[str, Any] = {
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
            "readOnly": self.read_only,
            "approval": self.approval,
        }
        if self.timeout_secs is not None:
            out["timeoutSecs"] = self.timeout_secs
        return out


@dataclass
class ExtensionOverrides:
    load_project_instructions: Optional[bool] = None
    load_hooks: Optional[bool] = None
    load_plugins: Optional[bool] = None

    def to_wire(self) -> Dict[str, Any]:
        out: Dict[str, Any] = {}
        if self.load_project_instructions is not None:
            out["loadProjectInstructions"] = self.load_project_instructions
        if self.load_hooks is not None:
            out["loadHooks"] = self.load_hooks
        if self.load_plugins is not None:
            out["loadPlugins"] = self.load_plugins
        return out


@dataclass
class ToolReviewSpec:
    mode: str = "off"  # "off" | "mutating" | "all"
    timeout_secs: Optional[int] = None

    def to_wire(self) -> Dict[str, Any]:
        out: Dict[str, Any] = {"mode": self.mode}
        if self.timeout_secs is not None:
            out["timeoutSecs"] = self.timeout_secs
        return out


@dataclass
class HostSessionMeta:
    role: Optional[str] = None
    tool_allowlist: Optional[List[str]] = None
    host_tools: List[HostToolSpec] = field(default_factory=list)
    extensions: Optional[ExtensionOverrides] = None
    permission_mode: Optional[str] = None  # "manual" | "yolo" | "auto"
    tool_review: Optional[ToolReviewSpec] = None
    replay: Optional[bool] = None

    def to_wire(self) -> Dict[str, Any]:
        out: Dict[str, Any] = {}
        if self.role is not None:
            out["role"] = self.role
        if self.tool_allowlist is not None:
            out["toolAllowlist"] = list(self.tool_allowlist)
        if self.host_tools:
            out["hostTools"] = [tool.to_wire() for tool in self.host_tools]
        if self.extensions is not None:
            ext = self.extensions.to_wire()
            if ext:
                out["extensions"] = ext
        if self.permission_mode is not None:
            out["permissionMode"] = self.permission_mode
        if self.tool_review is not None:
            out["toolReview"] = self.tool_review.to_wire()
        if self.replay is not None:
            out["replay"] = self.replay
        return out


@dataclass
class ToolCallRequest:
    session_id: str
    tool_call_id: str
    name: str
    input: Dict[str, Any]
    cwd: str

    @classmethod
    def from_wire(cls, params: Dict[str, Any]) -> ToolCallRequest:
        raw_input = params.get("input")
        return cls(
            session_id=str(params.get("sessionId", "")),
            tool_call_id=str(params.get("toolCallId", "")),
            name=str(params.get("name", "")),
            input=raw_input if isinstance(raw_input, dict) else {"value": raw_input},
            cwd=str(params.get("cwd", "")),
        )


@dataclass
class ToolCallResult:
    content: Union[str, List[Dict[str, Any]]]
    is_error: bool = False

    def to_wire(self) -> Dict[str, Any]:
        out: Dict[str, Any] = {"content": self.content}
        if self.is_error:
            out["isError"] = True
        return out


@dataclass
class ToolReviewRequest:
    session_id: str
    tool_call_id: str
    name: str
    input: Any
    cwd: str
    read_only: bool

    @classmethod
    def from_wire(cls, params: Dict[str, Any]) -> ToolReviewRequest:
        return cls(
            session_id=str(params.get("sessionId", "")),
            tool_call_id=str(params.get("toolCallId", "")),
            name=str(params.get("name", "")),
            input=params.get("input"),
            cwd=str(params.get("cwd", "")),
            read_only=bool(params.get("readOnly", False)),
        )


@dataclass
class ToolReviewReply:
    decision: str  # "allow" | "deny"
    reason: Optional[str] = None

    @classmethod
    def allow(cls) -> ToolReviewReply:
        return cls(decision="allow")

    @classmethod
    def deny(cls, reason: str) -> ToolReviewReply:
        return cls(decision="deny", reason=reason)

    def to_wire(self) -> Dict[str, Any]:
        out: Dict[str, Any] = {"decision": self.decision}
        if self.reason is not None:
            out["reason"] = self.reason
        return out


@dataclass
class SessionUpdateEvent:
    session_id: str
    update_type: str
    raw: Dict[str, Any]

    @property
    def text(self) -> Optional[str]:
        content = self.raw.get("content")
        if isinstance(content, dict) and content.get("type") == "text":
            text = content.get("text")
            if isinstance(text, str):
                return text
        return None


@dataclass
class InitializeResult:
    protocol_version: int
    agent_info: Dict[str, Any]
    agent_capabilities: Dict[str, Any]
    host_capabilities: Optional[HostCapabilities]
    raw: Dict[str, Any]


@dataclass
class PromptResult:
    stop_reason: str
    text: str
    updates: List[SessionUpdateEvent]
    raw: Dict[str, Any]

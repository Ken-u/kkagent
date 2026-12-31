package acp

import (
	"encoding/json"
	"fmt"
)

const (
	HostMetaKey         = "kkagent/host"
	HostProtocolVersion = 1

	MethodHostToolCall   = "_kkagent/tool/call"
	MethodHostToolCancel = "_kkagent/tool/cancel"
	MethodHostToolReview = "_kkagent/tool/review"
	MethodStorePrefix    = "_kkagent/store/"
	MethodHostLlmStart   = "_kkagent/llm/start"
	MethodHostLlmNext    = "_kkagent/llm/next"
	MethodHostLlmCancel  = "_kkagent/llm/cancel"

	StoreSessionCreate    = "_kkagent/store/session/create"
	StoreSessionGet       = "_kkagent/store/session/get"
	StoreSessionList      = "_kkagent/store/session/list"
	StoreSessionUpdate    = "_kkagent/store/session/update"
	StoreSessionDelete    = "_kkagent/store/session/delete"
	StoreSessionFork      = "_kkagent/store/session/fork"
	StoreMessagesAppend   = "_kkagent/store/messages/append"
	StoreMessagesReplace  = "_kkagent/store/messages/replace"
	StoreMessagesLoad     = "_kkagent/store/messages/load"
	StoreToolResultRecord = "_kkagent/store/toolResult/record"
	StoreEventsAppend     = "_kkagent/store/events/append"
	StoreEventsSince      = "_kkagent/store/events/since"
	StoreEventsLatestSeq  = "_kkagent/store/events/latestSeq"

	ErrSessionNotFound = -32002
	ErrSessionExists   = -32003
	ErrInvalidParams   = -32602
	ErrMethodNotFound  = -32601
	ErrInternal        = -32603
)

// RPCError represents a JSON-RPC 2.0 error returned by kkagent or a host callback.
type RPCError struct {
	Code    int    `json:"code"`
	Message string `json:"message"`
	Data    any    `json:"data,omitempty"`
}

func (e *RPCError) Error() string {
	return fmt.Sprintf("RPC error %d: %s", e.Code, e.Message)
}

type HostStoreCapabilities struct {
	Sessions bool `json:"sessions"`
	Events   bool `json:"events"`
}

type HostCapabilities struct {
	Tools           bool                  `json:"tools"`
	ToolReview      bool                  `json:"toolReview"`
	LLM             bool                  `json:"llm"`
	Store           HostStoreCapabilities `json:"store"`
	ProtocolVersion *int                  `json:"protocolVersion,omitempty"`
}

type HostToolSpec struct {
	Name        string         `json:"name"`
	Description string         `json:"description,omitempty"`
	InputSchema map[string]any `json:"inputSchema,omitempty"`
	ReadOnly    bool           `json:"readOnly,omitempty"`
	Approval    string         `json:"approval,omitempty"` // "host" | "ask"
	TimeoutSecs *uint64        `json:"timeoutSecs,omitempty"`
}

type ExtensionOverrides struct {
	LoadProjectInstructions *bool `json:"loadProjectInstructions,omitempty"`
	LoadHooks               *bool `json:"loadHooks,omitempty"`
	LoadPlugins             *bool `json:"loadPlugins,omitempty"`
}

type ToolReviewSpec struct {
	Mode        string  `json:"mode"` // "off" | "mutating" | "all"
	TimeoutSecs *uint64 `json:"timeoutSecs,omitempty"`
}

type HostSessionMeta struct {
	Role           string              `json:"role,omitempty"`
	ToolAllowlist  []string            `json:"toolAllowlist,omitempty"`
	HostTools      []HostToolSpec      `json:"hostTools,omitempty"`
	Extensions     *ExtensionOverrides `json:"extensions,omitempty"`
	PermissionMode string              `json:"permissionMode,omitempty"`
	ToolReview     *ToolReviewSpec     `json:"toolReview,omitempty"`
	Replay         *bool               `json:"replay,omitempty"`
}

type ToolCallRequest struct {
	SessionID  string         `json:"sessionId"`
	ToolCallID string         `json:"toolCallId"`
	Name       string         `json:"name"`
	Input      map[string]any `json:"input"`
	Cwd        string         `json:"cwd"`
}

type ToolCallResult struct {
	Content any  `json:"content"`
	IsError bool `json:"isError,omitempty"`
}

type ToolReviewRequest struct {
	SessionID  string `json:"sessionId"`
	ToolCallID string `json:"toolCallId"`
	Name       string `json:"name"`
	Input      any    `json:"input"`
	Cwd        string `json:"cwd"`
	ReadOnly   bool   `json:"readOnly"`
}

type ToolReviewReply struct {
	Decision string `json:"decision"` // "allow" | "deny"
	Reason   string `json:"reason,omitempty"`
}

func AllowReview() ToolReviewReply {
	return ToolReviewReply{Decision: "allow"}
}

func DenyReview(reason string) ToolReviewReply {
	return ToolReviewReply{Decision: "deny", Reason: reason}
}

type SessionUpdateEvent struct {
	SessionID  string
	UpdateType string
	Text       string
	Raw        map[string]any
}

type InitializeResult struct {
	ProtocolVersion   int
	AgentInfo         map[string]any
	AgentCapabilities map[string]any
	HostCapabilities  *HostCapabilities
	Raw               map[string]any
}

type PromptResult struct {
	StopReason string
	Text       string
	Updates    []SessionUpdateEvent
	Raw        map[string]any
}

type StoreSession struct {
	SessionID       string  `json:"sessionId"`
	Title           *string `json:"title"`
	Model           string  `json:"model"`
	FallbackModel   *string `json:"fallbackModel"`
	WorkingDir      string  `json:"workingDir"`
	CreatedAt       string  `json:"createdAt"`
	UpdatedAt       string  `json:"updatedAt"`
	MessageCount    uint32  `json:"messageCount"`
	IsArchived      bool    `json:"isArchived"`
	ParentSessionID *string `json:"parentSessionId"`
}

type StoreNewMessage struct {
	Role        string `json:"role"`
	ContentJSON string `json:"contentJson"`
}

type StoreMessage struct {
	ID          int64   `json:"id"`
	Role        string  `json:"role"`
	ContentJSON string  `json:"contentJson"`
	TokenCount  *uint32 `json:"tokenCount,omitempty"`
	CreatedAt   string  `json:"createdAt"`
}

type StoreEvent struct {
	Seq   uint64 `json:"seq"`
	Event any    `json:"event"`
}

func BoolPtr(v bool) *bool { return &v }
func IntPtr(v int) *int    { return &v }

func unmarshalInto(raw any, dst any) error {
	b, err := json.Marshal(raw)
	if err != nil {
		return err
	}
	return json.Unmarshal(b, dst)
}

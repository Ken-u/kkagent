package acp

import (
	"context"
	"sort"
	"sync"
	"time"
)

// HostStore serves `_kkagent/store/*` requests from a host database.
type HostStore interface {
	CreateSession(ctx context.Context, sessionID, model, workingDir string) error
	GetSession(ctx context.Context, sessionID string) (*StoreSession, error)
	ListSessions(ctx context.Context, limit int) ([]StoreSession, error)
	UpdateSession(ctx context.Context, sessionID string, patch map[string]any) error
	DeleteSession(ctx context.Context, sessionID string) error
	ForkSession(ctx context.Context, sourceSessionID, sessionID string, messageLimit *int) error
	AppendMessages(ctx context.Context, sessionID string, messages []StoreNewMessage) error
	ReplaceMessages(ctx context.Context, sessionID string, messages []StoreNewMessage, summary *string) error
	LoadMessages(ctx context.Context, sessionID string) ([]StoreMessage, error)
	RecordToolResult(ctx context.Context, sessionID string, record map[string]any) error
	AppendEvent(ctx context.Context, sessionID string, event any) (uint64, error)
	EventsSince(ctx context.Context, sessionID string, afterSeq uint64, limit int) ([]StoreEvent, error)
	LatestEventSeq(ctx context.Context, sessionID string) (uint64, error)
}

// MemoryStore is a concurrency-safe in-memory HostStore implementation.
type MemoryStore struct {
	mu           sync.Mutex
	sessions     map[string]*StoreSession
	messages     map[string][]StoreMessage
	toolResults  map[string][]map[string]any
	events       map[string][]StoreEvent
	nextMsgID    int64
	nextEventSeq uint64
}

func NewMemoryStore() *MemoryStore {
	return &MemoryStore{
		sessions:     make(map[string]*StoreSession),
		messages:     make(map[string][]StoreMessage),
		toolResults:  make(map[string][]map[string]any),
		events:       make(map[string][]StoreEvent),
		nextMsgID:    1,
		nextEventSeq: 1,
	}
}

func nowRFC3339() string {
	return time.Now().UTC().Format(time.RFC3339Nano)
}

func (m *MemoryStore) CreateSession(_ context.Context, sessionID, model, workingDir string) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	if _, exists := m.sessions[sessionID]; exists {
		return &RPCError{Code: ErrSessionExists, Message: "session already exists: " + sessionID}
	}
	now := nowRFC3339()
	m.sessions[sessionID] = &StoreSession{
		SessionID:  sessionID,
		Model:      model,
		WorkingDir: workingDir,
		CreatedAt:  now,
		UpdatedAt:  now,
	}
	m.messages[sessionID] = nil
	m.toolResults[sessionID] = nil
	return nil
}

func (m *MemoryStore) GetSession(_ context.Context, sessionID string) (*StoreSession, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	s, ok := m.sessions[sessionID]
	if !ok {
		return nil, nil
	}
	cp := *s
	return &cp, nil
}

func (m *MemoryStore) ListSessions(_ context.Context, limit int) ([]StoreSession, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	out := make([]StoreSession, 0, len(m.sessions))
	for _, s := range m.sessions {
		if !s.IsArchived {
			out = append(out, *s)
		}
	}
	sort.Slice(out, func(i, j int) bool { return out[i].UpdatedAt > out[j].UpdatedAt })
	if limit >= 0 && len(out) > limit {
		out = out[:limit]
	}
	return out, nil
}

func (m *MemoryStore) UpdateSession(_ context.Context, sessionID string, patch map[string]any) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	s, ok := m.sessions[sessionID]
	if !ok {
		return &RPCError{Code: ErrSessionNotFound, Message: "session not found: " + sessionID}
	}
	if v, ok := patch["title"].(string); ok {
		s.Title = &v
	}
	if v, ok := patch["model"].(string); ok {
		s.Model = v
	}
	if raw, exists := patch["fallbackModel"]; exists {
		if raw == nil {
			s.FallbackModel = nil
		} else if v, ok := raw.(string); ok {
			s.FallbackModel = &v
		}
	}
	if v, ok := patch["archived"].(bool); ok {
		s.IsArchived = v
	}
	if v, ok := patch["parentSessionId"].(string); ok {
		s.ParentSessionID = &v
	}
	s.UpdatedAt = nowRFC3339()
	return nil
}

func (m *MemoryStore) DeleteSession(_ context.Context, sessionID string) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	if _, ok := m.sessions[sessionID]; !ok {
		return &RPCError{Code: ErrSessionNotFound, Message: "session not found: " + sessionID}
	}
	delete(m.sessions, sessionID)
	delete(m.messages, sessionID)
	delete(m.toolResults, sessionID)
	return nil
}

func (m *MemoryStore) ForkSession(_ context.Context, sourceSessionID, sessionID string, messageLimit *int) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	src, ok := m.sessions[sourceSessionID]
	if !ok {
		return &RPCError{Code: ErrSessionNotFound, Message: "session not found: " + sourceSessionID}
	}
	if _, exists := m.sessions[sessionID]; exists {
		return &RPCError{Code: ErrSessionExists, Message: "session already exists: " + sessionID}
	}
	srcMsgs := m.messages[sourceSessionID]
	if messageLimit != nil && *messageLimit >= 0 && *messageLimit < len(srcMsgs) {
		srcMsgs = srcMsgs[:*messageLimit]
	}
	copied := make([]StoreMessage, 0, len(srcMsgs))
	for _, msg := range srcMsgs {
		msg.ID = m.nextMsgID
		m.nextMsgID++
		copied = append(copied, msg)
	}
	now := nowRFC3339()
	parent := sourceSessionID
	cp := *src
	cp.SessionID = sessionID
	cp.CreatedAt = now
	cp.UpdatedAt = now
	cp.MessageCount = uint32(len(copied))
	cp.IsArchived = false
	cp.ParentSessionID = &parent
	m.sessions[sessionID] = &cp
	m.messages[sessionID] = copied
	return nil
}

func (m *MemoryStore) AppendMessages(_ context.Context, sessionID string, messages []StoreNewMessage) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	s, ok := m.sessions[sessionID]
	if !ok {
		return &RPCError{Code: ErrSessionNotFound, Message: "session not found: " + sessionID}
	}
	now := nowRFC3339()
	for _, msg := range messages {
		m.messages[sessionID] = append(m.messages[sessionID], StoreMessage{
			ID:          m.nextMsgID,
			Role:        msg.Role,
			ContentJSON: msg.ContentJSON,
			CreatedAt:   now,
		})
		m.nextMsgID++
	}
	s.MessageCount = uint32(len(m.messages[sessionID]))
	s.UpdatedAt = now
	return nil
}

func (m *MemoryStore) ReplaceMessages(_ context.Context, sessionID string, messages []StoreNewMessage, _ *string) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	s, ok := m.sessions[sessionID]
	if !ok {
		return &RPCError{Code: ErrSessionNotFound, Message: "session not found: " + sessionID}
	}
	now := nowRFC3339()
	replaced := make([]StoreMessage, 0, len(messages))
	for _, msg := range messages {
		replaced = append(replaced, StoreMessage{
			ID:          m.nextMsgID,
			Role:        msg.Role,
			ContentJSON: msg.ContentJSON,
			CreatedAt:   now,
		})
		m.nextMsgID++
	}
	m.messages[sessionID] = replaced
	s.MessageCount = uint32(len(replaced))
	s.UpdatedAt = now
	return nil
}

func (m *MemoryStore) LoadMessages(_ context.Context, sessionID string) ([]StoreMessage, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if _, ok := m.sessions[sessionID]; !ok {
		return nil, &RPCError{Code: ErrSessionNotFound, Message: "session not found: " + sessionID}
	}
	src := m.messages[sessionID]
	out := make([]StoreMessage, len(src))
	copy(out, src)
	return out, nil
}

func (m *MemoryStore) RecordToolResult(_ context.Context, sessionID string, record map[string]any) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	if _, ok := m.sessions[sessionID]; !ok {
		return &RPCError{Code: ErrSessionNotFound, Message: "session not found: " + sessionID}
	}
	m.toolResults[sessionID] = append(m.toolResults[sessionID], record)
	return nil
}

func (m *MemoryStore) AppendEvent(_ context.Context, sessionID string, event any) (uint64, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	seq := m.nextEventSeq
	m.nextEventSeq++
	m.events[sessionID] = append(m.events[sessionID], StoreEvent{Seq: seq, Event: event})
	return seq, nil
}

func (m *MemoryStore) EventsSince(_ context.Context, sessionID string, afterSeq uint64, limit int) ([]StoreEvent, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	var out []StoreEvent
	for _, ev := range m.events[sessionID] {
		if ev.Seq > afterSeq {
			out = append(out, ev)
			if limit > 0 && len(out) >= limit {
				break
			}
		}
	}
	if out == nil {
		out = []StoreEvent{}
	}
	return out, nil
}

func (m *MemoryStore) LatestEventSeq(_ context.Context, sessionID string) (uint64, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	bucket := m.events[sessionID]
	if len(bucket) == 0 {
		return 0, nil
	}
	return bucket[len(bucket)-1].Seq, nil
}

func dispatchStoreRequest(ctx context.Context, store HostStore, method string, params map[string]any) (any, error) {
	reqStr := func(key string) (string, error) {
		v, ok := params[key].(string)
		if !ok {
			return "", &RPCError{Code: ErrInvalidParams, Message: "`" + key + "` must be a string"}
		}
		return v, nil
	}
	switch method {
	case StoreSessionCreate:
		sid, err := reqStr("sessionId")
		if err != nil {
			return nil, err
		}
		model, err := reqStr("model")
		if err != nil {
			return nil, err
		}
		wd, err := reqStr("workingDir")
		if err != nil {
			return nil, err
		}
		if err := store.CreateSession(ctx, sid, model, wd); err != nil {
			return nil, err
		}
		return map[string]any{}, nil
	case StoreSessionGet:
		sid, err := reqStr("sessionId")
		if err != nil {
			return nil, err
		}
		sess, err := store.GetSession(ctx, sid)
		if err != nil {
			return nil, err
		}
		return map[string]any{"session": sess}, nil
	case StoreSessionList:
		limit := 100
		if f, ok := params["limit"].(float64); ok {
			limit = int(f)
		}
		list, err := store.ListSessions(ctx, limit)
		if err != nil {
			return nil, err
		}
		if list == nil {
			list = []StoreSession{}
		}
		return map[string]any{"sessions": list}, nil
	case StoreSessionUpdate:
		sid, err := reqStr("sessionId")
		if err != nil {
			return nil, err
		}
		patch, _ := params["patch"].(map[string]any)
		if err := store.UpdateSession(ctx, sid, patch); err != nil {
			return nil, err
		}
		return map[string]any{}, nil
	case StoreSessionDelete:
		sid, err := reqStr("sessionId")
		if err != nil {
			return nil, err
		}
		if err := store.DeleteSession(ctx, sid); err != nil {
			return nil, err
		}
		return map[string]any{}, nil
	case StoreSessionFork:
		src, err := reqStr("sourceSessionId")
		if err != nil {
			return nil, err
		}
		sid, err := reqStr("sessionId")
		if err != nil {
			return nil, err
		}
		var limit *int
		if f, ok := params["messageLimit"].(float64); ok {
			v := int(f)
			limit = &v
		}
		if err := store.ForkSession(ctx, src, sid, limit); err != nil {
			return nil, err
		}
		return map[string]any{}, nil
	case StoreMessagesAppend:
		sid, err := reqStr("sessionId")
		if err != nil {
			return nil, err
		}
		var msgs []StoreNewMessage
		if err := unmarshalInto(params["messages"], &msgs); err != nil {
			return nil, &RPCError{Code: ErrInvalidParams, Message: err.Error()}
		}
		if err := store.AppendMessages(ctx, sid, msgs); err != nil {
			return nil, err
		}
		return map[string]any{}, nil
	case StoreMessagesReplace:
		sid, err := reqStr("sessionId")
		if err != nil {
			return nil, err
		}
		var msgs []StoreNewMessage
		if err := unmarshalInto(params["messages"], &msgs); err != nil {
			return nil, &RPCError{Code: ErrInvalidParams, Message: err.Error()}
		}
		var summary *string
		if s, ok := params["summary"].(string); ok {
			summary = &s
		}
		if err := store.ReplaceMessages(ctx, sid, msgs, summary); err != nil {
			return nil, err
		}
		return map[string]any{}, nil
	case StoreMessagesLoad:
		sid, err := reqStr("sessionId")
		if err != nil {
			return nil, err
		}
		msgs, err := store.LoadMessages(ctx, sid)
		if err != nil {
			return nil, err
		}
		if msgs == nil {
			msgs = []StoreMessage{}
		}
		return map[string]any{"messages": msgs}, nil
	case StoreToolResultRecord:
		record, _ := params["record"].(map[string]any)
		sid, _ := params["sessionId"].(string)
		if sid == "" && record != nil {
			sid, _ = record["sessionId"].(string)
		}
		if err := store.RecordToolResult(ctx, sid, record); err != nil {
			return nil, err
		}
		return map[string]any{}, nil
	case StoreEventsAppend:
		sid, err := reqStr("sessionId")
		if err != nil {
			return nil, err
		}
		seq, err := store.AppendEvent(ctx, sid, params["event"])
		if err != nil {
			return nil, err
		}
		return map[string]any{"seq": seq}, nil
	case StoreEventsSince:
		sid, err := reqStr("sessionId")
		if err != nil {
			return nil, err
		}
		var after uint64
		if f, ok := params["afterSeq"].(float64); ok && f > 0 {
			after = uint64(f)
		}
		limit := 1000
		if f, ok := params["limit"].(float64); ok {
			limit = int(f)
		}
		evs, err := store.EventsSince(ctx, sid, after, limit)
		if err != nil {
			return nil, err
		}
		return map[string]any{"events": evs}, nil
	case StoreEventsLatestSeq:
		sid, err := reqStr("sessionId")
		if err != nil {
			return nil, err
		}
		seq, err := store.LatestEventSeq(ctx, sid)
		if err != nil {
			return nil, err
		}
		return map[string]any{"seq": seq}, nil
	default:
		return nil, &RPCError{Code: ErrMethodNotFound, Message: "Method not found: " + method}
	}
}

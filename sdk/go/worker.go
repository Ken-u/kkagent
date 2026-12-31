package acp

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
	"time"
)

var safeSegmentRe = regexp.MustCompile(`^[A-Za-z0-9._-]{1,128}$`)

type WorkerManagerOptions struct {
	ClientOptions
	WorkspaceRoot string
	MaxWorkers    int
	IdleTimeout   time.Duration
}

type ManagedSession struct {
	SessionID  string
	Workspace  string
	HostMeta   *HostSessionMeta
	McpServers []map[string]any

	mu         sync.Mutex
	client     *Client
	lastActive time.Time
	busy       bool
}

// WorkerManager supervises one isolated `kkagent acp` worker process per active session.
type WorkerManager struct {
	opts          WorkerManagerOptions
	workspaceRoot string
	sem           chan struct{}

	mu       sync.Mutex
	tools    map[string]registeredTool
	sessions map[string]*ManagedSession
}

func NewWorkerManager(opts WorkerManagerOptions) (*WorkerManager, error) {
	if opts.MaxWorkers <= 0 {
		opts.MaxWorkers = 32
	}
	if opts.IdleTimeout == 0 {
		opts.IdleTimeout = 5 * time.Minute
	}
	if opts.Storage == "" && opts.Store != nil {
		opts.Storage = "host"
	}
	var root string
	if opts.WorkspaceRoot != "" {
		abs, err := filepath.Abs(opts.WorkspaceRoot)
		if err != nil {
			return nil, err
		}
		root = abs
	}
	return &WorkerManager{
		opts:          opts,
		workspaceRoot: root,
		sem:           make(chan struct{}, opts.MaxWorkers),
		tools:         make(map[string]registeredTool),
		sessions:      make(map[string]*ManagedSession),
	}, nil
}

func (m *WorkerManager) RegisterTool(spec HostToolSpec, handler ToolHandler) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if spec.InputSchema == nil {
		spec.InputSchema = map[string]any{"type": "object", "properties": map[string]any{}}
	}
	if spec.Approval == "" {
		spec.Approval = "host"
	}
	m.tools[spec.Name] = registeredTool{spec: spec, handler: handler}
}

func (m *WorkerManager) allocateWorkspace(workspace, namespace string) (string, error) {
	if workspace != "" {
		abs, err := filepath.Abs(workspace)
		if err != nil {
			return "", err
		}
		if m.workspaceRoot != "" {
			rel, err := filepath.Rel(m.workspaceRoot, abs)
			if err != nil || strings.HasPrefix(rel, "..") || rel == "." {
				return "", fmt.Errorf("workspace %s escapes workspaceRoot %s", abs, m.workspaceRoot)
			}
		}
		if err := os.MkdirAll(abs, 0o755); err != nil {
			return "", err
		}
		return abs, nil
	}
	if m.workspaceRoot == "" {
		return "", fmt.Errorf("either workspace or WorkspaceRoot must be provided")
	}
	base := m.workspaceRoot
	if namespace != "" {
		if !safeSegmentRe.MatchString(namespace) {
			return "", fmt.Errorf("unsafe namespace: %q", namespace)
		}
		base = filepath.Join(base, namespace)
	}
	var rnd [16]byte
	_, _ = rand.Read(rnd[:])
	dir := filepath.Join(base, hex.EncodeToString(rnd[:]))
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return "", err
	}
	return dir, nil
}

func (m *WorkerManager) spawnWorker(ctx context.Context) (*Client, error) {
	select {
	case m.sem <- struct{}{}:
	case <-ctx.Done():
		return nil, ctx.Err()
	}
	client := NewClient(m.opts.ClientOptions)
	m.mu.Lock()
	for _, entry := range m.tools {
		client.RegisterTool(entry.spec, entry.handler)
	}
	m.mu.Unlock()
	if _, err := client.Initialize(ctx, nil); err != nil {
		_ = client.Close()
		<-m.sem
		return nil, err
	}
	return client, nil
}

func (m *WorkerManager) releaseWorker(s *ManagedSession) {
	client := s.client
	s.client = nil
	if client != nil {
		_ = client.Close()
		<-m.sem
	}
}

func (m *WorkerManager) CreateSession(ctx context.Context, workspace, namespace string, meta *HostSessionMeta, mcpServers []map[string]any) (*ManagedSession, error) {
	cwd, err := m.allocateWorkspace(workspace, namespace)
	if err != nil {
		return nil, err
	}
	client, err := m.spawnWorker(ctx)
	if err != nil {
		return nil, err
	}
	res, err := client.SessionNew(ctx, cwd, meta, mcpServers)
	if err != nil {
		_ = client.Close()
		<-m.sem
		return nil, err
	}
	sid, _ := res["sessionId"].(string)
	managed := &ManagedSession{
		SessionID:  sid,
		Workspace:  cwd,
		HostMeta:   meta,
		McpServers: mcpServers,
		client:     client,
		lastActive: time.Now(),
	}
	m.mu.Lock()
	m.sessions[sid] = managed
	m.mu.Unlock()
	return managed, nil
}

func (m *WorkerManager) Prompt(ctx context.Context, sessionID, text string, onUpdate UpdateHandler) (*PromptResult, error) {
	m.mu.Lock()
	managed, ok := m.sessions[sessionID]
	m.mu.Unlock()
	if !ok {
		if m.opts.Store == nil {
			return nil, fmt.Errorf("unknown session %q", sessionID)
		}
		rec, err := m.opts.Store.GetSession(ctx, sessionID)
		if err != nil || rec == nil {
			return nil, fmt.Errorf("unknown session %q", sessionID)
		}
		managed = &ManagedSession{
			SessionID:  sessionID,
			Workspace:  rec.WorkingDir,
			lastActive: time.Now(),
		}
		m.mu.Lock()
		m.sessions[sessionID] = managed
		m.mu.Unlock()
	}

	managed.mu.Lock()
	defer managed.mu.Unlock()
	managed.busy = true
	managed.lastActive = time.Now()
	defer func() {
		managed.busy = false
		managed.lastActive = time.Now()
	}()

	if managed.client == nil || !managed.client.IsRunning() {
		m.releaseWorker(managed)
		client, err := m.spawnWorker(ctx)
		if err != nil {
			return nil, err
		}
		if _, err := client.SessionLoad(ctx, sessionID, managed.Workspace, managed.HostMeta, managed.McpServers, false); err != nil {
			_ = client.Close()
			<-m.sem
			return nil, err
		}
		managed.client = client
	}
	return managed.client.SessionPrompt(ctx, sessionID, text, onUpdate)
}

func (m *WorkerManager) ensureWorkerLocked(ctx context.Context, managed *ManagedSession) (*Client, error) {
	if managed.client == nil || !managed.client.IsRunning() {
		m.releaseWorker(managed)
		client, err := m.spawnWorker(ctx)
		if err != nil {
			return nil, err
		}
		if _, err := client.SessionLoad(ctx, managed.SessionID, managed.Workspace, managed.HostMeta, managed.McpServers, false); err != nil {
			_ = client.Close()
			<-m.sem
			return nil, err
		}
		managed.client = client
	}
	return managed.client, nil
}

func (m *WorkerManager) SetModel(ctx context.Context, sessionID, modelID string) (map[string]any, error) {
	m.mu.Lock()
	managed, ok := m.sessions[sessionID]
	m.mu.Unlock()
	if !ok {
		return nil, fmt.Errorf("unknown session %q", sessionID)
	}
	managed.mu.Lock()
	defer managed.mu.Unlock()
	client, err := m.ensureWorkerLocked(ctx, managed)
	if err != nil {
		return nil, err
	}
	res, err := client.SessionSetModel(ctx, sessionID, modelID)
	managed.lastActive = time.Now()
	return res, err
}

func (m *WorkerManager) SetMode(ctx context.Context, sessionID, modeID string) (map[string]any, error) {
	m.mu.Lock()
	managed, ok := m.sessions[sessionID]
	m.mu.Unlock()
	if !ok {
		return nil, fmt.Errorf("unknown session %q", sessionID)
	}
	managed.mu.Lock()
	defer managed.mu.Unlock()
	client, err := m.ensureWorkerLocked(ctx, managed)
	if err != nil {
		return nil, err
	}
	res, err := client.SessionSetMode(ctx, sessionID, modeID)
	managed.lastActive = time.Now()
	return res, err
}

func (m *WorkerManager) SetConfigOption(ctx context.Context, sessionID, configID, value string) (map[string]any, error) {
	m.mu.Lock()
	managed, ok := m.sessions[sessionID]
	m.mu.Unlock()
	if !ok {
		return nil, fmt.Errorf("unknown session %q", sessionID)
	}
	managed.mu.Lock()
	defer managed.mu.Unlock()
	client, err := m.ensureWorkerLocked(ctx, managed)
	if err != nil {
		return nil, err
	}
	res, err := client.SessionSetConfigOption(ctx, sessionID, configID, value)
	managed.lastActive = time.Now()
	return res, err
}

func (m *WorkerManager) ModelsList(ctx context.Context, sessionID string) (map[string]any, error) {
	m.mu.Lock()
	managed, ok := m.sessions[sessionID]
	m.mu.Unlock()
	if !ok {
		return nil, fmt.Errorf("unknown session %q", sessionID)
	}
	managed.mu.Lock()
	defer managed.mu.Unlock()
	client, err := m.ensureWorkerLocked(ctx, managed)
	if err != nil {
		return nil, err
	}
	return client.ModelsList(ctx)
}

func (m *WorkerManager) SuspendWorker(ctx context.Context, sessionID string) {
	m.mu.Lock()
	managed, ok := m.sessions[sessionID]
	m.mu.Unlock()
	if !ok {
		return
	}
	managed.mu.Lock()
	defer managed.mu.Unlock()
	if managed.client != nil {
		if managed.client.IsRunning() {
			_, _ = managed.client.SessionClose(ctx, sessionID)
		}
		m.releaseWorker(managed)
	}
}

func (m *WorkerManager) CloseSession(ctx context.Context, sessionID string, removeWorkspace bool) error {
	m.mu.Lock()
	managed, ok := m.sessions[sessionID]
	delete(m.sessions, sessionID)
	m.mu.Unlock()
	if !ok {
		return nil
	}
	managed.mu.Lock()
	if managed.client != nil {
		if managed.client.IsRunning() {
			_, _ = managed.client.SessionClose(ctx, sessionID)
		}
		m.releaseWorker(managed)
	}
	managed.mu.Unlock()
	if removeWorkspace {
		return os.RemoveAll(managed.Workspace)
	}
	return nil
}

func (m *WorkerManager) CloseAll(ctx context.Context) {
	m.mu.Lock()
	ids := make([]string, 0, len(m.sessions))
	for sid := range m.sessions {
		ids = append(ids, sid)
	}
	m.mu.Unlock()
	for _, sid := range ids {
		_ = m.CloseSession(ctx, sid, false)
	}
}

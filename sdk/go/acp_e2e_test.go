package acp

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

func findKkagentBinary(t *testing.T) string {
	t.Helper()
	if envBin := os.Getenv("KKAGENT_BIN"); envBin != "" {
		if _, err := os.Stat(envBin); err == nil {
			return envBin
		}
	}
	candidates := []string{
		filepath.Join("..", "..", "target", "debug", "kkagent"),
		filepath.Join("..", "..", "target", "debug", "kkagent.exe"),
		filepath.Join("..", "..", "target", "release", "kkagent"),
		filepath.Join("..", "..", "target", "release", "kkagent.exe"),
	}
	for _, c := range candidates {
		abs, err := filepath.Abs(c)
		if err == nil {
			if _, err := os.Stat(abs); err == nil {
				return abs
			}
		}
	}
	t.Skip("kkagent binary not built; set KKAGENT_BIN or run cargo build -p kkagent")
	return ""
}

func writeHostConfig(t *testing.T, path, workspaceRoot string) {
	t.Helper()
	rootJSON, err := json.Marshal(workspaceRoot)
	if err != nil {
		t.Fatal(err)
	}
	content := fmt.Sprintf(`default_model = "host-mock"
trusted_workspaces = [%s]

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
tools = ["Read", "Write", "doclib_search"]
permission_mode = "auto"
`, string(rootJSON))
	if err := os.WriteFile(path, []byte(content), 0o600); err != nil {
		t.Fatal(err)
	}
}

type scriptedLLM struct {
	mu      sync.Mutex
	nextID  int
	streams map[string][]map[string]any
}

func newScriptedLLM() *scriptedLLM {
	return &scriptedLLM{nextID: 1, streams: make(map[string][]map[string]any)}
}

func (s *scriptedLLM) Start(_ context.Context, params map[string]any) (string, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	streamID := fmt.Sprintf("go-stream-%d", s.nextID)
	s.nextID++

	msgs, _ := params["messages"].([]any)
	var lastBlocks []any
	if len(msgs) > 0 {
		if last, ok := msgs[len(msgs)-1].(map[string]any); ok {
			lastBlocks, _ = last["content"].([]any)
		}
	}
	var toolParts []string
	var userText strings.Builder
	for _, raw := range lastBlocks {
		b, ok := raw.(map[string]any)
		if !ok {
			continue
		}
		switch b["type"] {
		case "tool_result":
			prefix := "OK"
			if isErr, _ := b["is_error"].(bool); isErr {
				prefix = "ERR"
			}
			toolParts = append(toolParts, fmt.Sprintf("%s:%v", prefix, b["content"]))
		case "text":
			if txt, ok := b["text"].(string); ok {
				userText.WriteString(txt)
			}
		}
	}

	if len(toolParts) > 0 {
		s.streams[streamID] = []map[string]any{
			{"type": "text_delta", "text": "FINAL(" + strings.Join(toolParts, " | ") + ")"},
			{"type": "message_end", "usage": map[string]any{"inputTokens": 10, "outputTokens": 5}, "stopReason": "end_turn"},
		}
		return streamID, nil
	}
	if strings.Contains(userText.String(), "HISTORY_CHECK") {
		s.streams[streamID] = []map[string]any{
			{"type": "text_delta", "text": fmt.Sprintf("HISTORY_LEN=%d", len(msgs))},
			{"type": "message_end", "usage": map[string]any{"inputTokens": 10, "outputTokens": 4}, "stopReason": "end_turn"},
		}
		return streamID, nil
	}

	callID := fmt.Sprintf("call-%d", s.nextID)
	s.nextID++
	toolName := "doclib_search"
	args := map[string]any{"query": strings.TrimSpace(userText.String())}
	if strings.Contains(userText.String(), "DENY_ME") {
		toolName = "Write"
		args = map[string]any{"path": "blocked.txt", "content": "nope"}
	}
	argsJSON, _ := json.Marshal(args)
	s.streams[streamID] = []map[string]any{
		{"type": "tool_use_start", "id": callID, "name": toolName},
		{"type": "tool_use_input_delta", "id": callID, "delta": string(argsJSON)},
		{"type": "tool_use_end", "id": callID},
		{"type": "message_end", "usage": map[string]any{"inputTokens": 10, "outputTokens": 8}, "stopReason": "tool_use"},
	}
	return streamID, nil
}

func (s *scriptedLLM) Next(_ context.Context, streamID string, _ uint64) ([]map[string]any, bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	evs := s.streams[streamID]
	delete(s.streams, streamID)
	return evs, true, nil
}

func (s *scriptedLLM) Cancel(_ context.Context, streamID string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	delete(s.streams, streamID)
}

func TestGoAcpHostToolsReviewAndStorageE2E(t *testing.T) {
	binary := findKkagentBinary(t)
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "ws-1")
	if err := os.MkdirAll(ws, 0o755); err != nil {
		t.Fatal(err)
	}
	cfg := filepath.Join(tmp, "config.toml")
	writeHostConfig(t, cfg, tmp)

	store := NewMemoryStore()
	llm := newScriptedLLM()
	var reviewed []string
	var reviewMu sync.Mutex

	client := NewClient(ClientOptions{
		Binary:      binary,
		ConfigPath:  cfg,
		Storage:     "host",
		Env:         map[string]string{"KKAGENT_HOME": filepath.Join(tmp, "home")},
		Store:       store,
		StoreEvents: true,
		LLM:         llm,
		OnToolReview: func(_ context.Context, req ToolReviewRequest) (ToolReviewReply, error) {
			reviewMu.Lock()
			reviewed = append(reviewed, req.Name)
			reviewMu.Unlock()
			if req.Name == "Write" {
				return DenyReview("blocked by go host"), nil
			}
			return AllowReview(), nil
		},
	})
	defer func() { _ = client.Close() }()

	client.RegisterTool(HostToolSpec{
		Name:        "doclib_search",
		Description: "Search docs",
		ReadOnly:    true,
	}, func(_ context.Context, req ToolCallRequest) (ToolCallResult, error) {
		return ToolCallResult{
			Content: fmt.Sprintf("go-hit:%v@%s", req.Input["query"], filepath.Base(req.Cwd)),
		}, nil
	})

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()

	initRes, err := client.Initialize(ctx, nil)
	if err != nil {
		t.Fatalf("initialize: %v", err)
	}
	if initRes.HostCapabilities == nil || initRes.HostCapabilities.ProtocolVersion == nil || *initRes.HostCapabilities.ProtocolVersion != 1 {
		t.Fatalf("unexpected host capabilities: %+v", initRes.HostCapabilities)
	}

	sess, err := client.SessionNew(ctx, ws, &HostSessionMeta{
		Role:       "evaluator",
		ToolReview: &ToolReviewSpec{Mode: "all"},
		Extensions: &ExtensionOverrides{
			LoadProjectInstructions: BoolPtr(false),
			LoadHooks:               BoolPtr(false),
			LoadPlugins:             BoolPtr(false),
		},
	}, nil)
	if err != nil {
		t.Fatalf("session/new: %v", err)
	}
	sid := sess["sessionId"].(string)

	modelsRes, err := client.ModelsList(ctx)
	if err != nil {
		t.Fatalf("models/list: %v", err)
	}
	if models, _ := modelsRes["models"].([]any); len(models) < 2 {
		t.Fatalf("expected >= 2 models in catalog, got %+v", modelsRes)
	}
	cfgRes, err := client.SessionSetConfigOption(ctx, sid, "model", "host-fast")
	if err != nil {
		t.Fatalf("set_config_option(model): %v", err)
	}
	if opts, _ := cfgRes["configOptions"].([]any); len(opts) < 3 {
		t.Fatalf("expected configOptions in response, got %+v", cfgRes)
	}
	if _, err := client.SessionSetConfigOption(ctx, sid, "thought_level", "low"); err != nil {
		t.Fatalf("set_config_option(thought_level): %v", err)
	}

	res, err := client.SessionPrompt(ctx, sid, "proposal-go", nil)
	if err != nil {
		t.Fatalf("prompt 1: %v", err)
	}
	if res.StopReason != "end_turn" || !strings.Contains(res.Text, "go-hit:proposal-go@ws-1") {
		t.Fatalf("unexpected prompt 1 result: %+v", res)
	}

	res2, err := client.SessionPrompt(ctx, sid, "DENY_ME", nil)
	if err != nil {
		t.Fatalf("prompt 2: %v", err)
	}
	if _, err := os.Stat(filepath.Join(ws, "blocked.txt")); err == nil {
		t.Fatalf("blocked.txt should not have been written")
	}
	if !strings.Contains(res2.Text, "blocked by go host") {
		t.Fatalf("expected denial text, got: %s", res2.Text)
	}

	if _, err := client.SessionClose(ctx, sid); err != nil {
		t.Fatalf("session/close: %v", err)
	}
}

func TestGoAcpWorkerManagerIsolationAndReload(t *testing.T) {
	binary := findKkagentBinary(t)
	tmp := t.TempDir()
	wsRoot := filepath.Join(tmp, "workspaces")
	if err := os.MkdirAll(wsRoot, 0o755); err != nil {
		t.Fatal(err)
	}
	cfg := filepath.Join(tmp, "config.toml")
	writeHostConfig(t, cfg, wsRoot)

	store := NewMemoryStore()
	llm := newScriptedLLM()
	mgr, err := NewWorkerManager(WorkerManagerOptions{
		ClientOptions: ClientOptions{
			Binary:     binary,
			ConfigPath: cfg,
			Env:        map[string]string{"KKAGENT_HOME": filepath.Join(tmp, "home")},
			Store:      store,
			LLM:        llm,
		},
		WorkspaceRoot: wsRoot,
		MaxWorkers:    4,
	})
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	defer mgr.CloseAll(ctx)

	mgr.RegisterTool(HostToolSpec{
		Name:        "doclib_search",
		Description: "Search docs",
		ReadOnly:    true,
	}, func(_ context.Context, req ToolCallRequest) (ToolCallResult, error) {
		return ToolCallResult{
			Content: fmt.Sprintf("ws=%s:%v", filepath.Base(filepath.Dir(req.Cwd)), req.Input["query"]),
		}, nil
	})

	meta := &HostSessionMeta{
		Role:          "evaluator",
		ToolAllowlist: []string{"Read", "doclib_search"},
		Extensions: &ExtensionOverrides{
			LoadProjectInstructions: BoolPtr(false),
			LoadHooks:               BoolPtr(false),
			LoadPlugins:             BoolPtr(false),
		},
	}

	sA, err := mgr.CreateSession(ctx, "", "user-a", meta, nil)
	if err != nil {
		t.Fatal(err)
	}
	sB, err := mgr.CreateSession(ctx, "", "user-b", meta, nil)
	if err != nil {
		t.Fatal(err)
	}
	if sA.Workspace == sB.Workspace {
		t.Fatalf("expected isolated workspaces")
	}

	var wg sync.WaitGroup
	var rA, rB *PromptResult
	var errA, errB error
	wg.Add(2)
	go func() {
		defer wg.Done()
		rA, errA = mgr.Prompt(ctx, sA.SessionID, "doc-A", nil)
	}()
	go func() {
		defer wg.Done()
		rB, errB = mgr.Prompt(ctx, sB.SessionID, "doc-B", nil)
	}()
	wg.Wait()
	if errA != nil || errB != nil {
		t.Fatalf("concurrent prompts failed: errA=%v errB=%v", errA, errB)
	}
	if !strings.Contains(rA.Text, "ws=user-a:doc-A") || !strings.Contains(rB.Text, "ws=user-b:doc-B") {
		t.Fatalf("unexpected concurrent outputs: A=%q B=%q", rA.Text, rB.Text)
	}

	mgr.SuspendWorker(ctx, sA.SessionID)
	rA2, err := mgr.Prompt(ctx, sA.SessionID, "HISTORY_CHECK", nil)
	if err != nil {
		t.Fatalf("reload prompt: %v", err)
	}
	if !strings.Contains(rA2.Text, "HISTORY_LEN=") {
		t.Fatalf("expected history length after reload, got %q", rA2.Text)
	}
	if err := mgr.CloseSession(ctx, sA.SessionID, true); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(sA.Workspace); !os.IsNotExist(err) {
		t.Fatalf("expected workspace to be removed")
	}
}

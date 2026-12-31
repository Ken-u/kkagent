package acp

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"strings"
	"sync"
	"sync/atomic"
)

type ToolHandler func(ctx context.Context, req ToolCallRequest) (ToolCallResult, error)
type ReviewHandler func(ctx context.Context, req ToolReviewRequest) (ToolReviewReply, error)
type UpdateHandler func(ev SessionUpdateEvent)

type HostLLMHandler interface {
	Start(ctx context.Context, params map[string]any) (string, error)
	Next(ctx context.Context, streamID string, waitMs uint64) (events []map[string]any, done bool, err error)
	Cancel(ctx context.Context, streamID string)
}

type ClientOptions struct {
	Binary        string
	ConfigPath            string
	Role                  string
	Storage               string // "sqlite" | "host"
	NoProjectInstructions bool
	NoHooks               bool
	NoPlugins             bool
	ExtraArgs             []string
	Env           map[string]string
	Cwd           string
	ClientName    string
	ClientVersion string
	Store         HostStore
	StoreEvents   bool
	LLM           HostLLMHandler
	OnToolReview  ReviewHandler
	OnPermission  func(ctx context.Context, params map[string]any) (map[string]any, error)
	OnInput       func(ctx context.Context, params map[string]any) (map[string]any, error)
	OnUpdate      UpdateHandler
	OnStderr      func(line string)
}

type registeredTool struct {
	spec    HostToolSpec
	handler ToolHandler
}

type rpcOutcome struct {
	result map[string]any
	err    error
}

// Client is a bidirectional stdio JSON-RPC 2.0 client for `kkagent acp`.
type Client struct {
	opts ClientOptions

	cmd    *exec.Cmd
	stdin  io.WriteCloser
	stdout io.ReadCloser
	stderr io.ReadCloser

	writeMu sync.Mutex
	stateMu sync.Mutex

	tools        map[string]registeredTool
	pending      map[string]chan rpcOutcome
	inflightReq  map[string]context.CancelFunc
	inflightTool map[string]context.CancelFunc
	listeners    map[string]map[uint64]UpdateHandler
	stderrLines  []string

	nextID         atomic.Uint64
	nextListenerID atomic.Uint64
	running        atomic.Bool
	closed         atomic.Bool
	doneCh         chan struct{}
}

func NewClient(opts ClientOptions) *Client {
	if opts.Binary == "" {
		opts.Binary = "kkagent"
	}
	if opts.ClientName == "" {
		opts.ClientName = "kkagent-go-sdk"
	}
	if opts.ClientVersion == "" {
		opts.ClientVersion = "0.1.0"
	}
	return &Client{
		opts:         opts,
		tools:        make(map[string]registeredTool),
		pending:      make(map[string]chan rpcOutcome),
		inflightReq:  make(map[string]context.CancelFunc),
		inflightTool: make(map[string]context.CancelFunc),
		listeners:    make(map[string]map[uint64]UpdateHandler),
		doneCh:       make(chan struct{}),
	}
}

func (c *Client) RegisterTool(spec HostToolSpec, handler ToolHandler) {
	c.stateMu.Lock()
	defer c.stateMu.Unlock()
	if spec.InputSchema == nil {
		spec.InputSchema = map[string]any{"type": "object", "properties": map[string]any{}}
	}
	if spec.Approval == "" {
		spec.Approval = "host"
	}
	c.tools[spec.Name] = registeredTool{spec: spec, handler: handler}
}

func (c *Client) IsRunning() bool {
	return c.running.Load() && !c.closed.Load()
}

func (c *Client) StderrTail() string {
	c.stateMu.Lock()
	defer c.stateMu.Unlock()
	start := 0
	if len(c.stderrLines) > 50 {
		start = len(c.stderrLines) - 50
	}
	return strings.Join(c.stderrLines[start:], "\n")
}

func (c *Client) Start() error {
	c.stateMu.Lock()
	if c.cmd != nil {
		c.stateMu.Unlock()
		return nil
	}
	var args []string
	if c.opts.ConfigPath != "" {
		args = append(args, "--config", c.opts.ConfigPath)
	}
	args = append(args, "acp")
	if c.opts.Role != "" {
		args = append(args, "--role", c.opts.Role)
	}
	if c.opts.NoProjectInstructions {
		args = append(args, "--no-project-instructions")
	}
	if c.opts.NoHooks {
		args = append(args, "--no-hooks")
	}
	if c.opts.NoPlugins {
		args = append(args, "--no-plugins")
	}
	if c.opts.Storage != "" {
		args = append(args, "--storage", c.opts.Storage)
	}
	args = append(args, c.opts.ExtraArgs...)

	cmd := exec.Command(c.opts.Binary, args...)
	if c.opts.Cwd != "" {
		cmd.Dir = c.opts.Cwd
	}
	env := os.Environ()
	for k, v := range c.opts.Env {
		env = append(env, k+"="+v)
	}
	cmd.Env = env

	stdin, err := cmd.StdinPipe()
	if err != nil {
		c.stateMu.Unlock()
		return err
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		c.stateMu.Unlock()
		return err
	}
	stderr, err := cmd.StderrPipe()
	if err != nil {
		c.stateMu.Unlock()
		return err
	}
	if err := cmd.Start(); err != nil {
		c.stateMu.Unlock()
		return err
	}

	c.cmd = cmd
	c.stdin = stdin
	c.stdout = stdout
	c.stderr = stderr
	c.running.Store(true)
	c.stateMu.Unlock()

	go c.readStderrLoop()
	go c.readStdoutLoop()
	return nil
}

func (c *Client) Initialize(ctx context.Context, caps *HostCapabilities) (*InitializeResult, error) {
	if !c.running.Load() {
		if err := c.Start(); err != nil {
			return nil, err
		}
	}
	if caps == nil {
		c.stateMu.Lock()
		hasTools := len(c.tools) > 0
		c.stateMu.Unlock()
		v := HostProtocolVersion
		caps = &HostCapabilities{
			Tools:      hasTools,
			ToolReview: c.opts.OnToolReview != nil,
			LLM:        c.opts.LLM != nil,
			Store: HostStoreCapabilities{
				Sessions: c.opts.Store != nil,
				Events:   c.opts.Store != nil && c.opts.StoreEvents,
			},
			ProtocolVersion: &v,
		}
	}
	raw, err := c.Request(ctx, "initialize", map[string]any{
		"protocolVersion": 1,
		"clientInfo": map[string]any{
			"name":    c.opts.ClientName,
			"version": c.opts.ClientVersion,
		},
		"_meta": map[string]any{HostMetaKey: caps},
	})
	if err != nil {
		return nil, err
	}
	var hostCaps *HostCapabilities
	if meta, ok := raw["_meta"].(map[string]any); ok {
		if hostRaw, ok := meta[HostMetaKey]; ok && hostRaw != nil {
			var parsed HostCapabilities
			if err := unmarshalInto(hostRaw, &parsed); err == nil {
				hostCaps = &parsed
			}
		}
	}
	if caps.ProtocolVersion != nil {
		if hostCaps == nil || hostCaps.ProtocolVersion == nil || *hostCaps.ProtocolVersion != *caps.ProtocolVersion {
			return nil, fmt.Errorf("kkagent binary did not echo expected host protocolVersion %d", *caps.ProtocolVersion)
		}
	}
	pv := 1
	if f, ok := raw["protocolVersion"].(float64); ok {
		pv = int(f)
	}
	agentInfo, _ := raw["agentInfo"].(map[string]any)
	agentCaps, _ := raw["agentCapabilities"].(map[string]any)
	return &InitializeResult{
		ProtocolVersion:   pv,
		AgentInfo:         agentInfo,
		AgentCapabilities: agentCaps,
		HostCapabilities:  hostCaps,
		Raw:               raw,
	}, nil
}

func (c *Client) SessionNew(ctx context.Context, cwd string, meta *HostSessionMeta, mcpServers []map[string]any) (map[string]any, error) {
	params := c.buildSessionParams(cwd, meta, mcpServers)
	return c.Request(ctx, "session/new", params)
}

func (c *Client) SessionLoad(ctx context.Context, sessionID, cwd string, meta *HostSessionMeta, mcpServers []map[string]any, replay bool) (map[string]any, error) {
	cloned := HostSessionMeta{}
	if meta != nil {
		cloned = *meta
	}
	if cloned.Replay == nil {
		cloned.Replay = BoolPtr(replay)
	}
	params := c.buildSessionParams(cwd, &cloned, mcpServers)
	params["sessionId"] = sessionID
	return c.Request(ctx, "session/load", params)
}

func (c *Client) SessionResume(ctx context.Context, sessionID, cwd string, meta *HostSessionMeta, mcpServers []map[string]any) (map[string]any, error) {
	params := c.buildSessionParams(cwd, meta, mcpServers)
	params["sessionId"] = sessionID
	return c.Request(ctx, "session/resume", params)
}

func (c *Client) SessionList(ctx context.Context, cwd string) (map[string]any, error) {
	params := map[string]any{}
	if cwd != "" {
		params["cwd"] = cwd
	}
	return c.Request(ctx, "session/list", params)
}

func (c *Client) SessionClose(ctx context.Context, sessionID string) (map[string]any, error) {
	return c.Request(ctx, "session/close", map[string]any{"sessionId": sessionID})
}

func (c *Client) SessionDelete(ctx context.Context, sessionID string) (map[string]any, error) {
	return c.Request(ctx, "session/delete", map[string]any{"sessionId": sessionID})
}

func (c *Client) SessionSetMode(ctx context.Context, sessionID, modeID string) (map[string]any, error) {
	return c.Request(ctx, "session/set_mode", map[string]any{
		"sessionId": sessionID,
		"modeId":    modeID,
	})
}

func (c *Client) SessionSetModel(ctx context.Context, sessionID, modelID string) (map[string]any, error) {
	return c.Request(ctx, "session/set_model", map[string]any{
		"sessionId": sessionID,
		"modelId":   modelID,
	})
}

func (c *Client) SessionSetConfigOption(ctx context.Context, sessionID, configID, value string) (map[string]any, error) {
	return c.Request(ctx, "session/set_config_option", map[string]any{
		"sessionId": sessionID,
		"configId":  configID,
		"value":     value,
	})
}

func (c *Client) ModelsList(ctx context.Context) (map[string]any, error) {
	return c.Request(ctx, "models/list", map[string]any{})
}

func (c *Client) SessionCancel(sessionID string) error {
	return c.Notify("session/cancel", map[string]any{"sessionId": sessionID})
}

func (c *Client) SessionPrompt(ctx context.Context, sessionID, text string, onUpdate UpdateHandler) (*PromptResult, error) {
	blocks := []map[string]any{{"type": "text", "text": text}}
	return c.SessionPromptBlocks(ctx, sessionID, blocks, onUpdate)
}

func (c *Client) SessionPromptBlocks(ctx context.Context, sessionID string, blocks []map[string]any, onUpdate UpdateHandler) (*PromptResult, error) {
	var (
		mu      sync.Mutex
		updates []SessionUpdateEvent
		textBuf strings.Builder
	)
	listenerID := c.nextListenerID.Add(1)
	c.stateMu.Lock()
	if c.listeners[sessionID] == nil {
		c.listeners[sessionID] = make(map[uint64]UpdateHandler)
	}
	c.listeners[sessionID][listenerID] = func(ev SessionUpdateEvent) {
		mu.Lock()
		updates = append(updates, ev)
		if ev.UpdateType == "agent_message_chunk" && ev.Text != "" {
			textBuf.WriteString(ev.Text)
		}
		mu.Unlock()
		if onUpdate != nil {
			onUpdate(ev)
		}
	}
	c.stateMu.Unlock()

	defer func() {
		c.stateMu.Lock()
		if m := c.listeners[sessionID]; m != nil {
			delete(m, listenerID)
			if len(m) == 0 {
				delete(c.listeners, sessionID)
			}
		}
		c.stateMu.Unlock()
	}()

	raw, err := c.Request(ctx, "session/prompt", map[string]any{
		"sessionId": sessionID,
		"prompt":    blocks,
	})
	if err != nil {
		return nil, err
	}
	stopReason, _ := raw["stopReason"].(string)
	if stopReason == "" {
		stopReason = "end_turn"
	}
	mu.Lock()
	defer mu.Unlock()
	return &PromptResult{
		StopReason: stopReason,
		Text:       textBuf.String(),
		Updates:    updates,
		Raw:        raw,
	}, nil
}

func (c *Client) Request(ctx context.Context, method string, params map[string]any) (map[string]any, error) {
	if !c.IsRunning() {
		return nil, errors.New("acp client is not running")
	}
	id := c.nextID.Add(1)
	key := fmt.Sprintf("%d", id)
	ch := make(chan rpcOutcome, 1)

	c.stateMu.Lock()
	c.pending[key] = ch
	c.stateMu.Unlock()

	defer func() {
		c.stateMu.Lock()
		delete(c.pending, key)
		c.stateMu.Unlock()
	}()

	if params == nil {
		params = map[string]any{}
	}
	if err := c.writeJSON(map[string]any{
		"jsonrpc": "2.0",
		"id":      id,
		"method":  method,
		"params":  params,
	}); err != nil {
		return nil, err
	}

	select {
	case out := <-ch:
		return out.result, out.err
	case <-ctx.Done():
		_ = c.Notify("$/cancel_request", map[string]any{"id": id})
		return nil, ctx.Err()
	}
}

func (c *Client) Notify(method string, params map[string]any) error {
	if !c.IsRunning() {
		return errors.New("acp client is not running")
	}
	if params == nil {
		params = map[string]any{}
	}
	return c.writeJSON(map[string]any{
		"jsonrpc": "2.0",
		"method":  method,
		"params":  params,
	})
}

func (c *Client) Close() error {
	if !c.closed.CompareAndSwap(false, true) {
		return nil
	}
	c.stateMu.Lock()
	for _, cancel := range c.inflightReq {
		cancel()
	}
	c.inflightReq = make(map[string]context.CancelFunc)
	c.inflightTool = make(map[string]context.CancelFunc)
	stdin := c.stdin
	cmd := c.cmd
	c.stateMu.Unlock()

	if stdin != nil {
		_ = stdin.Close()
	}
	if cmd != nil {
		_ = cmd.Wait()
	}
	c.running.Store(false)
	c.failPending(errors.New("acp connection closed"))
	return nil
}

func (c *Client) buildSessionParams(cwd string, meta *HostSessionMeta, mcpServers []map[string]any) map[string]any {
	if mcpServers == nil {
		mcpServers = []map[string]any{}
	}
	params := map[string]any{
		"cwd":        cwd,
		"mcpServers": mcpServers,
	}
	merged := HostSessionMeta{}
	if meta != nil {
		merged = *meta
	}
	existing := make(map[string]bool)
	for _, t := range merged.HostTools {
		existing[t.Name] = true
	}
	c.stateMu.Lock()
	for name, entry := range c.tools {
		if !existing[name] {
			merged.HostTools = append(merged.HostTools, entry.spec)
		}
	}
	c.stateMu.Unlock()

	b, err := json.Marshal(merged)
	if err == nil && string(b) != "{}" {
		params["_meta"] = map[string]any{HostMetaKey: merged}
	}
	return params
}

func (c *Client) writeJSON(payload map[string]any) error {
	b, err := json.Marshal(payload)
	if err != nil {
		return err
	}
	b = append(b, '\n')
	c.writeMu.Lock()
	defer c.writeMu.Unlock()
	if c.stdin == nil {
		return errors.New("stdin closed")
	}
	_, err = c.stdin.Write(b)
	return err
}

func (c *Client) failPending(err error) {
	c.stateMu.Lock()
	defer c.stateMu.Unlock()
	for k, ch := range c.pending {
		select {
		case ch <- rpcOutcome{err: err}:
		default:
		}
		delete(c.pending, k)
	}
}

func (c *Client) readStderrLoop() {
	scanner := bufio.NewScanner(c.stderr)
	scanner.Buffer(make([]byte, 64*1024), 4*1024*1024)
	for scanner.Scan() {
		line := scanner.Text()
		c.stateMu.Lock()
		c.stderrLines = append(c.stderrLines, line)
		if len(c.stderrLines) > 200 {
			c.stderrLines = c.stderrLines[len(c.stderrLines)-200:]
		}
		c.stateMu.Unlock()
		if c.opts.OnStderr != nil {
			c.opts.OnStderr(line)
		}
	}
}

func (c *Client) readStdoutLoop() {
	defer func() {
		c.running.Store(false)
		c.failPending(fmt.Errorf("kkagent acp exited: %s", c.StderrTail()))
		close(c.doneCh)
	}()
	scanner := bufio.NewScanner(c.stdout)
	scanner.Buffer(make([]byte, 64*1024), 16*1024*1024)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var msg map[string]any
		if err := json.Unmarshal([]byte(line), &msg); err != nil {
			continue
		}
		_, hasMethod := msg["method"]
		rawID, hasID := msg["id"]
		if !hasMethod && hasID {
			c.handleResponse(msg)
		} else if hasMethod && (!hasID || rawID == nil) {
			go c.handleNotification(msg)
		} else if hasMethod && hasID {
			go c.handleIncomingRequest(rawID, msg)
		}
	}
}

func idKey(id any) string {
	switch v := id.(type) {
	case string:
		return v
	case float64:
		return fmt.Sprintf("%.0f", v)
	default:
		return fmt.Sprintf("%v", v)
	}
}

func (c *Client) handleResponse(msg map[string]any) {
	key := idKey(msg["id"])
	c.stateMu.Lock()
	ch, ok := c.pending[key]
	if ok {
		delete(c.pending, key)
	}
	c.stateMu.Unlock()
	if !ok {
		return
	}
	if errRaw, exists := msg["error"]; exists && errRaw != nil {
		var rpcErr RPCError
		if err := unmarshalInto(errRaw, &rpcErr); err == nil && rpcErr.Message != "" {
			ch <- rpcOutcome{err: &rpcErr}
		} else {
			ch <- rpcOutcome{err: &RPCError{Code: ErrInternal, Message: fmt.Sprintf("%v", errRaw)}}
		}
		return
	}
	resMap, ok := msg["result"].(map[string]any)
	if !ok {
		resMap = map[string]any{"value": msg["result"]}
	}
	ch <- rpcOutcome{result: resMap}
}

func (c *Client) handleNotification(msg map[string]any) {
	method, _ := msg["method"].(string)
	params, _ := msg["params"].(map[string]any)
	switch method {
	case "session/update":
		sid, _ := params["sessionId"].(string)
		update, _ := params["update"].(map[string]any)
		utype, _ := update["sessionUpdate"].(string)
		var text string
		if content, ok := update["content"].(map[string]any); ok {
			if content["type"] == "text" {
				text, _ = content["text"].(string)
			}
		}
		ev := SessionUpdateEvent{
			SessionID:  sid,
			UpdateType: utype,
			Text:       text,
			Raw:        update,
		}
		if c.opts.OnUpdate != nil {
			c.opts.OnUpdate(ev)
		}
		c.stateMu.Lock()
		var fns []UpdateHandler
		for _, fn := range c.listeners[sid] {
			fns = append(fns, fn)
		}
		c.stateMu.Unlock()
		for _, fn := range fns {
			fn(ev)
		}
	case MethodHostToolCancel:
		sid, _ := params["sessionId"].(string)
		tcid, _ := params["toolCallId"].(string)
		c.stateMu.Lock()
		if cancel, ok := c.inflightTool[sid+":"+tcid]; ok {
			cancel()
			delete(c.inflightTool, sid+":"+tcid)
		}
		c.stateMu.Unlock()
	case MethodHostLlmCancel:
		if c.opts.LLM != nil {
			streamID, _ := params["streamId"].(string)
			c.opts.LLM.Cancel(context.Background(), streamID)
		}
	case "$/cancel_request":
		key := idKey(params["id"])
		c.stateMu.Lock()
		if cancel, ok := c.inflightReq[key]; ok {
			cancel()
			delete(c.inflightReq, key)
		}
		c.stateMu.Unlock()
	}
}

func (c *Client) handleIncomingRequest(reqID any, msg map[string]any) {
	key := idKey(reqID)
	method, _ := msg["method"].(string)
	params, _ := msg["params"].(map[string]any)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	var toolKey string
	c.stateMu.Lock()
	c.inflightReq[key] = cancel
	if method == MethodHostToolCall {
		sid, _ := params["sessionId"].(string)
		tcid, _ := params["toolCallId"].(string)
		toolKey = sid + ":" + tcid
		c.inflightTool[toolKey] = cancel
	}
	c.stateMu.Unlock()

	defer func() {
		c.stateMu.Lock()
		delete(c.inflightReq, key)
		if toolKey != "" {
			delete(c.inflightTool, toolKey)
		}
		c.stateMu.Unlock()
	}()

	res, err := c.dispatchIncoming(ctx, method, params)
	if err != nil {
		var rpcErr *RPCError
		if errors.As(err, &rpcErr) {
			_ = c.writeJSON(map[string]any{
				"jsonrpc": "2.0",
				"id":      reqID,
				"error":   map[string]any{"code": rpcErr.Code, "message": rpcErr.Message},
			})
		} else {
			_ = c.writeJSON(map[string]any{
				"jsonrpc": "2.0",
				"id":      reqID,
				"error":   map[string]any{"code": ErrInternal, "message": err.Error()},
			})
		}
		return
	}
	_ = c.writeJSON(map[string]any{
		"jsonrpc": "2.0",
		"id":      reqID,
		"result":  res,
	})
}

func (c *Client) dispatchIncoming(ctx context.Context, method string, params map[string]any) (any, error) {
	switch {
	case method == MethodHostToolCall:
		name, _ := params["name"].(string)
		c.stateMu.Lock()
		entry, ok := c.tools[name]
		c.stateMu.Unlock()
		if !ok {
			return ToolCallResult{Content: "Unknown host tool: " + name, IsError: true}, nil
		}
		input, _ := params["input"].(map[string]any)
		if input == nil {
			input = map[string]any{"value": params["input"]}
		}
		sid, _ := params["sessionId"].(string)
		tcid, _ := params["toolCallId"].(string)
		cwd, _ := params["cwd"].(string)
		out, err := entry.handler(ctx, ToolCallRequest{
			SessionID:  sid,
			ToolCallID: tcid,
			Name:       name,
			Input:      input,
			Cwd:        cwd,
		})
		if err != nil {
			return ToolCallResult{Content: err.Error(), IsError: true}, nil
		}
		return out, nil

	case method == MethodHostToolReview:
		if c.opts.OnToolReview == nil {
			return DenyReview("no tool reviewer configured"), nil
		}
		var req ToolReviewRequest
		_ = unmarshalInto(params, &req)
		reply, err := c.opts.OnToolReview(ctx, req)
		if err != nil {
			return DenyReview("tool review error: " + err.Error()), nil
		}
		return reply, nil

	case strings.HasPrefix(method, MethodStorePrefix):
		if c.opts.Store == nil {
			return nil, &RPCError{Code: ErrMethodNotFound, Message: "host store not configured"}
		}
		return dispatchStoreRequest(ctx, c.opts.Store, method, params)

	case method == MethodHostLlmStart:
		if c.opts.LLM == nil {
			return nil, &RPCError{Code: ErrMethodNotFound, Message: "host llm not configured"}
		}
		streamID, err := c.opts.LLM.Start(ctx, params)
		if err != nil {
			return nil, err
		}
		return map[string]any{"streamId": streamID}, nil

	case method == MethodHostLlmNext:
		if c.opts.LLM == nil {
			return nil, &RPCError{Code: ErrMethodNotFound, Message: "host llm not configured"}
		}
		streamID, _ := params["streamId"].(string)
		var waitMs uint64
		if f, ok := params["waitMs"].(float64); ok && f > 0 {
			waitMs = uint64(f)
		}
		events, done, err := c.opts.LLM.Next(ctx, streamID, waitMs)
		if err != nil {
			return nil, err
		}
		if events == nil {
			events = []map[string]any{}
		}
		return map[string]any{"events": events, "done": done}, nil

	case method == "session/request_permission":
		if c.opts.OnPermission != nil {
			return c.opts.OnPermission(ctx, params)
		}
		return map[string]any{"outcome": map[string]any{"outcome": "cancelled"}}, nil

	case method == "session/request_input":
		if c.opts.OnInput != nil {
			return c.opts.OnInput(ctx, params)
		}
		return map[string]any{"answers": map[string]any{}}, nil

	default:
		return nil, &RPCError{Code: ErrMethodNotFound, Message: "Method not found: " + method}
	}
}

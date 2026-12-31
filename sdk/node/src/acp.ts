/**
 * Official TypeScript / Node.js ACP v1 + `_kkagent/*` bidirectional host SDK.
 *
 * Drives `kkagent acp` over stdio JSON-RPC 2.0 with full support for:
 * - capability & protocolVersion negotiation (`_meta["kkagent/host"]`)
 * - host tools (`_kkagent/tool/call`, `_kkagent/tool/cancel`, `$/cancel_request`)
 * - pre-execution tool review (`_kkagent/tool/review`)
 * - host-backed storage (`_kkagent/store/*`) + reference `MemoryHostStore`
 * - host-driven LLM calls (`_kkagent/llm/{start,next,cancel}`)
 * - `AcpWorkerManager` for isolated per-session OS worker processes
 */

import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { randomUUID } from "node:crypto";
import { mkdir, rm } from "node:fs/promises";
import { basename, relative, resolve as resolvePath } from "node:path";
import { createInterface, type Interface as ReadlineInterface } from "node:readline";

export const HOST_META_KEY = "kkagent/host";
export const HOST_PROTOCOL_VERSION = 1;

export const METHOD_HOST_TOOL_CALL = "_kkagent/tool/call";
export const METHOD_HOST_TOOL_CANCEL = "_kkagent/tool/cancel";
export const METHOD_HOST_TOOL_REVIEW = "_kkagent/tool/review";
export const METHOD_STORE_PREFIX = "_kkagent/store/";
export const METHOD_HOST_LLM_START = "_kkagent/llm/start";
export const METHOD_HOST_LLM_NEXT = "_kkagent/llm/next";
export const METHOD_HOST_LLM_CANCEL = "_kkagent/llm/cancel";

export const STORE_METHODS = {
  SESSION_CREATE: "_kkagent/store/session/create",
  SESSION_GET: "_kkagent/store/session/get",
  SESSION_LIST: "_kkagent/store/session/list",
  SESSION_UPDATE: "_kkagent/store/session/update",
  SESSION_DELETE: "_kkagent/store/session/delete",
  SESSION_FORK: "_kkagent/store/session/fork",
  MESSAGES_APPEND: "_kkagent/store/messages/append",
  MESSAGES_REPLACE: "_kkagent/store/messages/replace",
  MESSAGES_LOAD: "_kkagent/store/messages/load",
  TOOL_RESULT_RECORD: "_kkagent/store/toolResult/record",
  EVENTS_APPEND: "_kkagent/store/events/append",
  EVENTS_SINCE: "_kkagent/store/events/since",
  EVENTS_LATEST_SEQ: "_kkagent/store/events/latestSeq",
} as const;

export const ERROR_SESSION_NOT_FOUND = -32002;
export const ERROR_SESSION_EXISTS = -32003;
export const ERROR_INVALID_PARAMS = -32602;
export const ERROR_METHOD_NOT_FOUND = -32601;
export const ERROR_INTERNAL = -32603;

export class AcpRpcError extends Error {
  readonly code: number;
  readonly data?: unknown;

  constructor(code: number, message: string, data?: unknown) {
    super(`RPC error ${code}: ${message}`);
    this.name = "AcpRpcError";
    this.code = code;
    this.data = data;
  }
}

export interface HostStoreCapabilities {
  sessions?: boolean;
  events?: boolean;
}

export interface HostCapabilities {
  tools?: boolean;
  toolReview?: boolean;
  llm?: boolean;
  store?: HostStoreCapabilities;
  protocolVersion?: number;
}

export interface HostToolSpec {
  name: string;
  description?: string;
  inputSchema?: Record<string, unknown>;
  readOnly?: boolean;
  approval?: "host" | "ask";
  timeoutSecs?: number;
}

export interface ExtensionOverrides {
  loadProjectInstructions?: boolean;
  loadHooks?: boolean;
  loadPlugins?: boolean;
}

export interface ToolReviewSpec {
  mode: "off" | "mutating" | "all";
  timeoutSecs?: number;
}

export interface HostSessionMeta {
  role?: string;
  toolAllowlist?: string[];
  hostTools?: HostToolSpec[];
  extensions?: ExtensionOverrides;
  permissionMode?: "manual" | "yolo" | "auto";
  toolReview?: ToolReviewSpec;
  replay?: boolean;
}

export interface ToolCallRequest {
  sessionId: string;
  toolCallId: string;
  name: string;
  input: Record<string, unknown>;
  cwd: string;
  signal: AbortSignal;
}

export interface ToolCallResult {
  content: string | Array<Record<string, unknown>>;
  isError?: boolean;
}

export interface ToolReviewRequest {
  sessionId: string;
  toolCallId: string;
  name: string;
  input: unknown;
  cwd: string;
  readOnly: boolean;
}

export interface ToolReviewReply {
  decision: "allow" | "deny";
  reason?: string;
}

export interface SessionUpdateEvent {
  sessionId: string;
  updateType: string;
  text?: string;
  raw: Record<string, unknown>;
}

export interface StoreSession {
  sessionId: string;
  title: string | null;
  model: string;
  fallbackModel: string | null;
  workingDir: string;
  createdAt: string;
  updatedAt: string;
  messageCount: number;
  isArchived: boolean;
  parentSessionId: string | null;
}

export interface StoreNewMessage {
  role: string;
  contentJson: string;
}

export interface StoreMessage {
  id: number;
  role: string;
  contentJson: string;
  tokenCount?: number | null;
  createdAt: string;
}

export interface StoreSessionPatch {
  title?: string;
  model?: string;
  fallbackModel?: string | null;
  archived?: boolean;
  parentSessionId?: string;
}

export interface StoreEvent {
  seq: number;
  event: unknown;
}

export interface HostStore {
  createSession(sessionId: string, model: string, workingDir: string): Promise<void> | void;
  getSession(sessionId: string): Promise<StoreSession | null> | StoreSession | null;
  listSessions(limit: number): Promise<StoreSession[]> | StoreSession[];
  updateSession(sessionId: string, patch: StoreSessionPatch): Promise<void> | void;
  deleteSession(sessionId: string): Promise<void> | void;
  forkSession(
    sourceSessionId: string,
    sessionId: string,
    messageLimit?: number | null,
  ): Promise<void> | void;
  appendMessages(sessionId: string, messages: StoreNewMessage[]): Promise<void> | void;
  replaceMessages(
    sessionId: string,
    messages: StoreNewMessage[],
    summary?: string | null,
  ): Promise<void> | void;
  loadMessages(sessionId: string): Promise<StoreMessage[]> | StoreMessage[];
  recordToolResult(sessionId: string, record: Record<string, unknown>): Promise<void> | void;
  appendEvent?(sessionId: string, event: unknown): Promise<number> | number;
  eventsSince?(sessionId: string, afterSeq: number, limit: number): Promise<StoreEvent[]> | StoreEvent[];
  latestEventSeq?(sessionId: string): Promise<number> | number;
}

export interface HostLlmHandler {
  start(params: Record<string, unknown>): Promise<{ streamId: string }> | { streamId: string };
  next(params: { streamId: string; waitMs?: number }): Promise<{
    events: Array<Record<string, unknown>>;
    done: boolean;
  }> | { events: Array<Record<string, unknown>>; done: boolean };
  cancel?(streamId: string): Promise<void> | void;
}

export type ToolHandler = (
  req: ToolCallRequest,
) => Promise<ToolCallResult | string | unknown> | ToolCallResult | string | unknown;
export type ReviewHandler = (
  req: ToolReviewRequest,
) => Promise<ToolReviewReply> | ToolReviewReply;
export type UpdateHandler = (event: SessionUpdateEvent) => Promise<void> | void;

export interface AcpHostClientOptions {
  binary?: string;
  configPath?: string;
  role?: string;
  storage?: "sqlite" | "host";
  noProjectInstructions?: boolean;
  noHooks?: boolean;
  noPlugins?: boolean;
  extraArgs?: string[];
  env?: Record<string, string>;
  cwd?: string;
  clientName?: string;
  clientVersion?: string;
  store?: HostStore;
  storeEvents?: boolean;
  llm?: HostLlmHandler;
  onToolReview?: ReviewHandler;
  onPermission?: (params: Record<string, unknown>) => Promise<Record<string, unknown>> | Record<string, unknown>;
  onInput?: (params: Record<string, unknown>) => Promise<Record<string, unknown>> | Record<string, unknown>;
  onUpdate?: UpdateHandler;
  onStderr?: (line: string) => void;
}

export interface PromptResult {
  stopReason: string;
  text: string;
  updates: SessionUpdateEvent[];
  raw: Record<string, unknown>;
}

export class MemoryHostStore implements HostStore {
  private readonly sessions = new Map<string, StoreSession>();
  private readonly messages = new Map<string, StoreMessage[]>();
  private readonly toolResults = new Map<string, Array<Record<string, unknown>>>();
  private readonly events = new Map<string, StoreEvent[]>();
  private nextMsgId = 1;
  private nextEventSeq = 1;

  createSession(sessionId: string, model: string, workingDir: string): void {
    if (this.sessions.has(sessionId)) {
      throw new AcpRpcError(ERROR_SESSION_EXISTS, `session already exists: ${sessionId}`);
    }
    const now = new Date().toISOString();
    this.sessions.set(sessionId, {
      sessionId,
      title: null,
      model,
      fallbackModel: null,
      workingDir,
      createdAt: now,
      updatedAt: now,
      messageCount: 0,
      isArchived: false,
      parentSessionId: null,
    });
    this.messages.set(sessionId, []);
    this.toolResults.set(sessionId, []);
    if (!this.events.has(sessionId)) this.events.set(sessionId, []);
  }

  getSession(sessionId: string): StoreSession | null {
    const sess = this.sessions.get(sessionId);
    return sess ? { ...sess } : null;
  }

  listSessions(limit: number): StoreSession[] {
    return Array.from(this.sessions.values())
      .filter((s) => !s.isArchived)
      .sort((a, b) => b.updatedAt.localeCompare(a.updatedAt))
      .slice(0, Math.max(0, limit))
      .map((s) => ({ ...s }));
  }

  updateSession(sessionId: string, patch: StoreSessionPatch): void {
    const sess = this.sessions.get(sessionId);
    if (!sess) throw new AcpRpcError(ERROR_SESSION_NOT_FOUND, `session not found: ${sessionId}`);
    if (patch.title !== undefined) sess.title = patch.title;
    if (patch.model !== undefined) sess.model = patch.model;
    if ("fallbackModel" in patch) sess.fallbackModel = patch.fallbackModel ?? null;
    if (patch.archived !== undefined) sess.isArchived = Boolean(patch.archived);
    if (patch.parentSessionId !== undefined) sess.parentSessionId = patch.parentSessionId;
    sess.updatedAt = new Date().toISOString();
  }

  deleteSession(sessionId: string): void {
    if (!this.sessions.has(sessionId)) {
      throw new AcpRpcError(ERROR_SESSION_NOT_FOUND, `session not found: ${sessionId}`);
    }
    this.sessions.delete(sessionId);
    this.messages.delete(sessionId);
    this.toolResults.delete(sessionId);
  }

  forkSession(sourceSessionId: string, sessionId: string, messageLimit?: number | null): void {
    const src = this.sessions.get(sourceSessionId);
    if (!src) throw new AcpRpcError(ERROR_SESSION_NOT_FOUND, `session not found: ${sourceSessionId}`);
    if (this.sessions.has(sessionId)) {
      throw new AcpRpcError(ERROR_SESSION_EXISTS, `session already exists: ${sessionId}`);
    }
    const now = new Date().toISOString();
    const srcMsgs = this.messages.get(sourceSessionId) ?? [];
    const sliced = messageLimit != null ? srcMsgs.slice(0, messageLimit) : srcMsgs;
    const copied = sliced.map((m) => ({
      id: this.nextMsgId++,
      role: m.role,
      contentJson: m.contentJson,
      tokenCount: m.tokenCount ?? null,
      createdAt: m.createdAt,
    }));
    this.sessions.set(sessionId, {
      ...src,
      sessionId,
      createdAt: now,
      updatedAt: now,
      messageCount: copied.length,
      isArchived: false,
      parentSessionId: sourceSessionId,
    });
    this.messages.set(sessionId, copied);
    this.toolResults.set(sessionId, []);
    if (!this.events.has(sessionId)) this.events.set(sessionId, []);
  }

  appendMessages(sessionId: string, messages: StoreNewMessage[]): void {
    const sess = this.sessions.get(sessionId);
    if (!sess) throw new AcpRpcError(ERROR_SESSION_NOT_FOUND, `session not found: ${sessionId}`);
    const now = new Date().toISOString();
    const bucket = this.messages.get(sessionId) ?? [];
    for (const m of messages) {
      bucket.push({
        id: this.nextMsgId++,
        role: m.role,
        contentJson: m.contentJson,
        tokenCount: null,
        createdAt: now,
      });
    }
    this.messages.set(sessionId, bucket);
    sess.messageCount = bucket.length;
    sess.updatedAt = now;
  }

  replaceMessages(sessionId: string, messages: StoreNewMessage[]): void {
    const sess = this.sessions.get(sessionId);
    if (!sess) throw new AcpRpcError(ERROR_SESSION_NOT_FOUND, `session not found: ${sessionId}`);
    const now = new Date().toISOString();
    const replaced = messages.map((m) => ({
      id: this.nextMsgId++,
      role: m.role,
      contentJson: m.contentJson,
      tokenCount: null,
      createdAt: now,
    }));
    this.messages.set(sessionId, replaced);
    sess.messageCount = replaced.length;
    sess.updatedAt = now;
  }

  loadMessages(sessionId: string): StoreMessage[] {
    if (!this.sessions.has(sessionId)) {
      throw new AcpRpcError(ERROR_SESSION_NOT_FOUND, `session not found: ${sessionId}`);
    }
    return (this.messages.get(sessionId) ?? []).map((m) => ({ ...m }));
  }

  recordToolResult(sessionId: string, record: Record<string, unknown>): void {
    if (!this.sessions.has(sessionId)) {
      throw new AcpRpcError(ERROR_SESSION_NOT_FOUND, `session not found: ${sessionId}`);
    }
    const bucket = this.toolResults.get(sessionId) ?? [];
    bucket.push({ ...record });
    this.toolResults.set(sessionId, bucket);
  }

  appendEvent(sessionId: string, event: unknown): number {
    const seq = this.nextEventSeq++;
    const bucket = this.events.get(sessionId) ?? [];
    bucket.push({ seq, event });
    this.events.set(sessionId, bucket);
    return seq;
  }

  eventsSince(sessionId: string, afterSeq: number, limit: number): StoreEvent[] {
    const bucket = this.events.get(sessionId) ?? [];
    return bucket.filter((e) => e.seq > afterSeq).slice(0, Math.max(0, limit));
  }

  latestEventSeq(sessionId: string): number {
    const bucket = this.events.get(sessionId) ?? [];
    return bucket.length ? bucket[bucket.length - 1].seq : 0;
  }
}

export async function dispatchStoreRequest(
  store: HostStore,
  method: string,
  params: Record<string, unknown>,
): Promise<Record<string, unknown>> {
  const reqStr = (key: string): string => {
    const val = params[key];
    if (typeof val !== "string") {
      throw new AcpRpcError(ERROR_INVALID_PARAMS, `\`${key}\` must be a string`);
    }
    return val;
  };

  switch (method) {
    case STORE_METHODS.SESSION_CREATE:
      await store.createSession(reqStr("sessionId"), reqStr("model"), reqStr("workingDir"));
      return {};
    case STORE_METHODS.SESSION_GET:
      return { session: await store.getSession(reqStr("sessionId")) };
    case STORE_METHODS.SESSION_LIST:
      return { sessions: await store.listSessions(Number(params.limit ?? 100)) };
    case STORE_METHODS.SESSION_UPDATE:
      await store.updateSession(
        reqStr("sessionId"),
        (params.patch ?? {}) as StoreSessionPatch,
      );
      return {};
    case STORE_METHODS.SESSION_DELETE:
      await store.deleteSession(reqStr("sessionId"));
      return {};
    case STORE_METHODS.SESSION_FORK:
      await store.forkSession(
        reqStr("sourceSessionId"),
        reqStr("sessionId"),
        params.messageLimit == null ? null : Number(params.messageLimit),
      );
      return {};
    case STORE_METHODS.MESSAGES_APPEND:
      await store.appendMessages(
        reqStr("sessionId"),
        (params.messages ?? []) as StoreNewMessage[],
      );
      return {};
    case STORE_METHODS.MESSAGES_REPLACE:
      await store.replaceMessages(
        reqStr("sessionId"),
        (params.messages ?? []) as StoreNewMessage[],
        params.summary == null ? null : String(params.summary),
      );
      return {};
    case STORE_METHODS.MESSAGES_LOAD:
      return { messages: await store.loadMessages(reqStr("sessionId")) };
    case STORE_METHODS.TOOL_RESULT_RECORD: {
      const record = (params.record ?? {}) as Record<string, unknown>;
      const sid = String(params.sessionId ?? record.sessionId ?? "");
      await store.recordToolResult(sid, record);
      return {};
    }
    case STORE_METHODS.EVENTS_APPEND:
      if (!store.appendEvent) {
        throw new AcpRpcError(ERROR_METHOD_NOT_FOUND, "event store not implemented");
      }
      return { seq: await store.appendEvent(reqStr("sessionId"), params.event) };
    case STORE_METHODS.EVENTS_SINCE:
      if (!store.eventsSince) {
        throw new AcpRpcError(ERROR_METHOD_NOT_FOUND, "event store not implemented");
      }
      return {
        events: await store.eventsSince(
          reqStr("sessionId"),
          Number(params.afterSeq ?? 0),
          Number(params.limit ?? 1000),
        ),
      };
    case STORE_METHODS.EVENTS_LATEST_SEQ:
      if (!store.latestEventSeq) {
        throw new AcpRpcError(ERROR_METHOD_NOT_FOUND, "event store not implemented");
      }
      return { seq: await store.latestEventSeq(reqStr("sessionId")) };
    default:
      throw new AcpRpcError(ERROR_METHOD_NOT_FOUND, `Method not found: ${method}`);
  }
}

interface PendingRpc {
  resolve: (value: Record<string, unknown>) => void;
  reject: (err: Error) => void;
  timer?: NodeJS.Timeout;
}

export class AcpHostClient {
  private readonly opts: AcpHostClientOptions;
  private readonly tools = new Map<string, { spec: HostToolSpec; handler: ToolHandler }>();
  private readonly pending = new Map<string, PendingRpc>();
  private readonly inflightIncoming = new Map<string, AbortController>();
  private readonly inflightTools = new Map<string, AbortController>();
  private readonly sessionListeners = new Map<string, Set<UpdateHandler>>();
  private readonly stderrLines: string[] = [];
  private proc: ChildProcessWithoutNullStreams | null = null;
  private rl: ReadlineInterface | null = null;
  private nextId = 1;
  private closed = false;

  constructor(opts: AcpHostClientOptions = {}) {
    this.opts = opts;
  }

  registerTool(spec: HostToolSpec, handler: ToolHandler): void {
    this.tools.set(spec.name, { spec, handler });
  }

  get isRunning(): boolean {
    return this.proc !== null && this.proc.exitCode === null && !this.closed;
  }

  get stderrTail(): string {
    return this.stderrLines.slice(-50).join("\n");
  }

  start(): void {
    if (this.proc) return;
    const args: string[] = [];
    if (this.opts.configPath) args.push("--config", this.opts.configPath);
    args.push("acp");
    if (this.opts.role) args.push("--role", this.opts.role);
    if (this.opts.noProjectInstructions) args.push("--no-project-instructions");
    if (this.opts.noHooks) args.push("--no-hooks");
    if (this.opts.noPlugins) args.push("--no-plugins");
    if (this.opts.storage) args.push("--storage", this.opts.storage);
    if (this.opts.extraArgs) args.push(...this.opts.extraArgs);

    const proc = spawn(this.opts.binary ?? "kkagent", args, {
      cwd: this.opts.cwd,
      env: { ...process.env, ...(this.opts.env ?? {}) },
      stdio: ["pipe", "pipe", "pipe"],
    });
    this.proc = proc;

    const stderrRl = createInterface({ input: proc.stderr });
    stderrRl.on("line", (line) => {
      this.stderrLines.push(line);
      if (this.stderrLines.length > 200) this.stderrLines.splice(0, this.stderrLines.length - 200);
      this.opts.onStderr?.(line);
    });

    const stdoutRl = createInterface({ input: proc.stdout });
    this.rl = stdoutRl;
    stdoutRl.on("line", (line) => {
      const trimmed = line.trim();
      if (!trimmed) return;
      let msg: Record<string, unknown>;
      try {
        msg = JSON.parse(trimmed) as Record<string, unknown>;
      } catch {
        return;
      }
      if (typeof msg !== "object" || msg === null) return;
      if (!("method" in msg) && "id" in msg) {
        this.handleResponse(msg);
      } else if ("method" in msg && (msg.id === undefined || msg.id === null)) {
        void this.handleNotification(msg);
      } else if ("method" in msg && "id" in msg) {
        void this.handleIncomingRequest(msg.id, msg);
      }
    });

    proc.on("exit", (code) => {
      this.failPending(new Error(`kkagent acp exited (code=${code}): ${this.stderrTail}`));
    });
    proc.on("error", (err) => {
      this.failPending(err);
    });
  }

  async initialize(
    capabilities?: HostCapabilities,
    timeoutMs = 30_000,
  ): Promise<{
    protocolVersion: number;
    agentInfo: Record<string, unknown>;
    agentCapabilities: Record<string, unknown>;
    hostCapabilities: HostCapabilities | null;
    raw: Record<string, unknown>;
  }> {
    if (!this.proc) this.start();
    const caps: HostCapabilities = capabilities ?? {
      tools: this.tools.size > 0,
      toolReview: Boolean(this.opts.onToolReview),
      llm: Boolean(this.opts.llm),
      store: {
        sessions: Boolean(this.opts.store),
        events: Boolean(this.opts.store && this.opts.storeEvents),
      },
      protocolVersion: HOST_PROTOCOL_VERSION,
    };
    const raw = await this.request(
      "initialize",
      {
        protocolVersion: 1,
        clientInfo: {
          name: this.opts.clientName ?? "kkagent-node-sdk",
          version: this.opts.clientVersion ?? "0.1.0",
        },
        _meta: { [HOST_META_KEY]: caps },
      },
      timeoutMs,
    );
    const meta = (raw._meta as Record<string, unknown> | undefined)?.[HOST_META_KEY] as
      | HostCapabilities
      | undefined;
    if (caps.protocolVersion !== undefined) {
      if (!meta || meta.protocolVersion !== caps.protocolVersion) {
        throw new Error(
          `kkagent binary did not echo expected host protocolVersion ${caps.protocolVersion}`,
        );
      }
    }
    return {
      protocolVersion: Number(raw.protocolVersion ?? 1),
      agentInfo: (raw.agentInfo as Record<string, unknown>) ?? {},
      agentCapabilities: (raw.agentCapabilities as Record<string, unknown>) ?? {},
      hostCapabilities: meta ?? null,
      raw,
    };
  }

  async sessionNew(
    cwd: string,
    options: {
      hostMeta?: HostSessionMeta;
      mcpServers?: Array<Record<string, unknown>>;
      initialMessage?: unknown;
      includeRegisteredTools?: boolean;
      timeoutMs?: number;
    } = {},
  ): Promise<Record<string, unknown>> {
    const params = this.buildSessionParams(
      cwd,
      options.hostMeta,
      options.mcpServers,
      options.includeRegisteredTools ?? true,
    );
    if (options.initialMessage !== undefined) params.initialMessage = options.initialMessage;
    return this.request("session/new", params, options.timeoutMs ?? 30_000);
  }

  async sessionLoad(
    sessionId: string,
    cwd: string,
    options: {
      hostMeta?: HostSessionMeta;
      mcpServers?: Array<Record<string, unknown>>;
      replay?: boolean;
      includeRegisteredTools?: boolean;
      timeoutMs?: number;
    } = {},
  ): Promise<Record<string, unknown>> {
    const meta: HostSessionMeta = {
      ...(options.hostMeta ?? {}),
      replay: options.hostMeta?.replay ?? options.replay ?? false,
    };
    const params = this.buildSessionParams(
      cwd,
      meta,
      options.mcpServers,
      options.includeRegisteredTools ?? true,
    );
    params.sessionId = sessionId;
    return this.request("session/load", params, options.timeoutMs ?? 30_000);
  }

  async sessionResume(
    sessionId: string,
    cwd: string,
    options: {
      hostMeta?: HostSessionMeta;
      mcpServers?: Array<Record<string, unknown>>;
      includeRegisteredTools?: boolean;
      timeoutMs?: number;
    } = {},
  ): Promise<Record<string, unknown>> {
    const params = this.buildSessionParams(
      cwd,
      options.hostMeta,
      options.mcpServers,
      options.includeRegisteredTools ?? true,
    );
    params.sessionId = sessionId;
    return this.request("session/resume", params, options.timeoutMs ?? 30_000);
  }

  async sessionList(cwd?: string, timeoutMs = 30_000): Promise<Record<string, unknown>> {
    return this.request("session/list", cwd ? { cwd } : {}, timeoutMs);
  }

  async sessionClose(sessionId: string, timeoutMs = 30_000): Promise<Record<string, unknown>> {
    return this.request("session/close", { sessionId }, timeoutMs);
  }

  async sessionDelete(sessionId: string, timeoutMs = 30_000): Promise<Record<string, unknown>> {
    return this.request("session/delete", { sessionId }, timeoutMs);
  }

  async sessionSetMode(
    sessionId: string,
    modeId: string,
    timeoutMs = 30_000,
  ): Promise<Record<string, unknown>> {
    return this.request("session/set_mode", { sessionId, modeId }, timeoutMs);
  }

  async sessionSetModel(
    sessionId: string,
    modelId: string,
    timeoutMs = 30_000,
  ): Promise<Record<string, unknown>> {
    return this.request("session/set_model", { sessionId, modelId }, timeoutMs);
  }

  async sessionSetConfigOption(
    sessionId: string,
    configId: string,
    value: string,
    timeoutMs = 30_000,
  ): Promise<Record<string, unknown>> {
    return this.request("session/set_config_option", { sessionId, configId, value }, timeoutMs);
  }

  async modelsList(timeoutMs = 30_000): Promise<Record<string, unknown>> {
    return this.request("models/list", {}, timeoutMs);
  }

  sessionCancel(sessionId: string): void {
    this.notify("session/cancel", { sessionId });
  }

  async sessionPrompt(
    sessionId: string,
    prompt: string | Array<Record<string, unknown>>,
    options: { onUpdate?: UpdateHandler; timeoutMs?: number } = {},
  ): Promise<PromptResult> {
    const blocks = typeof prompt === "string" ? [{ type: "text", text: prompt }] : prompt;
    const updates: SessionUpdateEvent[] = [];
    const textParts: string[] = [];
    const capture: UpdateHandler = async (event) => {
      updates.push(event);
      if (event.updateType === "agent_message_chunk" && event.text !== undefined) {
        textParts.push(event.text);
      }
      if (options.onUpdate) await options.onUpdate(event);
    };
    let set = this.sessionListeners.get(sessionId);
    if (!set) {
      set = new Set();
      this.sessionListeners.set(sessionId, set);
    }
    set.add(capture);
    try {
      const raw = await this.request(
        "session/prompt",
        { sessionId, prompt: blocks },
        options.timeoutMs,
      );
      return {
        stopReason: String(raw.stopReason ?? "end_turn"),
        text: textParts.join(""),
        updates,
        raw,
      };
    } finally {
      set.delete(capture);
      if (set.size === 0) this.sessionListeners.delete(sessionId);
    }
  }

  request(
    method: string,
    params: Record<string, unknown> = {},
    timeoutMs?: number,
  ): Promise<Record<string, unknown>> {
    if (!this.proc || this.closed) {
      return Promise.reject(new Error("AcpHostClient is not running"));
    }
    const id = this.nextId++;
    const key = String(id);
    return new Promise((resolve, reject) => {
      const entry: PendingRpc = { resolve, reject };
      if (timeoutMs !== undefined && timeoutMs > 0) {
        entry.timer = setTimeout(() => {
          this.pending.delete(key);
          reject(new Error(`ACP request ${method} timed out after ${timeoutMs}ms`));
        }, timeoutMs);
      }
      this.pending.set(key, entry);
      this.writeJson({ jsonrpc: "2.0", id, method, params });
    });
  }

  notify(method: string, params: Record<string, unknown> = {}): void {
    if (!this.proc || this.closed) return;
    this.writeJson({ jsonrpc: "2.0", method, params });
  }

  async close(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    for (const ac of this.inflightIncoming.values()) ac.abort();
    this.inflightIncoming.clear();
    this.inflightTools.clear();
    const proc = this.proc;
    this.proc = null;
    if (proc) {
      try {
        proc.stdin.end();
      } catch {
        // ignore
      }
      await new Promise<void>((resolve) => {
        if (proc.exitCode !== null) {
          resolve();
          return;
        }
        const killTimer = setTimeout(() => {
          try {
            proc.kill("SIGTERM");
          } catch {
            // ignore
          }
          setTimeout(() => {
            try {
              proc.kill("SIGKILL");
            } catch {
              // ignore
            }
            resolve();
          }, 1500);
        }, 2000);
        proc.once("exit", () => {
          clearTimeout(killTimer);
          resolve();
        });
      });
    }
    this.rl?.close();
    this.rl = null;
    this.failPending(new Error("ACP connection closed"));
  }

  private buildSessionParams(
    cwd: string,
    hostMeta: HostSessionMeta | undefined,
    mcpServers: Array<Record<string, unknown>> | undefined,
    includeRegisteredTools: boolean,
  ): Record<string, unknown> {
    const params: Record<string, unknown> = {
      cwd,
      mcpServers: mcpServers ?? [],
    };
    const wireMeta: Record<string, unknown> = {};
    if (hostMeta?.role !== undefined) wireMeta.role = hostMeta.role;
    if (hostMeta?.toolAllowlist !== undefined) wireMeta.toolAllowlist = [...hostMeta.toolAllowlist];
    const hostTools: HostToolSpec[] = hostMeta?.hostTools ? [...hostMeta.hostTools] : [];
    if (includeRegisteredTools && this.tools.size > 0) {
      const names = new Set(hostTools.map((t) => t.name));
      for (const [name, entry] of this.tools) {
        if (!names.has(name)) hostTools.push(entry.spec);
      }
    }
    if (hostTools.length > 0) wireMeta.hostTools = hostTools;
    if (hostMeta?.extensions !== undefined) wireMeta.extensions = hostMeta.extensions;
    if (hostMeta?.permissionMode !== undefined) wireMeta.permissionMode = hostMeta.permissionMode;
    if (hostMeta?.toolReview !== undefined) wireMeta.toolReview = hostMeta.toolReview;
    if (hostMeta?.replay !== undefined) wireMeta.replay = hostMeta.replay;
    if (Object.keys(wireMeta).length > 0) {
      params._meta = { [HOST_META_KEY]: wireMeta };
    }
    return params;
  }

  private writeJson(payload: Record<string, unknown>): void {
    if (!this.proc || !this.proc.stdin.writable) return;
    try {
      this.proc.stdin.write(`${JSON.stringify(payload)}\n`);
    } catch {
      // ignore broken pipe on shutdown
    }
  }

  private failPending(err: Error): void {
    for (const entry of this.pending.values()) {
      if (entry.timer) clearTimeout(entry.timer);
      entry.reject(err);
    }
    this.pending.clear();
  }

  private handleResponse(msg: Record<string, unknown>): void {
    const key = String(msg.id);
    const entry = this.pending.get(key);
    if (!entry) return;
    this.pending.delete(key);
    if (entry.timer) clearTimeout(entry.timer);
    if (msg.error != null) {
      const err = msg.error as Record<string, unknown>;
      entry.reject(
        new AcpRpcError(
          Number(err.code ?? ERROR_INTERNAL),
          String(err.message ?? "unknown error"),
          err.data,
        ),
      );
    } else {
      const result = msg.result;
      entry.resolve(
        typeof result === "object" && result !== null
          ? (result as Record<string, unknown>)
          : { value: result },
      );
    }
  }

  private async handleNotification(msg: Record<string, unknown>): Promise<void> {
    const method = String(msg.method ?? "");
    const params = (msg.params ?? {}) as Record<string, unknown>;
    if (method === "session/update") {
      const sessionId = String(params.sessionId ?? "");
      const update = (params.update ?? {}) as Record<string, unknown>;
      const content = update.content as Record<string, unknown> | undefined;
      const text =
        content && content.type === "text" && typeof content.text === "string"
          ? content.text
          : undefined;
      const event: SessionUpdateEvent = {
        sessionId,
        updateType: String(update.sessionUpdate ?? ""),
        text,
        raw: update,
      };
      if (this.opts.onUpdate) {
        try {
          await this.opts.onUpdate(event);
        } catch {
          // ignore listener errors
        }
      }
      const listeners = this.sessionListeners.get(sessionId);
      if (listeners) {
        for (const fn of Array.from(listeners)) {
          try {
            await fn(event);
          } catch {
            // ignore listener errors
          }
        }
      }
    } else if (method === METHOD_HOST_TOOL_CANCEL) {
      const key = `${params.sessionId ?? ""}:${params.toolCallId ?? ""}`;
      this.inflightTools.get(key)?.abort();
      this.inflightTools.delete(key);
    } else if (method === METHOD_HOST_LLM_CANCEL) {
      await this.opts.llm?.cancel?.(String(params.streamId ?? ""));
    } else if (method === "$/cancel_request") {
      const key = String(params.id ?? "");
      this.inflightIncoming.get(key)?.abort();
      this.inflightIncoming.delete(key);
    }
  }

  private async handleIncomingRequest(reqId: unknown, msg: Record<string, unknown>): Promise<void> {
    const key = String(reqId);
    const method = String(msg.method ?? "");
    const params = (msg.params ?? {}) as Record<string, unknown>;
    const ac = new AbortController();
    this.inflightIncoming.set(key, ac);
    let toolKey: string | null = null;
    if (method === METHOD_HOST_TOOL_CALL) {
      toolKey = `${params.sessionId ?? ""}:${params.toolCallId ?? ""}`;
      this.inflightTools.set(toolKey, ac);
    }
    try {
      const result = await this.dispatchIncoming(method, params, ac.signal);
      this.writeJson({ jsonrpc: "2.0", id: reqId, result });
    } catch (err) {
      const rpcErr =
        err instanceof AcpRpcError
          ? { code: err.code, message: err.message }
          : { code: ERROR_INTERNAL, message: err instanceof Error ? err.message : String(err) };
      this.writeJson({ jsonrpc: "2.0", id: reqId, error: rpcErr });
    } finally {
      this.inflightIncoming.delete(key);
      if (toolKey) this.inflightTools.delete(toolKey);
    }
  }

  private async dispatchIncoming(
    method: string,
    params: Record<string, unknown>,
    signal: AbortSignal,
  ): Promise<unknown> {
    if (method === METHOD_HOST_TOOL_CALL) {
      const name = String(params.name ?? "");
      const entry = this.tools.get(name);
      if (!entry) return { content: `Unknown host tool: ${name}`, isError: true };
      const rawInput = params.input;
      const req: ToolCallRequest = {
        sessionId: String(params.sessionId ?? ""),
        toolCallId: String(params.toolCallId ?? ""),
        name,
        input:
          typeof rawInput === "object" && rawInput !== null
            ? (rawInput as Record<string, unknown>)
            : { value: rawInput },
        cwd: String(params.cwd ?? ""),
        signal,
      };
      try {
        const res = await entry.handler(req);
        if (typeof res === "string") return { content: res };
        if (typeof res === "object" && res !== null && ("content" in res || "isError" in res)) {
          return res;
        }
        return { content: JSON.stringify(res) };
      } catch (err) {
        return { content: err instanceof Error ? err.message : String(err), isError: true };
      }
    }

    if (method === METHOD_HOST_TOOL_REVIEW) {
      if (!this.opts.onToolReview) {
        return { decision: "deny", reason: "no tool reviewer configured" };
      }
      try {
        return await this.opts.onToolReview({
          sessionId: String(params.sessionId ?? ""),
          toolCallId: String(params.toolCallId ?? ""),
          name: String(params.name ?? ""),
          input: params.input,
          cwd: String(params.cwd ?? ""),
          readOnly: Boolean(params.readOnly),
        });
      } catch (err) {
        return {
          decision: "deny",
          reason: `tool review error: ${err instanceof Error ? err.message : String(err)}`,
        };
      }
    }

    if (method.startsWith(METHOD_STORE_PREFIX)) {
      if (!this.opts.store) {
        throw new AcpRpcError(ERROR_METHOD_NOT_FOUND, "host store not configured");
      }
      return dispatchStoreRequest(this.opts.store, method, params);
    }

    if (method === METHOD_HOST_LLM_START) {
      if (!this.opts.llm) throw new AcpRpcError(ERROR_METHOD_NOT_FOUND, "host llm not configured");
      return this.opts.llm.start(params);
    }

    if (method === METHOD_HOST_LLM_NEXT) {
      if (!this.opts.llm) throw new AcpRpcError(ERROR_METHOD_NOT_FOUND, "host llm not configured");
      return this.opts.llm.next(params as { streamId: string; waitMs?: number });
    }

    if (method === "session/request_permission") {
      if (this.opts.onPermission) return this.opts.onPermission(params);
      const options = (params.options as Array<Record<string, unknown>> | undefined) ?? [];
      const rejectOpt = options.find(
        (o) => o.kind === "reject_once" || o.kind === "reject_always",
      );
      if (rejectOpt) {
        return { outcome: { outcome: "selected", optionId: rejectOpt.optionId } };
      }
      return { outcome: { outcome: "cancelled" } };
    }

    if (method === "session/request_input") {
      if (this.opts.onInput) return this.opts.onInput(params);
      return { answers: {} };
    }

    throw new AcpRpcError(ERROR_METHOD_NOT_FOUND, `Method not found: ${method}`);
  }
}

export interface AcpWorkerManagerOptions extends Omit<AcpHostClientOptions, "onUpdate" | "onStderr"> {
  workspaceRoot?: string;
  maxWorkers?: number;
  idleTimeoutMs?: number;
  onStderr?: (tag: string, line: string) => void;
}

export interface ManagedSession {
  sessionId: string;
  workspace: string;
  hostMeta?: HostSessionMeta;
  mcpServers: Array<Record<string, unknown>>;
  client: AcpHostClient | null;
  lastActive: number;
  busy: boolean;
}

const SAFE_SEGMENT_RE = /^[A-Za-z0-9._-]{1,128}$/;

export class AcpWorkerManager {
  private readonly opts: AcpWorkerManagerOptions;
  private readonly workspaceRoot?: string;
  private readonly maxWorkers: number;
  private readonly idleTimeoutMs: number;
  private readonly tools = new Map<string, { spec: HostToolSpec; handler: ToolHandler }>();
  private readonly sessions = new Map<string, ManagedSession>();
  private activeWorkers = 0;
  private readonly waiters: Array<() => void> = [];

  constructor(opts: AcpWorkerManagerOptions = {}) {
    this.opts = opts;
    this.workspaceRoot = opts.workspaceRoot ? resolvePath(opts.workspaceRoot) : undefined;
    this.maxWorkers = Math.max(1, opts.maxWorkers ?? 32);
    this.idleTimeoutMs = opts.idleTimeoutMs ?? 300_000;
  }

  registerTool(spec: HostToolSpec, handler: ToolHandler): void {
    this.tools.set(spec.name, { spec, handler });
  }

  private async acquireSlot(): Promise<void> {
    if (this.activeWorkers < this.maxWorkers) {
      this.activeWorkers++;
      return;
    }
    await new Promise<void>((resolve) => this.waiters.push(resolve));
    this.activeWorkers++;
  }

  private releaseSlot(): void {
    this.activeWorkers = Math.max(0, this.activeWorkers - 1);
    const next = this.waiters.shift();
    if (next) next();
  }

  private async allocateWorkspace(workspace?: string, namespace?: string): Promise<string> {
    if (workspace) {
      const target = resolvePath(workspace);
      if (this.workspaceRoot) {
        const rel = relative(this.workspaceRoot, target);
        if (rel.startsWith("..") || rel === "") {
          throw new Error(`workspace ${target} escapes workspaceRoot ${this.workspaceRoot}`);
        }
      }
      await mkdir(target, { recursive: true });
      return target;
    }
    if (!this.workspaceRoot) {
      throw new Error("either workspace or workspaceRoot must be provided");
    }
    let base = this.workspaceRoot;
    if (namespace) {
      if (!SAFE_SEGMENT_RE.test(namespace)) {
        throw new Error(`unsafe workspace namespace: ${namespace}`);
      }
      base = resolvePath(base, namespace);
    }
    const target = resolvePath(base, randomUUID().replace(/-/g, ""));
    await mkdir(target, { recursive: true });
    return target;
  }

  private async spawnWorker(tag: string): Promise<AcpHostClient> {
    await this.acquireSlot();
    const client = new AcpHostClient({
      ...this.opts,
      storage: this.opts.storage ?? (this.opts.store ? "host" : undefined),
      onStderr: this.opts.onStderr ? (line) => this.opts.onStderr!(tag, line) : undefined,
    });
    for (const entry of this.tools.values()) {
      client.registerTool(entry.spec, entry.handler);
    }
    try {
      client.start();
      await client.initialize();
      return client;
    } catch (err) {
      await client.close();
      this.releaseSlot();
      throw err;
    }
  }

  private async releaseWorker(managed: ManagedSession): Promise<void> {
    const client = managed.client;
    managed.client = null;
    if (client) {
      try {
        await client.close();
      } finally {
        this.releaseSlot();
      }
    }
  }

  async createSession(
    options: {
      workspace?: string;
      namespace?: string;
      model?: string;
      hostMeta?: HostSessionMeta;
      mcpServers?: Array<Record<string, unknown>>;
      timeoutMs?: number;
    } = {},
  ): Promise<ManagedSession> {
    const workspace = await this.allocateWorkspace(options.workspace, options.namespace);
    const client = await this.spawnWorker(basename(workspace));
    try {
      const res = await client.sessionNew(workspace, {
        hostMeta: options.hostMeta,
        mcpServers: options.mcpServers,
        timeoutMs: options.timeoutMs,
      });
      const sessionId = String(res.sessionId);
      if (options.model) {
        await client.sessionSetModel(sessionId, options.model, options.timeoutMs);
      }
      const managed: ManagedSession = {
        sessionId,
        workspace,
        hostMeta: options.hostMeta,
        mcpServers: options.mcpServers ?? [],
        client,
        lastActive: Date.now(),
        busy: false,
      };
      this.sessions.set(sessionId, managed);
      return managed;
    } catch (err) {
      await client.close();
      this.releaseSlot();
      throw err;
    }
  }

  async prompt(
    sessionId: string,
    prompt: string | Array<Record<string, unknown>>,
    options: {
      onUpdate?: UpdateHandler;
      timeoutMs?: number;
      workspace?: string;
      hostMeta?: HostSessionMeta;
    } = {},
  ): Promise<PromptResult> {
    let managed = this.sessions.get(sessionId);
    if (!managed) {
      let cwd = options.workspace ? resolvePath(options.workspace) : undefined;
      if (!cwd && this.opts.store) {
        const rec = await this.opts.store.getSession(sessionId);
        if (rec) cwd = rec.workingDir;
      }
      if (!cwd) throw new Error(`unknown sessionId ${sessionId}`);
      managed = {
        sessionId,
        workspace: cwd,
        hostMeta: options.hostMeta,
        mcpServers: [],
        client: null,
        lastActive: Date.now(),
        busy: false,
      };
      this.sessions.set(sessionId, managed);
    }
    managed.busy = true;
    managed.lastActive = Date.now();
    try {
      if (!managed.client || !managed.client.isRunning) {
        await this.releaseWorker(managed);
        const client = await this.spawnWorker(sessionId);
        try {
          await client.sessionLoad(sessionId, managed.workspace, {
            hostMeta: managed.hostMeta,
            mcpServers: managed.mcpServers,
            replay: false,
          });
        } catch (err) {
          await client.close();
          this.releaseSlot();
          throw err;
        }
        managed.client = client;
      }
      const res = await managed.client.sessionPrompt(sessionId, prompt, {
        onUpdate: options.onUpdate,
        timeoutMs: options.timeoutMs,
      });
      managed.lastActive = Date.now();
      return res;
    } finally {
      managed.busy = false;
      managed.lastActive = Date.now();
    }
  }

  private async ensureWorker(managed: ManagedSession): Promise<AcpHostClient> {
    if (!managed.client || !managed.client.isRunning) {
      await this.releaseWorker(managed);
      const client = await this.spawnWorker(managed.sessionId);
      try {
        await client.sessionLoad(managed.sessionId, managed.workspace, {
          hostMeta: managed.hostMeta,
          mcpServers: managed.mcpServers,
          replay: false,
        });
      } catch (err) {
        await client.close();
        this.releaseSlot();
        throw err;
      }
      managed.client = client;
    }
    return managed.client;
  }

  async setModel(sessionId: string, modelId: string, timeoutMs = 30_000): Promise<Record<string, unknown>> {
    const managed = this.sessions.get(sessionId);
    if (!managed) throw new Error(`unknown sessionId ${sessionId}`);
    const client = await this.ensureWorker(managed);
    const res = await client.sessionSetModel(sessionId, modelId, timeoutMs);
    managed.lastActive = Date.now();
    return res;
  }

  async setMode(sessionId: string, modeId: string, timeoutMs = 30_000): Promise<Record<string, unknown>> {
    const managed = this.sessions.get(sessionId);
    if (!managed) throw new Error(`unknown sessionId ${sessionId}`);
    const client = await this.ensureWorker(managed);
    const res = await client.sessionSetMode(sessionId, modeId, timeoutMs);
    managed.lastActive = Date.now();
    return res;
  }

  async setConfigOption(
    sessionId: string,
    configId: string,
    value: string,
    timeoutMs = 30_000,
  ): Promise<Record<string, unknown>> {
    const managed = this.sessions.get(sessionId);
    if (!managed) throw new Error(`unknown sessionId ${sessionId}`);
    const client = await this.ensureWorker(managed);
    const res = await client.sessionSetConfigOption(sessionId, configId, value, timeoutMs);
    managed.lastActive = Date.now();
    return res;
  }

  async modelsList(sessionId: string, timeoutMs = 30_000): Promise<Record<string, unknown>> {
    const managed = this.sessions.get(sessionId);
    if (!managed) throw new Error(`unknown sessionId ${sessionId}`);
    const client = await this.ensureWorker(managed);
    return client.modelsList(timeoutMs);
  }

  async suspendWorker(sessionId: string): Promise<void> {
    const managed = this.sessions.get(sessionId);
    if (!managed || !managed.client) return;
    try {
      if (managed.client.isRunning) await managed.client.sessionClose(sessionId, 5000);
    } catch {
      // ignore
    }
    await this.releaseWorker(managed);
  }

  async closeSession(sessionId: string, options: { removeWorkspace?: boolean } = {}): Promise<void> {
    const managed = this.sessions.get(sessionId);
    if (!managed) return;
    this.sessions.delete(sessionId);
    if (managed.client) {
      try {
        if (managed.client.isRunning) await managed.client.sessionClose(sessionId, 5000);
      } catch {
        // ignore
      }
      await this.releaseWorker(managed);
    }
    if (options.removeWorkspace) {
      await rm(managed.workspace, { recursive: true, force: true });
    }
  }

  async reapIdle(): Promise<number> {
    const now = Date.now();
    let reaped = 0;
    for (const managed of this.sessions.values()) {
      if (!managed.busy && managed.client && now - managed.lastActive >= this.idleTimeoutMs) {
        await this.releaseWorker(managed);
        reaped++;
      }
    }
    return reaped;
  }

  async closeAll(): Promise<void> {
    for (const sid of Array.from(this.sessions.keys())) {
      await this.closeSession(sid);
    }
  }
}

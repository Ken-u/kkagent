import test from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, mkdir, writeFile, rm } from "node:fs/promises";
import { existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { AcpHostClient, AcpWorkerManager, MemoryHostStore } from "../dist/index.js";

function findBinary() {
  if (process.env.KKAGENT_BIN && existsSync(process.env.KKAGENT_BIN)) {
    return process.env.KKAGENT_BIN;
  }
  const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), "../../..");
  for (const rel of [
    "target/debug/kkagent",
    "target/debug/kkagent.exe",
    "target/release/kkagent",
    "target/release/kkagent.exe",
  ]) {
    const candidate = join(repoRoot, rel);
    if (existsSync(candidate)) return candidate;
  }
  return null;
}

async function writeHostConfig(configPath, workspaceRoot) {
  await writeFile(
    configPath,
    `default_model = "host-mock"
trusted_workspaces = [${JSON.stringify(workspaceRoot)}]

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
`,
    "utf8",
  );
}

class ScriptedHostLlm {
  constructor() {
    this.nextId = 1;
    this.streams = new Map();
  }

  start(params) {
    const streamId = `node-stream-${this.nextId++}`;
    const messages = params.messages ?? [];
    const last = messages[messages.length - 1] ?? {};
    const blocks = Array.isArray(last.content) ? last.content : [];
    const toolResults = blocks.filter((b) => b && b.type === "tool_result");
    if (toolResults.length > 0) {
      const summary = toolResults
        .map((b) => `${b.is_error ? "ERR" : "OK"}:${b.content ?? ""}`)
        .join(" | ");
      this.streams.set(streamId, [
        { type: "text_delta", text: `FINAL(${summary})` },
        {
          type: "message_end",
          usage: { inputTokens: 10, outputTokens: 5 },
          stopReason: "end_turn",
        },
      ]);
      return { streamId };
    }
    const text = blocks
      .filter((b) => b && b.type === "text")
      .map((b) => b.text)
      .join("");
    if (text.includes("HISTORY_CHECK")) {
      this.streams.set(streamId, [
        { type: "text_delta", text: `HISTORY_LEN=${messages.length}` },
        {
          type: "message_end",
          usage: { inputTokens: 10, outputTokens: 4 },
          stopReason: "end_turn",
        },
      ]);
      return { streamId };
    }
    const callId = `call-${this.nextId++}`;
    const toolName = text.includes("DENY_ME") ? "Write" : "doclib_search";
    const args = text.includes("DENY_ME")
      ? { path: "blocked.txt", content: "nope" }
      : { query: text.trim() };
    this.streams.set(streamId, [
      { type: "tool_use_start", id: callId, name: toolName },
      { type: "tool_use_input_delta", id: callId, delta: JSON.stringify(args) },
      { type: "tool_use_end", id: callId },
      {
        type: "message_end",
        usage: { inputTokens: 10, outputTokens: 8 },
        stopReason: "tool_use",
      },
    ]);
    return { streamId };
  }

  next(params) {
    const events = this.streams.get(params.streamId) ?? [];
    this.streams.delete(params.streamId);
    return { events, done: true };
  }
}

test("ACP Node SDK host tools, review, and storage e2e", async (t) => {
  const binary = findBinary();
  if (!binary) {
    t.skip("kkagent binary not built");
    return;
  }
  const tmp = await mkdtemp(join(tmpdir(), "kk-node-acp-"));
  try {
    const ws = join(tmp, "ws-1");
    await mkdir(ws, { recursive: true });
    const cfg = join(tmp, "config.toml");
    await writeHostConfig(cfg, tmp);

    const store = new MemoryHostStore();
    const llm = new ScriptedHostLlm();
    const reviewed = [];
    const client = new AcpHostClient({
      binary,
      configPath: cfg,
      storage: "host",
      env: { KKAGENT_HOME: join(tmp, "home") },
      store,
      storeEvents: true,
      llm,
      onToolReview: (req) => {
        reviewed.push(req);
        if (req.name === "Write") {
          return { decision: "deny", reason: "blocked by node host" };
        }
        return { decision: "allow" };
      },
    });
    client.registerTool(
      {
        name: "doclib_search",
        description: "Search docs",
        readOnly: true,
      },
      (req) => `node-hit:${req.input.query}@${basename(req.cwd)}`,
    );

    try {
      const init = await client.initialize();
      assert.equal(init.hostCapabilities?.protocolVersion, 1);
      assert.equal(init.hostCapabilities?.tools, true);

      const sess = await client.sessionNew(ws, {
        hostMeta: {
          role: "evaluator",
          toolReview: { mode: "all" },
          extensions: { loadProjectInstructions: false, loadHooks: false, loadPlugins: false },
        },
      });
      const sid = String(sess.sessionId);

      const cfgOpts = Object.fromEntries(
        (sess.configOptions ?? []).map((o) => [o.category, o]),
      );
      assert.equal(cfgOpts.model?.currentValue, "host-mock");
      assert.ok(cfgOpts.thought_level);
      const updated = await client.sessionSetConfigOption(sid, "model", "host-fast");
      const updatedMap = Object.fromEntries(
        (updated.configOptions ?? []).map((o) => [o.category, o]),
      );
      assert.equal(updatedMap.model?.currentValue, "host-fast");
      const thought = await client.sessionSetConfigOption(sid, "thought_level", "medium");
      const thoughtMap = Object.fromEntries(
        (thought.configOptions ?? []).map((o) => [o.category, o]),
      );
      assert.equal(thoughtMap.thought_level?.currentValue, "medium");

      const res = await client.sessionPrompt(sid, "proposal-1", { timeoutMs: 30_000 });
      assert.equal(res.stopReason, "end_turn");
      assert.match(res.text, /node-hit:proposal-1@ws-1/);

      const denied = await client.sessionPrompt(sid, "DENY_ME", { timeoutMs: 30_000 });
      assert.equal(denied.stopReason, "end_turn");
      assert.equal(existsSync(join(ws, "blocked.txt")), false);
      assert.match(denied.text, /blocked by node host/);
      assert.equal(reviewed.some((r) => r.name === "Write"), true);

      await client.sessionClose(sid);
    } finally {
      await client.close();
    }
  } finally {
    await rm(tmp, { recursive: true, force: true });
  }
});

test("ACP Node SDK WorkerManager concurrent isolation and reload", async (t) => {
  const binary = findBinary();
  if (!binary) {
    t.skip("kkagent binary not built");
    return;
  }
  const tmp = await mkdtemp(join(tmpdir(), "kk-node-mgr-"));
  try {
    const wsRoot = join(tmp, "workspaces");
    await mkdir(wsRoot, { recursive: true });
    const cfg = join(tmp, "config.toml");
    await writeHostConfig(cfg, wsRoot);

    const store = new MemoryHostStore();
    const llm = new ScriptedHostLlm();
    const mgr = new AcpWorkerManager({
      binary,
      workspaceRoot: wsRoot,
      configPath: cfg,
      env: { KKAGENT_HOME: join(tmp, "home") },
      store,
      llm,
      maxWorkers: 4,
    });
    mgr.registerTool(
      { name: "doclib_search", description: "Search docs", readOnly: true },
      (req) => `ws=${basename(dirname(req.cwd))}:${req.input.query}`,
    );

    try {
      const meta = {
        role: "evaluator",
        toolAllowlist: ["Read", "doclib_search"],
        extensions: { loadProjectInstructions: false, loadHooks: false, loadPlugins: false },
      };
      const [sA, sB] = await Promise.all([
        mgr.createSession({ namespace: "user-a", hostMeta: meta }),
        mgr.createSession({ namespace: "user-b", hostMeta: meta }),
      ]);
      assert.notEqual(sA.workspace, sB.workspace);

      const [rA, rB] = await Promise.all([
        mgr.prompt(sA.sessionId, "doc-A", { timeoutMs: 30_000 }),
        mgr.prompt(sB.sessionId, "doc-B", { timeoutMs: 30_000 }),
      ]);
      assert.match(rA.text, /ws=user-a:doc-A/);
      assert.match(rB.text, /ws=user-b:doc-B/);

      await mgr.suspendWorker(sA.sessionId);
      assert.equal(sA.client, null);
      const rA2 = await mgr.prompt(sA.sessionId, "HISTORY_CHECK", { timeoutMs: 30_000 });
      const match = rA2.text.match(/HISTORY_LEN=(\d+)/);
      assert.ok(match && Number(match[1]) >= 3, rA2.text);

      await mgr.closeSession(sA.sessionId, { removeWorkspace: true });
      assert.equal(existsSync(sA.workspace), false);
    } finally {
      await mgr.closeAll();
    }
  } finally {
    await rm(tmp, { recursive: true, force: true });
  }
});

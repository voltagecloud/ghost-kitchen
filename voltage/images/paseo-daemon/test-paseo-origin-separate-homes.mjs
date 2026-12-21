// End-to-end split-home integration test for hosted Paseo + Order Up origin binding.
// Exercises the real order-up-server binary, the real Order Up Paseo plugin
// (paseo-threads.ts), and the real scoped MCP server (tools.mjs) with:
//   - two strictly separate home directories (daemonHome vs orderUpHome),
//   - loopback PASEO_HOST and empty PASEO_HOME on the order-up sidecar,
//   - PASEO_SERVER_ID passed to both containers,
//   - a shared read-only Kubernetes-style projected origin key file
//     (ORDER_UP_ORIGIN_SECRET_FILE), never passed as a raw env var or exposed
//     to agent/MCP processes.
// Covers interactive enqueue binding, single live card, hidden background worker,
// retry + question reply, forged-proof rejection, and full persistence across a
// simulated pod restart.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { register } from "node:module";
import net from "node:net";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const ORDER_UP_SERVER_BIN = process.env.ORDER_UP_SERVER_BIN || "/usr/local/bin/order-up-server";
const ORDER_UP_PLUGIN_DIR = process.env.ORDER_UP_PLUGIN_DIR || "/opt/paseo-buzz/order-up";
const TOOLS_PATH = process.env.TOOLS_PATH || "/usr/local/lib/paseo-buzz/tools.mjs";
const NODE_MODULES_ANCHOR =
  process.env.PASEO_SERVER_PACKAGE_JSON || "/usr/local/lib/node_modules/@getpaseo/server/package.json";
const PLUGIN_NODE_MODULES_ANCHOR = process.env.ORDER_UP_PLUGIN_PACKAGE_JSON || NODE_MODULES_ANCHOR;

const loaderSource = `
import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";
const req = createRequire(${JSON.stringify(PLUGIN_NODE_MODULES_ANCHOR)});
export async function resolve(specifier, context, next) {
  try {
    return await next(specifier, context);
  } catch (error) {
    if (error?.code !== "ERR_MODULE_NOT_FOUND") throw error;
    if (/^\\.\\.?\\//.test(specifier) && !/\\.[cm]?[jt]sx?$/.test(specifier)) {
      return next(specifier + ".ts", context);
    }
    if (!specifier.startsWith(".") && !specifier.startsWith("/") && !specifier.startsWith("node:")) {
      return { url: pathToFileURL(req.resolve(specifier)).href, shortCircuit: true };
    }
    throw error;
  }
}
`;
register(`data:text/javascript,${encodeURIComponent(loaderSource)}`);

const mcpEsm =
  process.env.MCP_SDK_ESM_DIR ||
  "/usr/local/lib/node_modules/@getpaseo/server/node_modules/@modelcontextprotocol/sdk/dist/esm";
const { Client } = await import(pathToFileURL(`${mcpEsm}/client/index.js`));
const { StdioClientTransport } = await import(pathToFileURL(`${mcpEsm}/client/stdio.js`));
const {
  reconcileBoundRunSnapshot,
  registerPaseoThreads,
} = await import(pathToFileURL(join(ORDER_UP_PLUGIN_DIR, "server/paseo-threads.ts")));
const { RUN_CARD_KIND, RUN_NOTICE_KIND } = await import(
  pathToFileURL(join(ORDER_UP_PLUGIN_DIR, "shared/paseo-threads.ts"))
);
const { createThreads } = await import(
  pathToFileURL(
    existsSync(join(here, "channels/server/threads.mjs"))
      ? join(here, "channels/server/threads.mjs")
      : "/opt/paseo-buzz/channels/server/threads.mjs",
  )
);

function findFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const { port } = srv.address();
      srv.close(() => resolve(port));
    });
  });
}

async function waitForHealth(baseUrl, child, stderrBuf) {
  const deadline = Date.now() + 20_000;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) {
      throw new Error(`order-up-server exited early (${child.exitCode}):\n${stderrBuf.join("")}`);
    }
    try {
      const res = await fetch(`${baseUrl}/api/v1/health`);
      if (res.ok) return;
    } catch {
      // retry until ready
    }
    await new Promise((r) => setTimeout(r, 100));
  }
  throw new Error(`order-up-server did not become healthy:\n${stderrBuf.join("")}`);
}

async function stopProcess(child) {
  if (!child || child.exitCode !== null) return;
  child.kill("SIGTERM");
  await new Promise((resolve) => {
    const timer = setTimeout(() => {
      try { child.kill("SIGKILL"); } catch {}
      resolve();
    }, 5_000);
    child.once("exit", () => {
      clearTimeout(timer);
      resolve();
    });
  });
}

const workDir = mkdtempSync(join(tmpdir(), "order-up-split-homes-"));
const daemonHome = join(workDir, "daemon-home");
const daemonPaseoHome = join(daemonHome, ".paseo");
const orderUpHome = join(workDir, "order-up-home");
const orderUpState = join(orderUpHome, ".local", "state", "order-up");
const orderUpDbPath = join(orderUpState, "runs.sqlite3");
const secretDir = join(workDir, "secret-order-up-origin");
const secretDataDir = join(secretDir, "..data");
const secretLink = join(secretDir, "origin.key");
const mockBinDir = join(workDir, "mock-bin");
const paseoCallsLog = join(workDir, "paseo-calls.log");
const sendLog = join(workDir, "paseo-send.log");

const SERVER_ID = "srv_staging_split_home_01";
const OWNER = "tee8z";
const BUZZ_KEY = "a".repeat(64);
const BUZZ_OWNER = "c".repeat(64);
const ORIGIN_SECRET = "9f".repeat(32);
const LIVE_PARENT_ID = "11111111-1111-4111-8111-111111111111";
const BG_WORKER_ID = "22222222-2222-4222-8222-222222222222";
const RUN_WORKER_ID = "33333333-3333-4333-8333-333333333333";
const WORKSPACE_ID = "wks_interactive_split_01";

mkdirSync(daemonPaseoHome, { recursive: true });
mkdirSync(orderUpState, { recursive: true });
mkdirSync(secretDataDir, { recursive: true });
mkdirSync(mockBinDir, { recursive: true });

// Kubernetes Secret projection layout (relative ..data/origin.key symlink, mode 0440).
writeFileSync(join(secretDataDir, "origin.key"), `${ORIGIN_SECRET}\n`, { mode: 0o440 });
symlinkSync("..data/origin.key", secretLink);

// Daemon home receives server-id, while order-up-home intentionally has neither
// server-id nor .order-up-origin.key.
writeFileSync(join(daemonPaseoHome, "server-id"), `${SERVER_ID}\n`, { mode: 0o600 });

const projectsPath = join(workDir, "projects.toml");
writeFileSync(
  projectsPath,
  `version = 2

[targets.demo]
name = "Demo"
project = "DEMO"
repository = "acme/demo"
branch = "main"
deployment = "Split-home integration test."
`,
);

const configPath = join(workDir, "config.json");
writeFileSync(
  configPath,
  JSON.stringify({
    state: orderUpState,
    runtime: "remote",
    owner: OWNER,
    host_alias: "voltage",
    projects_file: projectsPath,
    remote_paseo_cwd: join(orderUpHome, "assistant"),
    github_write_enabled: false,
    remote_ci_require_checks: false,
  }),
);

// Mock paseo CLI enforcing loopback --host selection and empty PASEO_HOME.
const mockPaseoPath = join(mockBinDir, "paseo");
writeFileSync(
  mockPaseoPath,
  `#!/bin/sh
set -eu
if [ -n "\${PASEO_HOME:-}" ]; then
  echo "expected empty PASEO_HOME on order-up sidecar, got: \$PASEO_HOME" >&2
  exit 2
fi
host_arg=""
cmd=""
sub=""
arg3=""
all_args=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --host) host_arg="$2"; shift 2 ;;
    --home) echo "unexpected --home selector on order-up sidecar" >&2; exit 2 ;;
    --json) shift ;;
    *)
      if [ -z "$cmd" ]; then cmd="$1"
      elif [ -z "$sub" ]; then sub="$1"
      elif [ -z "$arg3" ]; then arg3="$1"
      fi
      all_args="$all_args $1"
      shift
      ;;
  esac
done
printf '%s|%s\\n' "$host_arg" "$all_args" >> ${JSON.stringify(paseoCallsLog)}
if [ "$host_arg" != "127.0.0.1:6767" ]; then
  echo "expected loopback --host 127.0.0.1:6767, got: $host_arg" >&2
  exit 2
fi
if [ "$cmd" = "agent" ] && [ "$sub" = "inspect" ]; then
  if [ "$arg3" = "${LIVE_PARENT_ID}" ]; then
    printf '{"Id":"%s","Status":"idle","Provider":"codex","Model":"gpt-5","Cwd":"/tmp/repo","Archived":false,"PendingPermissions":[]}\\n' "$arg3"
    exit 0
  elif [ "$arg3" = "${BG_WORKER_ID}" ]; then
    printf '{"Id":"%s","Status":"running","Provider":"codex","Model":"gpt-5","Cwd":"/tmp/repo","Archived":false,"PendingPermissions":[]}\\n' "$arg3"
    exit 0
  fi
  echo "agent not found" >&2
  exit 1
elif [ "$cmd" = "agent" ] && [ "$sub" = "ls" ]; then
  printf '[{"id":"${LIVE_PARENT_ID}","background":false,"workspaceId":"${WORKSPACE_ID}","labels":{}},{"id":"${BG_WORKER_ID}","background":true,"workspaceId":"wks_bg_worker","labels":{"order-up.run":"worker-run"}}]\\n'
  exit 0
elif [ "$cmd" = "send" ]; then
  printf '%s\\n' "$all_args" >> ${JSON.stringify(sendLog)}
  printf '{"ok":true}\\n'
  exit 0
elif [ "$cmd" = "providers" ]; then
  printf '[]\\n'
  exit 0
fi
echo "unexpected mock-paseo args: $all_args" >&2
exit 1
`,
);
chmodSync(mockPaseoPath, 0o755);

async function startOrderUpSidecar() {
  const port = await findFreePort();
  const baseUrl = `http://127.0.0.1:${port}`;
  const stderrBuf = [];
  const child = spawn(
    ORDER_UP_SERVER_BIN,
    [
      "--read-write",
      "--controller",
      "--runtime",
      "remote",
      "--config",
      configPath,
      "--db",
      orderUpDbPath,
      "--listen",
      `127.0.0.1:${port}`,
      "--paseo-url",
      "http://127.0.0.1:6767",
    ],
    {
      env: {
        PATH: `${mockBinDir}:${process.env.PATH || "/usr/local/bin:/usr/bin:/bin"}`,
        HOME: orderUpHome,
        PASEO_HOST: "127.0.0.1:6767",
        PASEO_HOME: "",
        PASEO_SERVER_ID: SERVER_ID,
        PASEO_PASSWORD: "split-home-test-password-1234",
        BUZZ_PASEO_OWNER: OWNER,
        ORDER_UP_RUNTIME: "remote",
        ORDER_UP_ORIGIN_SECRET_FILE: secretLink,
      },
      stdio: ["ignore", "pipe", "pipe"],
    },
  );
  child.stderr.on("data", (chunk) => stderrBuf.push(chunk.toString("utf8")));
  child.stdout.on("data", (chunk) => stderrBuf.push(chunk.toString("utf8")));
  await waitForHealth(baseUrl, child, stderrBuf);
  return { child, baseUrl, stderrBuf };
}

function startPluginInstance(baseUrl) {
  const hooks = new Map();
  const fakeServer = {
    handle() {},
    addHook(name, fn) {
      hooks.set(name, fn);
      return () => hooks.delete(name);
    },
  };
  const cleanup = registerPaseoThreads(fakeServer, {
    HOME: daemonHome,
    PASEO_HOME: daemonPaseoHome,
    PASEO_SERVER_ID: SERVER_ID,
    ORDER_UP_SERVER_API: baseUrl,
    ORDER_UP_ORIGIN_SECRET_FILE: secretLink,
    ORDER_UP_PASEO_AGENT_TOOLS: "0",
  });
  return { hooks, cleanup };
}

async function openSignedInteractiveEnv(hooks, timelineAppends, conversation = LIVE_PARENT_ID) {
  const openHook = hooks.get("agent.open.before");
  assert.equal(typeof openHook, "function");
  const fakePaseo = {
    hosts: {
      async list() {
        return { self: { serverId: SERVER_ID } };
      },
    },
    agents: {
      ref(agentId) {
        return {
          async refresh() {
            if (agentId !== LIVE_PARENT_ID) return null;
            return { agent: { id: LIVE_PARENT_ID, archivedAt: null } };
          },
          timeline: {
            async append(item) {
              if (!timelineAppends.some((existing) => existing.agentId === agentId && existing.item.id === item.id)) {
                timelineAppends.push({ agentId, item });
              }
            },
          },
        };
      },
    },
  };

  // Interactive session: must sign context+proof and strip raw secret vars.
  const opened = await openHook(
    {
      request: {
        purpose: "interactive",
        agentId: conversation,
        workspaceId: WORKSPACE_ID,
        env: {
          ORDER_UP_ORIGIN_SECRET: "must-be-stripped",
          ORDER_UP_ORIGIN_SECRET_FILE: secretLink,
        },
      },
    },
    { paseo: fakePaseo },
  );
  assert.equal(opened.env.ORDER_UP_ORIGIN_SECRET, undefined, "ORDER_UP_ORIGIN_SECRET leaked to agent env");
  assert.equal(opened.env.ORDER_UP_ORIGIN_SECRET_FILE, undefined, "ORDER_UP_ORIGIN_SECRET_FILE leaked to agent env");
  assert.equal(opened.env.PASEO_SERVER_ID, SERVER_ID);
  assert.ok(opened.env.ORDER_UP_ORIGIN_CONTEXT, "plugin skipped origin signing");
  assert.match(opened.env.ORDER_UP_ORIGIN_PROOF, /^[0-9a-f]{64}$/);
  assert.notEqual(opened.env.ORDER_UP_ORIGIN_PROOF, ORIGIN_SECRET);

  // Managed background worker: must strip raw secret vars and inject no proof.
  const workerOpened = await openHook(
    {
      request: {
        purpose: "interactive",
        background: true,
        agentId: BG_WORKER_ID,
        labels: { "order-up.run": "worker-run" },
        env: {
          ORDER_UP_ORIGIN_SECRET: "must-be-stripped-worker",
          ORDER_UP_ORIGIN_SECRET_FILE: secretLink,
        },
      },
    },
    { paseo: fakePaseo },
  );
  assert.equal(workerOpened.env.ORDER_UP_ORIGIN_SECRET, undefined);
  assert.equal(workerOpened.env.ORDER_UP_ORIGIN_SECRET_FILE, undefined);
  assert.equal(workerOpened.env.ORDER_UP_ORIGIN_CONTEXT, undefined);
  assert.equal(workerOpened.env.ORDER_UP_ORIGIN_PROOF, undefined);
  return { ...opened.env, PASEO_AGENT_ID: conversation };
}

async function withToolsClient(baseUrl, signedEnv, fn) {
  const client = new Client({ name: "split-home-origin-test", version: "1" });
  const env = {
    PATH: process.env.PATH || "/usr/local/bin:/usr/bin:/bin",
    HOME: daemonHome,
    BUZZ_PRIVATE_KEY: BUZZ_KEY,
    BUZZ_PASEO_OWNER: BUZZ_OWNER,
    ORDER_UP_SERVER_API: baseUrl,
    PASEO_AGENT_ID: signedEnv.PASEO_AGENT_ID,
    PASEO_WORKSPACE_ID: WORKSPACE_ID,
    PASEO_SERVER_ID: signedEnv.PASEO_SERVER_ID,
    ORDER_UP_ORIGIN_CONTEXT: signedEnv.ORDER_UP_ORIGIN_CONTEXT,
    ORDER_UP_ORIGIN_PROOF: signedEnv.ORDER_UP_ORIGIN_PROOF,
  };
  assert.equal(env.ORDER_UP_ORIGIN_SECRET, undefined);
  assert.equal(env.ORDER_UP_ORIGIN_SECRET_FILE, undefined);
  const transport = new StdioClientTransport({
    command: process.execPath,
    args: [TOOLS_PATH],
    env,
  });
  try {
    await client.connect(transport);
    await fn(client);
  } finally {
    await client.close();
  }
}

function callTool(client, name, operation, args = [], text) {
  return client.callTool({
    name,
    arguments: { operation, arguments: args, ...(text === undefined ? {} : { text }) },
  });
}

async function fetchBoundRuns(baseUrl) {
  const res = await fetch(
    `${baseUrl}/api/v1/paseo/threads/runs?conversation_agent_id=${encodeURIComponent(LIVE_PARENT_ID)}`,
    { headers: { "X-Order-Up-Local": "1" } },
  );
  assert.equal(res.status, 200);
  return (await res.json()).runs;
}

async function ackRun(baseUrl, runId, body) {
  const res = await fetch(`${baseUrl}/api/v1/paseo/threads/runs/${encodeURIComponent(runId)}/ack`, {
    method: "POST",
    headers: { "Content-Type": "application/json", "X-Order-Up-Local": "1" },
    body: JSON.stringify(body),
  });
  assert.equal(res.status, 200);
}

function enableExecutionHold() {
  // Hold controller dispatch so event-driven Notify wakeups on enqueue_run / retry_run
  // do not race this test's synthetic run_questions fixtures against the mock paseo CLI.
  const db = new DatabaseSync(orderUpDbPath);
  try {
    db.exec("PRAGMA busy_timeout = 5000;");
    db.prepare(`INSERT OR REPLACE INTO settings (key, value) VALUES ('execution_hold', ?)`).run(
      JSON.stringify({ enabled: true, reason: "split-home origin contract test" }),
    );
  } finally {
    db.close();
  }
}

function seedPendingQuestion(runId, questionId, attempt, promptText) {
  const db = new DatabaseSync(orderUpDbPath);
  try {
    db.exec("PRAGMA busy_timeout = 5000;");
    const now = "2026-12-17T20:00:00Z";
    db.prepare(
      `INSERT INTO run_questions (question_id, run_id, attempt, worker_agent_id, prompt, status, created, updated)
       VALUES (?, ?, ?, ?, ?, 'pending', ?, ?)`,
    ).run(questionId, runId, attempt, RUN_WORKER_ID, promptText, now, now);
    db.prepare(`UPDATE runs SET stage = 'needs_you', attempt = ?, updated = ? WHERE id = ?`).run(
      attempt,
      now,
      runId,
    );
  } finally {
    db.close();
  }
}

async function verifyForgedProofRejected(baseUrl, signedEnv) {
  const forgedProof = "0".repeat(64);
  const res = await fetch(`${baseUrl}/api/v1/runs`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      "X-Order-Up-Local": "1",
      "X-Order-Up-Origin-Context": signedEnv.ORDER_UP_ORIGIN_CONTEXT,
      "X-Order-Up-Origin-Proof": forgedProof,
      "X-Order-Up-Submission-Id": "sub-forged-proof-01",
    },
    body: JSON.stringify({
      target_id: "demo",
      title: "Forged proof must fail",
      instructions: "Reject mismatched HMAC proof.",
    }),
  });
  assert.equal(res.status, 403, `expected 403 for forged proof, got ${res.status}: ${await res.text()}`);
}

let sidecar = null;
let plugin = null;
try {
  // === Phase 1: Pre-restart (separate daemonHome & orderUpHome) ===
  sidecar = await startOrderUpSidecar();
  enableExecutionHold();
  plugin = startPluginInstance(sidecar.baseUrl);

  // Controller must read PASEO_SERVER_ID and never generate a local origin key in order-up-home.
  const kitchenRes = await fetch(`${sidecar.baseUrl}/api/v1/kitchen`, { headers: { "X-Order-Up-Local": "1" } });
  assert.equal(kitchenRes.status, 200);
  const kitchen = await kitchenRes.json();
  assert.equal(kitchen.owner, OWNER);
  assert.equal(kitchen.paseo_server_id, SERVER_ID);
  assert.equal(
    existsSync(join(orderUpHome, ".paseo", ".order-up-origin.key")),
    false,
    "order-up sidecar must not auto-create an unshared .order-up-origin.key when ORDER_UP_ORIGIN_SECRET_FILE is set",
  );
  assert.equal(
    existsSync(join(daemonPaseoHome, ".order-up-origin.key")),
    false,
    "daemon home must not require a local .order-up-origin.key",
  );

  const timelineAppends = [];
  const signedEnv1 = await openSignedInteractiveEnv(plugin.hooks, timelineAppends);
  const seenEvents = new Map();
  const makeReconcileAdapter = (baseUrl) => ({
    async inspectParent() {
      return { exists: true, archived: false };
    },
    async appendTimeline(agentId, item) {
      if (!timelineAppends.some((existing) => existing.agentId === agentId && existing.item.id === item.id)) {
        timelineAppends.push({ agentId, item });
      }
    },
    async ack(runId, body) {
      await ackRun(baseUrl, runId, body);
    },
  });

  let run1Id = "";
  await withToolsClient(sidecar.baseUrl, signedEnv1, async (client) => {
    const enq = await callTool(
      client,
      "order_up_write",
      "enqueue_run",
      [],
      JSON.stringify({
        target_id: "demo",
        title: "Verify split-home origin binding",
        instructions: "Confirm exact thread binding across separate container homes.",
        submission_id: "sub-split-home-01",
      }),
    );
    assert.equal(enq.isError, undefined, `enqueue_run failed: ${JSON.stringify(enq)}`);
    assert.ok(!enq.content[0].text.includes(signedEnv1.ORDER_UP_ORIGIN_PROOF), "proof leaked in tool output");
    assert.ok(!enq.content[0].text.includes(ORIGIN_SECRET), "raw origin secret leaked in tool output");
    const parsed = JSON.parse(enq.content[0].text);
    run1Id = parsed.run_id;
    assert.ok(run1Id);

    // Exact conversation binding verified via loopback sidecar.
    const runs = await fetchBoundRuns(sidecar.baseUrl);
    assert.equal(runs.length, 1);
    assert.equal(runs[0].run_id, run1Id);
    assert.equal(runs[0].binding.owner, OWNER);
    assert.equal(runs[0].binding.paseo_server_id, SERVER_ID);
    assert.equal(runs[0].binding.conversation_agent_id, LIVE_PARENT_ID);
    assert.equal(runs[0].binding.workspace_id, WORKSPACE_ID);

    // One live card appended in-thread, zero duplicate cards on replay.
    await reconcileBoundRunSnapshot(runs[0], SERVER_ID, makeReconcileAdapter(sidecar.baseUrl), seenEvents);
    assert.equal(timelineAppends.filter((a) => a.item.kind === RUN_CARD_KIND).length, 1);
    assert.equal(timelineAppends[0].agentId, LIVE_PARENT_ID);

    // Background worker is hidden from visible thread lists (zero visible worker copy).
    const workerChannel = "44444444-4444-4444-8444-444444444444";
    const workerRoot = "d".repeat(64);
    let imports = 0;
    const threads = createThreads({
      owner: BUZZ_OWNER,
      exec: async (cmd, args) => {
        if (cmd === "paseo" && args[0] === "import") {
          imports += 1;
          return { code: 0, stdout: JSON.stringify({ id: "unexpected-foreground-copy" }), stderr: "" };
        }
        if (cmd === "buzz" && args[0] === "paseo" && args[1] === "workspace") {
          return {
            code: 0,
            stdout: JSON.stringify([{ channel: workerChannel, directory: "assistant" }]),
            stderr: "",
          };
        }
        if (cmd === "buzz" && args.includes("messages")) {
          return {
            code: 0,
            stdout: JSON.stringify([
              {
                id: workerRoot,
                kind: 9,
                pubkey: BUZZ_OWNER,
                created_at: 1,
                content: "Execute task",
                tags: [["h", workerChannel]],
              },
            ]),
            stderr: "",
          };
        }
        return { code: 0, stdout: "[]", stderr: "" };
      },
      home: daemonHome,
    });
    const fakeThreadPaseo = {
      agents: {
        async list(opts) {
          assert.equal(opts?.filter?.includeBackground, true);
          return {
            entries: [
              {
                agent: {
                  id: BG_WORKER_ID,
                  provider: "buzz-codex",
                  cwd: join(daemonHome, "assistant"),
                  archivedAt: null,
                  background: true,
                  labels: { "order-up.run": run1Id },
                  metadata: {},
                  persistence: { provider: "buzz-codex", sessionId: workerRoot },
                },
              },
            ],
            pageInfo: { hasMore: false },
          };
        },
      },
    };
    const importRes = await threads.importNew({ channel: workerChannel, root: workerRoot }, fakeThreadPaseo);
    assert.deepEqual(importRes, { agentId: BG_WORKER_ID, imported: false, background: true });
    assert.equal(imports, 0, "background worker must not be imported into foreground");
    await assert.rejects(
      threads.open({ channel: workerChannel, root: workerRoot, worker: true }, fakeThreadPaseo),
      /background Order Up worker/,
    );
    assert.equal(imports, 0, "open must not create a visible foreground copy of an Order Up worker");

    // Retry + answer a pending question in the bound thread.
    seedPendingQuestion(run1Id, "q-pre-restart-1", 1, "Use fail-closed file reading?");
    const retryRes = await callTool(client, "order_up_write", "retry_run", [run1Id]);
    assert.equal(retryRes.isError, undefined, `retry_run failed: ${JSON.stringify(retryRes)}`);

    seedPendingQuestion(run1Id, "q-pre-restart-2", 2, "Keep separate PVCs?");
    const pending = await callTool(client, "order_up_read", "pending_questions");
    assert.equal(pending.isError, undefined);
    const { questions } = JSON.parse(pending.content[0].text);
    assert.deepEqual(questions.map(q => [q.run_id, q.question_id, q.attempt, q.prompt]),
      [[run1Id, "q-pre-restart-2", 2, "Keep separate PVCs?"]]);
    const stale = await callTool(client, "order_up_write", "reply_question", [run1Id],
      JSON.stringify({ question_id: "q-pre-restart-1", attempt: 1, answer: "Yes" }));
    assert.equal(stale.isError, true);
    const replyRes = await callTool(
      client,
      "order_up_write",
      "reply_question",
      [run1Id],
      JSON.stringify({ question_id: "q-pre-restart-2", attempt: 2, answer: "Yes, keep separate PVCs." }),
    );
    assert.equal(replyRes.isError, undefined, `reply_question failed: ${JSON.stringify(replyRes)}`);
    const replyParsed = JSON.parse(replyRes.content[0].text);
    assert.equal(replyParsed.release_approval, false);
    assert.equal(replyParsed.run_id, run1Id);
    assert.equal(replyParsed.question_id, "q-pre-restart-2");
    assert.equal(replyParsed.attempt, 2);
    const replay = await callTool(client, "order_up_write", "reply_question", [run1Id],
      JSON.stringify({ question_id: "q-pre-restart-2", attempt: 2, answer: "Yes, keep separate PVCs." }));
    assert.equal(replay.isError, true);
    const sends = readFileSync(sendLog, "utf8");
    assert.ok(sends.includes(RUN_WORKER_ID), "reply did not route to run worker via paseo send");
    assert.equal(sends.split("Yes, keep separate PVCs.").length - 1, 1);
    assert.match(sends, /Do not treat this reply as merge or production release approval/);
  });

  await verifyForgedProofRejected(sidecar.baseUrl, signedEnv1);
  assert.ok(readFileSync(paseoCallsLog, "utf8").includes("127.0.0.1:6767|"), "sidecar did not use loopback PASEO_HOST");

  // === Phase 2: Simulated Pod Restart (same two volumes + shared secret + PASEO_SERVER_ID) ===
  plugin.cleanup();
  plugin = null;
  await stopProcess(sidecar.child);
  sidecar = null;

  sidecar = await startOrderUpSidecar();
  plugin = startPluginInstance(sidecar.baseUrl);

  // Persisted run & card survive restart; re-reconciling must not append a second card for run1.
  const runsAfterRestart = await fetchBoundRuns(sidecar.baseUrl);
  assert.equal(runsAfterRestart.length, 1);
  assert.equal(runsAfterRestart[0].run_id, run1Id);
  assert.equal(runsAfterRestart[0].binding.card_message_id, `order-up-run-card:${run1Id}`);
  const cardsBefore = timelineAppends.filter((a) => a.item.kind === RUN_CARD_KIND).length;
  let postRestartDuplicateCards = 0;
  await reconcileBoundRunSnapshot(
    runsAfterRestart[0],
    SERVER_ID,
    {
      async inspectParent() {
        return { exists: true, archived: false };
      },
      async appendTimeline(_agentId, item) {
        if (item.kind === RUN_CARD_KIND) postRestartDuplicateCards += 1;
      },
      async ack(runId, body) {
        await ackRun(sidecar.baseUrl, runId, body);
      },
    },
    new Map(),
  );
  assert.equal(
    postRestartDuplicateCards,
    0,
    "pod restart created a duplicate card for existing bound run",
  );

  // Post-restart enqueue, retry, question reply, and forged-proof rejection all succeed.
  const signedEnv2 = await openSignedInteractiveEnv(plugin.hooks, timelineAppends);
  await withToolsClient(sidecar.baseUrl, signedEnv2, async (client) => {
    const enq2 = await callTool(
      client,
      "order_up_write",
      "enqueue_run",
      [],
      JSON.stringify({
        target_id: "demo",
        title: "Post-restart split-home run",
        instructions: "Verify signing and binding after pod restart.",
        submission_id: "sub-split-home-02",
      }),
    );
    assert.equal(enq2.isError, undefined, `post-restart enqueue_run failed: ${JSON.stringify(enq2)}`);
    const run2Id = JSON.parse(enq2.content[0].text).run_id;
    assert.ok(run2Id && run2Id !== run1Id);

    const allRuns = await fetchBoundRuns(sidecar.baseUrl);
    const run2 = allRuns.find((r) => r.run_id === run2Id);
    assert.ok(run2, "post-restart run missing from bound snapshots");
    assert.equal(run2.binding.conversation_agent_id, LIVE_PARENT_ID);
    assert.equal(run2.binding.paseo_server_id, SERVER_ID);

    await reconcileBoundRunSnapshot(run2, SERVER_ID, makeReconcileAdapter(sidecar.baseUrl), new Map());
    assert.equal(
      timelineAppends.filter((a) => a.item.kind === RUN_CARD_KIND).length,
      cardsBefore + 1,
      "expected exactly one live card for post-restart run",
    );

    seedPendingQuestion(run2Id, "q-post-restart-1", 1, "Confirm post-restart reply?");
    const other = await openSignedInteractiveEnv(plugin.hooks, timelineAppends, "44444444-4444-4444-8444-444444444444");
    await withToolsClient(sidecar.baseUrl, other, async otherClient => {
      const lookup = await callTool(otherClient, "order_up_read", "pending_questions");
      assert.deepEqual(JSON.parse(lookup.content[0].text).questions, []);
      const wrongThread = await callTool(otherClient, "order_up_write", "reply_question", [run2Id],
        JSON.stringify({ question_id: "q-post-restart-1", attempt: 1, answer: "Wrong conversation" }));
      assert.equal(wrongThread.isError, true);
    });

    seedPendingQuestion(run1Id, "q-follow-up", 2, "Choose a test case?");
    const choices = await callTool(client, "order_up_read", "pending_questions");
    const { questions, guidance } = JSON.parse(choices.content[0].text);
    assert.match(guidance, /Ask which task/);
    assert.deepEqual(questions.map(q => q.run_id).sort(), [run1Id, run2Id].sort());
    const reply2 = await callTool(
      client,
      "order_up_write",
      "reply_question",
      [run2Id],
      JSON.stringify({ question_id: "q-post-restart-1", attempt: 1, answer: "Confirmed after restart." }),
    );
    assert.equal(reply2.isError, undefined, `post-restart reply_question failed: ${JSON.stringify(reply2)}`);
    const remaining = await callTool(client, "order_up_read", "pending_questions");
    assert.deepEqual(JSON.parse(remaining.content[0].text).questions.map(q => q.question_id), ["q-follow-up"]);
  });

  await verifyForgedProofRejected(sidecar.baseUrl, signedEnv2);
  assert.equal(existsSync(join(orderUpHome, ".paseo", ".order-up-origin.key")), false);
  assert.equal(RUN_NOTICE_KIND, "order-up-run-notice");

  console.log(
    "PASS: split-home Paseo + Order Up origin binding verified across separate volumes, loopback PASEO_HOST, secret isolation, retry/reply, forged-proof rejection, and pod restart",
  );
} finally {
  try { plugin?.cleanup(); } catch {}
  await stopProcess(sidecar?.child);
  rmSync(workDir, { recursive: true, force: true });
}

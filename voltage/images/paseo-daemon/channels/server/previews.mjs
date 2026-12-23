import { execFile } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import { promisify } from "node:util";

const exec = promisify(execFile);
const positive = n => Number.isSafeInteger(n) && n > 0;
const uuid = /^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/i;
const unavailable = () => new Error("Preview unavailable. Keep the original question in chat.");
const hash = /^[a-f0-9]{64}$/;
const validItem = id => typeof id === "string" && /^[A-Za-z0-9_-]{1,96}$/.test(id);

function artifact(ref) {
  const [scheme, kind, expiry, ...files] = typeof ref === "string" ? ref.split(":") : [];
  if (scheme !== "buzz-v1" || !/^[0-9]{10}$/.test(expiry) ||
      Number(expiry) * 1000 <= Date.now() || !files.every(file => hash.test(file)) ||
      !(kind === "pair" && files.length === 2 || kind === "report" && files.length === 1)) throw unavailable();
  return { kind, files, expires: Number(expiry) * 1000 };
}

async function request(env, path, signal, body, extra = {}) {
  const base = new URL(env.ORDER_UP_SERVER_API);
  if (base.protocol !== "http:" || !["127.0.0.1", "localhost", "[::1]"].includes(base.hostname) ||
      base.username || base.password || base.search || base.hash || base.pathname !== "/") throw unavailable();
  const headers = { "X-Order-Up-Local": "1", Accept: "application/json", ...extra };
  if (env.ORDER_UP_API_TOKEN?.trim()) headers["X-Order-Up-Token"] = env.ORDER_UP_API_TOKEN.trim();
  if (body) headers["Content-Type"] = "application/json";
  const response = await fetch(base.origin + "/api/v1/" + path, {
    method: body ? "POST" : "GET", headers, body: JSON.stringify(body), redirect: "error", signal,
  });
  if (!response.ok) {
    await response.body?.cancel();
    throw unavailable();
  }
  const chunks = [];
  let bytes = 0;
  for await (const chunk of response.body) {
    bytes += chunk.length;
    if (bytes > 512 * 1024) throw unavailable();
    chunks.push(chunk);
  }
  return JSON.parse(Buffer.concat(chunks).toString());
}

async function snapshot(env, origin, key, signal) {
  const { run_id, attempt, item_id, revision } = key;
  if (!uuid.test(run_id) || !positive(attempt) || !validItem(item_id) || !positive(revision) ||
      !origin.owner || !origin.server_id || !uuid.test(origin.agent_id)) throw unavailable();
  const run = await request(env, "paseo/threads/runs/" + run_id + "?after_seq=" + Number.MAX_SAFE_INTEGER, signal);
  const b = run?.binding;
  if (!Array.isArray(run?.shares) || run.run_id !== run_id || b?.run_id !== run_id || run.attempt !== attempt ||
      b.parent_unavailable !== false || run.superseded_by !== undefined ||
      b.owner !== origin.owner || b.paseo_server_id !== origin.server_id ||
      b.conversation_agent_id !== origin.agent_id) throw unavailable();
  return run.shares.find(s => s.item_id === item_id);
}

function checkShare(s, origin, key) {
  if (!s || s.run_id !== key.run_id || s.attempt !== key.attempt || s.item_id !== key.item_id ||
      s.revision !== key.revision || s.recipient !== origin.owner || s.conversation_agent_id !== origin.agent_id ||
      !uuid.test(s.author_agent_id) || !s.summary || !s.question) throw unavailable();
  // Optional text questions have no evidence. A present reference must
  // always pass validation, even when the caller is only submitting feedback.
  if (s.artifact_ref !== undefined) return artifact(s.artifact_ref);
  return null;
}

// The hosted composer carries feedback. No notification, independent answer
// store or second message is emitted. Only the controller can commit a change.
export async function writePreview(env, origin, operation, run_id, input, signal) {
  const publish = operation === "share_result";
  const fields = publish ? ["summary", "question", "artifact_ref", "author_agent_id"] : ["answer"];
  const { item_id, revision, attempt } = input;
  if (Object.keys(input).some(k => !["item_id", "revision", "attempt", ...fields].includes(k))) throw unavailable();
  const key = { run_id, item_id, revision, attempt };
  const current = await snapshot(env, origin, key, signal);
  const body = { ...input, recipient: origin.owner };
  if (publish) {
    artifact(input.artifact_ref);
    if (typeof input.question !== "string" || !input.question.trim() ||
        typeof input.summary !== "string" || !input.summary.trim()) throw unavailable();
    body.author_agent_id ??= origin.agent_id;
    if (!uuid.test(body.author_agent_id)) throw unavailable();
  } else {
    checkShare(current, origin, key);
    if (typeof input.answer !== "string" || !input.answer.trim() || input.answer.length > 1600) throw unavailable();
    body.conversation_agent_id = origin.agent_id;
  }
  const result = await request(env, "runs/" + run_id + (publish ? "/shares" : "/reply"), signal, body, {
    "X-Order-Up-Origin-Context": env.ORDER_UP_ORIGIN_CONTEXT,
    "X-Order-Up-Origin-Proof": env.ORDER_UP_ORIGIN_PROOF,
    "X-Order-Up-Submission-Id": randomUUID(),
  });
  checkShare(result, origin, key);
  if (!publish) {
    if (result.artifact_ref !== current.artifact_ref || result.answer !== input.answer.trim()) throw unavailable();
    return "Feedback recorded.";
  }
  if (result.artifact_ref !== body.artifact_ref || result.author_agent_id !== body.author_agent_id) throw unavailable();
  return result.summary + "\n" + result.question + "\n[preview " + [run_id, attempt, item_id, revision].join(" ") + "]";
}

async function media(env, digest, kind, signal) {
  // Use the configured relay and existing Blossom GET authorization only.
  const childEnv = Object.fromEntries(["PATH", "HOME", "BUZZ_RELAY_URL", "BUZZ_PRIVATE_KEY", "BUZZ_AUTH_TAG", "BUZZ_PASEO_OWNER"]
    .filter(k => env[k]).map(k => [k, env[k]]));
  const limit = kind === "pair" ? 256 * 1024 : 32 * 1024;
  const { stdout } = await exec("buzz", ["media", "get", digest], {
    env: childEnv, signal, timeout: 8000, maxBuffer: limit, encoding: "buffer",
  });
  if (!stdout.length || createHash("sha256").update(stdout).digest("hex") !== digest) throw unavailable();
  if (kind === "report") {
    const text = new TextDecoder("utf-8", { fatal: true }).decode(stdout);
    if (/[\x00-\x08\x0b\x0c\x0e-\x1f]/.test(text)) throw unavailable();
    return text;
  }
  if (stdout.length < 45 || stdout.subarray(0, 16).toString("hex") !== "89504e470d0a1a0a0000000d49484452" ||
      ![16, 20].every(i => stdout.readUInt32BE(i) > 0 && stdout.readUInt32BE(i) <= 2048)) throw unavailable();
  return "data:image/png;base64," + stdout.toString("base64");
}

let active = 0;
export async function readPreview(key, env = process.env) {
  if (active >= 4) throw unavailable();
  active++;
  try {
    const signal = AbortSignal.timeout(15000);
    const kitchen = await request(env, "kitchen", signal);
    const origin = { owner: kitchen.owner, server_id: kitchen.paseo_server_id, agent_id: key.agentId };
    const share = await snapshot(env, origin, key, signal);
    const evidence = checkShare(share, origin, key);
    if (!evidence) throw unavailable();
    const { kind, files, expires } = evidence;
    const content = [];
    for (const digest of files) content.push(await media(env, digest, kind, signal));
    // A newer revision (including a withdrawal) may have landed during GET.
    const latest = await snapshot(env, origin, key, signal);
    checkShare(latest, origin, key);
    if (latest.artifact_ref !== share.artifact_ref) throw unavailable();
    return { kind, content, expires, author: latest.author_agent_id, caption: latest.summary,
      question: latest.question, answered: Boolean(latest.answer) };
  } catch {
    // Never surface CLI stderr, request details or credentials to the client.
    throw unavailable();
  } finally {
    active--;
  }
}

// Pure validation and CLI invocation builders for Ghost Kitchen routing-layer
// swarm operations exposed to the Paseo Personal Assistant (docs/swarm-routing.md).

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const HEX64 = /^[0-9a-f]{64}$/;
const ROSTER = /^[a-z0-9][a-z0-9_-]{0,31}$/;
const NOTIFY_MODES = new Set(["all", "each", "none"]);

export const SWARM_READ_OPS = ["swarm_status", "swarm_list"];
export const SWARM_WRITE_OPS = ["swarm_create", "swarm_add", "swarm_cancel"];

function validateWorkers(workers) {
  if (!Array.isArray(workers) || workers.length < 1 || workers.length > 16) {
    throw new Error("workers must be a non-empty array of at most 16 entries");
  }
  const seenRosters = new Set();
  const out = [];
  for (const w of workers) {
    if (!w || typeof w !== "object" || Array.isArray(w)) {
      throw new Error("each worker must be an object");
    }
    const keys = Object.keys(w);
    if (keys.some((k) => !["persona", "roster_name", "brief"].includes(k))) {
      throw new Error("worker supports only persona, optional roster_name, and brief");
    }
    if (typeof w.persona !== "string" || !w.persona.trim() || w.persona.length > 128) {
      throw new Error("worker persona must be a non-empty name or pubkey");
    }
    if (typeof w.brief !== "string" || !w.brief.trim() || Buffer.byteLength(w.brief) > 8192) {
      throw new Error("worker brief must be 1..=8192 bytes");
    }
    const clean = { persona: w.persona.trim(), brief: w.brief.trim() };
    if (w.roster_name !== undefined) {
      if (typeof w.roster_name !== "string" || !ROSTER.test(w.roster_name)) {
        throw new Error("worker roster_name must match ^[a-z0-9][a-z0-9_-]{0,31}$");
      }
      if (seenRosters.has(w.roster_name)) {
        throw new Error(`duplicate roster_name ${w.roster_name}`);
      }
      seenRosters.add(w.roster_name);
      clean.roster_name = w.roster_name;
    }
    out.push(clean);
  }
  return out;
}

function parseJsonObject(text, op) {
  if (typeof text !== "string" || !text.trim()) {
    throw new Error(`${op} requires a JSON object in text`);
  }
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch {
    throw new Error(`${op} text must be valid JSON`);
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new Error(`${op} text must be a JSON object`);
  }
  return parsed;
}

/**
 * Build `[command, args, stdin]` for a `buzz_read` or `buzz_write` swarm op.
 * Throws on any invalid argument or manifest field.
 */
export function buildSwarmInvocation(operation, args = [], text, owner) {
  if (!HEX64.test(owner ?? "")) {
    throw new Error("swarm operations require an enrolled owner");
  }
  if (operation === "swarm_create") {
    if (args.length) throw new Error("swarm_create takes no arguments; pass manifest JSON in text");
    const manifest = parseJsonObject(text, operation);
    const allowed = new Set([
      "swarm_id", "channel_id", "parent_thread_root", "title",
      "max_concurrency", "notify_mode", "worker_inactivity_seconds", "workers",
    ]);
    if (Object.keys(manifest).some((k) => !allowed.has(k))) {
      throw new Error("swarm_create manifest contains unsupported fields");
    }
    if (manifest.swarm_id !== undefined && (typeof manifest.swarm_id !== "string" || !UUID.test(manifest.swarm_id))) {
      throw new Error("swarm_id must be a canonical lowercase UUID");
    }
    if (typeof manifest.channel_id !== "string" || !UUID.test(manifest.channel_id)) {
      throw new Error("channel_id must be a canonical lowercase UUID");
    }
    if (manifest.parent_thread_root !== undefined && (typeof manifest.parent_thread_root !== "string" || !HEX64.test(manifest.parent_thread_root))) {
      throw new Error("parent_thread_root must be a 64-character lowercase hex event ID");
    }
    if (typeof manifest.title !== "string" || !manifest.title.trim() || Buffer.byteLength(manifest.title.trim()) > 160) {
      throw new Error("title must be 1..=160 UTF-8 bytes");
    }
    if (manifest.max_concurrency !== undefined && (!Number.isInteger(manifest.max_concurrency) || manifest.max_concurrency < 1 || manifest.max_concurrency > 16)) {
      throw new Error("max_concurrency must be an integer 1..=16");
    }
    if (manifest.notify_mode !== undefined && (typeof manifest.notify_mode !== "string" || !NOTIFY_MODES.has(manifest.notify_mode))) {
      throw new Error("notify_mode must be all, each, or none");
    }
    if (manifest.worker_inactivity_seconds !== undefined && (!Number.isInteger(manifest.worker_inactivity_seconds) || manifest.worker_inactivity_seconds < 120 || manifest.worker_inactivity_seconds > 3600)) {
      throw new Error("worker_inactivity_seconds must be an integer 120..=3600");
    }
    const clean = {
      ...(manifest.swarm_id !== undefined ? { swarm_id: manifest.swarm_id } : {}),
      channel_id: manifest.channel_id,
      ...(manifest.parent_thread_root !== undefined ? { parent_thread_root: manifest.parent_thread_root } : {}),
      title: manifest.title.trim(),
      ...(manifest.max_concurrency !== undefined ? { max_concurrency: manifest.max_concurrency } : {}),
      ...(manifest.notify_mode !== undefined ? { notify_mode: manifest.notify_mode } : {}),
      ...(manifest.worker_inactivity_seconds !== undefined ? { worker_inactivity_seconds: manifest.worker_inactivity_seconds } : {}),
      workers: validateWorkers(manifest.workers),
    };
    return ["/usr/local/bin/buzz", ["swarm", "run", "--owner", owner, "--manifest", "-"], JSON.stringify(clean)];
  }

  if (operation === "swarm_add") {
    if (args.length) throw new Error("swarm_add takes no arguments; pass manifest JSON in text");
    const manifest = parseJsonObject(text, operation);
    if (Object.keys(manifest).some((k) => !["swarm_id", "workers"].includes(k))) {
      throw new Error("swarm_add supports only swarm_id and workers");
    }
    if (typeof manifest.swarm_id !== "string" || !UUID.test(manifest.swarm_id)) {
      throw new Error("swarm_id must be a canonical lowercase UUID");
    }
    const clean = {
      swarm_id: manifest.swarm_id,
      workers: validateWorkers(manifest.workers),
    };
    return ["/usr/local/bin/buzz", ["swarm", "add", "--owner", owner, "--manifest", "-"], JSON.stringify(clean)];
  }

  if (text !== undefined) {
    throw new Error(`${operation} does not accept inline text`);
  }

  if (operation === "swarm_status") {
    if (args.length !== 2 || args[0] !== "--swarm-id" || !UUID.test(args[1])) {
      throw new Error("swarm_status requires [--swarm-id, <uuid>]");
    }
    return ["/usr/local/bin/buzz", ["swarm", "status", "--swarm-id", args[1]], undefined];
  }

  if (operation === "swarm_list") {
    const cliArgs = ["swarm", "list"];
    const seen = new Set();
    for (let i = 0; i < args.length; i++) {
      const flag = args[i];
      if (seen.has(flag)) throw new Error(`duplicate flag ${flag}`);
      seen.add(flag);
      if (flag === "--active") {
        cliArgs.push("--active");
      } else if (flag === "--channel") {
        const val = args[++i];
        if (!val || !UUID.test(val)) throw new Error("invalid --channel UUID");
        cliArgs.push("--channel", val);
      } else if (flag === "--parent") {
        const val = args[++i];
        if (!val || !HEX64.test(val)) throw new Error("invalid --parent event ID");
        cliArgs.push("--parent", val);
      } else if (flag === "--cursor") {
        const val = args[++i];
        if (!val || !/^[0-9]+:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(val)) {
          throw new Error("invalid --cursor");
        }
        cliArgs.push("--cursor", val);
      } else if (flag === "--limit") {
        const val = args[++i];
        const n = Number(val);
        if (!val || !/^[0-9]+$/.test(val) || !Number.isInteger(n) || n < 1 || n > 50) {
          throw new Error("invalid --limit (expected 1..50)");
        }
        cliArgs.push("--limit", String(n));
      } else {
        throw new Error(`unsupported swarm_list argument ${flag}`);
      }
    }
    return ["/usr/local/bin/buzz", cliArgs, undefined];
  }

  if (operation === "swarm_cancel") {
    let swarmId;
    let worker;
    for (let i = 0; i < args.length; i += 2) {
      const flag = args[i];
      const val = args[i + 1];
      if (flag === "--swarm-id" && !swarmId && val && UUID.test(val)) {
        swarmId = val;
      } else if (flag === "--worker" && !worker && val && ROSTER.test(val)) {
        worker = val;
      } else {
        throw new Error("swarm_cancel requires --swarm-id <uuid> and optional --worker <roster>");
      }
    }
    if (!swarmId) throw new Error("swarm_cancel requires --swarm-id <uuid>");
    return [
      "/usr/local/bin/buzz",
      ["swarm", "cancel", "--swarm-id", swarmId, ...(worker ? ["--worker", worker] : [])],
      undefined,
    ];
  }

  throw new Error(`unsupported swarm operation ${operation}`);
}

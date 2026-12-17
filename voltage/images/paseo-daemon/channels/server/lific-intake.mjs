import { createHash, randomUUID } from "node:crypto";
import { homedir } from "node:os";
import { link, mkdir, open, readFile, unlink } from "node:fs/promises";
import path from "node:path";
import { run } from "./activity.mjs";

const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const hex = /^[0-9a-f]{64}$/;
const projectCode = /^[A-Z][A-Z0-9]{0,4}$/;
const workId = /^[A-Z][A-Z0-9]{0,4}-(?:PLAN-)?[1-9][0-9]{0,15}$/;
class MissingReference extends Error {}
const actions = ["create-issue", "create-plan", "link", "bind-handoff", "sync"];
const evidence = { decision: "Decision", progress: "Progress", pr: "PR evidence" };
const MAX_AGE = 12 * 60 * 60;
const positive = (value) => Number.isSafeInteger(value) && value > 0;

export function intakeConfig(env = process.env) {
  if (env.BUZZ_LIFIC_INTAKE !== "1" || env.BUZZ_LIFIC_FIXTURE !== "1" || env.KUBERNETES_SERVICE_HOST) return null;
  try {
    const url = new URL(env.BUZZ_LIFIC_URL);
    const loopback = ["127.0.0.1", "[::1]", "localhost"].includes(url.hostname);
    const project = Number(env.BUZZ_LIFIC_PROJECT_ID);
    if (!loopback || !["http:", "https:"].includes(url.protocol) ||
        url.username || url.password || url.pathname !== "/" || url.search || url.hash ||
        !uuid.test(env.BUZZ_LIFIC_CHANNEL ?? "") || !positive(project) ||
        !hex.test(env.BUZZ_PASEO_OWNER ?? "") || env.BUZZ_LIFIC_KEY_FILE !== "/etc/paseo-buzz/credentials/lific/key") return null;
    const repository = env.BUZZ_LIFIC_REPOSITORY;
    const branch = env.BUZZ_LIFIC_BRANCH;
    const pinned = /^[a-zA-Z0-9_-]+\/[a-zA-Z0-9_.-]+$/.test(repository ?? "") &&
      /^[a-zA-Z0-9][a-zA-Z0-9_./-]{0,128}$/.test(branch ?? "") && !branch.includes("..");
    return { ...(pinned ? { repository, branch } : {}), origin: url.origin, channel: env.BUZZ_LIFIC_CHANNEL, project,
      keyFile: env.BUZZ_LIFIC_KEY_FILE, owner: env.BUZZ_PASEO_OWNER };
  } catch {
    return null;
  }
}

// Separate enrollment for the trusted personal host. Never fall back to a
// fixture when a hosted configuration is malformed.
export function hostedConfig(env = process.env, uid = process.geteuid?.()) {
  if (uid !== 65532) return null;
  if (env.BUZZ_LIFIC_HOSTED !== "1" || env.BUZZ_LIFIC_FIXTURE || env.BUZZ_LIFIC_INTAKE ||
      env.BUZZ_LIFIC_REPOSITORY !== "voltagecloud/ghost-kitchen" || env.BUZZ_LIFIC_BRANCH !== "main" ||
      !uuid.test(env.BUZZ_LIFIC_CHANNEL ?? "") || !hex.test(env.BUZZ_PASEO_OWNER ?? "") ||
      !/^[A-Za-z0-9_-]{1,64}$/.test(env.BUZZ_LIFIC_CONTROLLER_OWNER ?? "") ||
      env.BUZZ_LIFIC_KEY_FILE !== "/var/run/ghost-kitchen-lific/key") return null;
  try {
    const url = new URL(env.BUZZ_LIFIC_URL);
    const project = Number(env.BUZZ_LIFIC_PROJECT_ID);
    if (!positive(project) || String(project) !== env.BUZZ_LIFIC_PROJECT_ID ||
        url.protocol !== "https:" || env.BUZZ_LIFIC_URL !== url.origin ||
        !url.hostname.endsWith(".svc.cluster.local")) return null;
    return { hosted: true, origin: url.origin, project, keyFile: env.BUZZ_LIFIC_KEY_FILE,
      owner: env.BUZZ_PASEO_OWNER, channel: env.BUZZ_LIFIC_CHANNEL,
      controllerOwner: env.BUZZ_LIFIC_CONTROLLER_OWNER, repository: env.BUZZ_LIFIC_REPOSITORY, branch: "main" };
  } catch { return null; }
}

export function hostedReader(env = process.env, fetcher = fetch) {
  const token = env.ORDER_UP_API_TOKEN?.trim();
  if (env.ORDER_UP_SERVER_API !== "http://127.0.0.1:8741" || !token || !/^[!-~]{32,4096}$/.test(token)) return null;
  return async (handoff, signal, root) => {
    if (!hex.test(root ?? "") || !hex.test(handoff ?? "")) throw new Error("Invalid status request.");
    const response = await fetcher("http://127.0.0.1:8741/api/v1/rpc", {
      method: "POST", redirect: "error", signal,
      headers: { "Content-Type": "application/json", "X-Order-Up-Local": "1", "X-Order-Up-Token": token },
      body: JSON.stringify({ action: "lific_status", handoff, root }),
    });
    if (!response.ok) {
      await response.body?.cancel().catch(() => {});
      throw new Error("Order Up status unavailable.");
    }
    return responseJson(response);
  };
}

async function readKey(file) {
  let handle;
  try {
    handle = await open(file, "r");
    if (!(await handle.stat()).isFile()) throw new Error();
    const buffer = Buffer.alloc(4097);
    const { bytesRead } = await handle.read(buffer);
    const token = buffer.subarray(0, bytesRead).toString("utf8").trim();
    if (!token || bytesRead > 4096 || !/^[!-~]+$/.test(token)) throw new Error();
    return token;
  } catch {
    throw new Error("Lific pilot credentials are unavailable.");
  } finally {
    await handle?.close();
  }
}

async function responseJson(response) {
  const reader = response.body?.getReader();
  if (!reader) throw new Error("Invalid Lific response.");
  let size = 0;
  const parts = [];
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      size += value.length;
      if (size > 2 * 1024 * 1024) throw new Error();
      parts.push(Buffer.from(value));
    }
    return JSON.parse(Buffer.concat(parts).toString("utf8"));
  } catch {
    await reader.cancel().catch(() => {});
    throw new Error("Invalid or oversized Lific response.");
  }
}

const clean = (value, max) => typeof value === "string" && value.trim() &&
  Buffer.byteLength(value) <= max && !value.includes("\0");
function validPr(value) {
  return typeof value === "string" && value.length <= 512 &&
    /^https:\/\/github\.com\/[a-zA-Z0-9_.-]+\/[a-zA-Z0-9_.-]+\/pull\/[1-9][0-9]{0,15}$/.test(value);
}

function validate(input, now) {
  const { action, root, request, title, ref, text, category, pr, handoff } = input;
  const [verb, seconds, nonce, extra] = typeof request === "string" ? request.split("/") : [];
  const at = Number(seconds);
  if (!actions.includes(action) || !hex.test(root ?? "") || verb !== action || extra !== undefined ||
      !/^[0-9]{10}$/.test(seconds ?? "") || !uuid.test(nonce ?? "") || nonce === "00000000-0000-0000-0000-000000000000" || at > now + 60 || now - at > MAX_AGE) {
    throw new Error("Invalid or expired intake request.");
  }
  if (action.startsWith("create-") && !clean(title, 240)) throw new Error("Enter a title of up to 240 bytes.");
  if (!action.startsWith("create-") && !workId.test(ref ?? "")) throw new Error("Enter a Lific issue or plan ID.");
  if (action !== "bind-handoff" && !clean(text, 4000)) throw new Error("Enter criteria or a summary of up to 4,000 bytes.");
  if (action === "sync" && ref.includes("-PLAN-")) throw new Error("Enter an issue ID for updates.");
  if (action === "bind-handoff" && !hex.test(handoff ?? "")) throw new Error("Enter the signed handoff event ID.");
  if (action === "sync" && (!Object.hasOwn(evidence, category) || (category === "pr" && !validPr(pr)))) {
    throw new Error("Select a decision, progress, or PR evidence. PR evidence requires a GitHub pull request URL.");
  }
  return { at, nonce };
}

// Commit to one destination and payload across retries and daemon restarts.
// Keep only a digest on the private persistent home, never the issue text.
export async function reserveWrite(directory, id, identity) {
  const digest = createHash("sha256").update(JSON.stringify(identity)).digest("hex");
  const first = await mkdir(directory, { recursive: true, mode: 0o700 });
  if (first) {
    for (let current = directory; ; current = path.dirname(current)) {
      const parent = await open(path.dirname(current), "r");
      try { await parent.sync(); } finally { await parent.close(); }
      if (current === first || current === path.dirname(current)) break;
    }
  }
  const file = path.join(directory, id);
  const pending = path.join(directory, ".pending-" + randomUUID());
  const handle = await open(pending, "wx", 0o600);
  try {
    try {
      await handle.writeFile(digest);
      await handle.sync();
    } finally {
      await handle.close();
    }
    try {
      await link(pending, file);
    } catch (error) {
      if (error.code !== "EEXIST" || await readFile(file, "utf8") !== digest) {
        throw new Error("This request changed or its destination is unavailable. Check the original item.");
      }
    }
    const parent = await open(directory, "r");
    try { await parent.sync(); } finally { await parent.close(); }
  } finally {
    await unlink(pending);
  }
}

const approvals = new WeakSet();
export async function approvedIntake(server, intake, config, input, signal) {
  if (approvals.has(server)) throw new Error("Finish the open confirmation first.");
  approvals.add(server);
  try {
    return await confirmTask(server, intake, config, input, signal);
  } finally {
    approvals.delete(server);
  }
}

async function confirmTask(server, intake, config, input, signal) {
  const limits = { channel: 36, root: 64, action: 16, request: 80, title: 240, ref: 64, text: 4000, category: 8, pr: 512 };
  if (!input || Object.entries(input).some(([name, value]) =>
      !Object.hasOwn(limits, name) || typeof value !== "string" || Buffer.byteLength(value) > limits[name])) {
    throw new Error("Invalid task fields.");
  }
  if (input.channel !== config.channel || !hex.test(input.root ?? "")) throw new Error("Task unavailable.");
  const fields = { draft: [], "create-issue": ["title", "text"], "create-plan": ["title", "text"],
    link: ["ref", "text"], sync: ["ref", "text", "category", ...(input.category === "pr" ? ["pr"] : [])] };
  if (!Object.hasOwn(fields, input.action)) throw new Error("Task unavailable.");
  const allowed = ["channel", "root", "action", ...fields[input.action]];
  if (input.action !== "draft") allowed.push("request");
  if (Object.keys(input).some((key) => !allowed.includes(key))) throw new Error("Invalid task fields.");
  if (input.action === "draft") return intake.draft(input, signal);
  const actions = { "create-issue": "Save to backlog", "create-plan": "Create plan", link: "Link existing work", sync: "Post update" };
  if (!Object.hasOwn(actions, input.action) || input.channel !== config.channel) throw new Error("Task unavailable.");
  const stop = AbortSignal.any([AbortSignal.timeout(90_000), ...[signal].filter(Boolean)]);
  const task = { ...input, request: input.request ?? `${input.action}/${Math.floor(Date.now() / 1000)}/${randomUUID()}` };
  intake.validate(task);
  const destination = await intake.preview(task, stop);
  if (!destination.enabled || (task.action.startsWith("create-") && !destination.canCreate)) throw new Error("Task unavailable.");
  const preview = [actions[task.action], destination.project, config.repository, config.branch,
    task.title, task.ref, destination.url, task.category, task.text, task.pr].filter(Boolean).join("\n");
  const response = await server.elicitInput({
    message: `${preview}\n\nShare with ${config.origin} and [this Buzz thread](buzz://message?channel=${config.channel}&id=${task.root})? This will not queue an agent.`,
    requestedSchema: { type: "object", properties: { share: { type: "boolean", title: "Share this exact request" } }, required: ["share"] },
  }, { signal: stop });
  if (response.action !== "accept" || response.content?.share !== true || stop.aborted) {
    throw new Error("Sharing was not approved.");
  }
  try {
    return await intake.confirmed(task, destination, stop);
  } catch (error) {
    throw new Error(`${error.message} Retry unchanged with request ${task.request}.`);
  }
}

export function createLificIntake({ config, signal, readRun, fetcher = fetch, key = readKey,
  journal = path.join(homedir(), ".paseo", "lific-receipts"),
  cli = (args, input, stop) => run("buzz", args, 30_000, stop, input),
  now = () => Math.floor(Date.now() / 1000) }) {
  let active = 0;
  // bounded creates a fresh signal for every invocation. Share one credential
  // snapshot across parallel reads, the write and its receipt check.
  const credentials = new WeakMap();

  async function relay(root, stop, extra = [], content) {
    const result = await cli(["--format", "json", "paseo", "intake", "--owner", config.owner,
      "--channel", config.channel, "--root", root, ...extra], content, stop);
    if (result.code === 0) {
      try { return JSON.parse(result.stdout); } catch { /* Fail closed below. */ }
    }
    throw new Error("Buzz could not verify pilot thread access or evidence.");
  }

  async function lific(endpoint, stop, body, idempotency, root) {
    if (!credentials.has(stop)) credentials.set(stop, key(config.keyFile));
    const token = await credentials.get(stop);
    if (body !== undefined && (await relay(root, stop))?.allowed !== true) {
      throw new Error("Buzz could not verify pilot thread access.");
    }
    let response;
    try {
      response = await fetcher(config.origin + endpoint, {
        method: body === undefined ? "GET" : "POST",
        headers: { Authorization: `Bearer ${token}`, Accept: "application/json",
          ...(body === undefined ? {} : { "Content-Type": "application/json", "Idempotency-Key": idempotency }) },
        body: body === undefined ? undefined : JSON.stringify(body),
        redirect: "error", signal: AbortSignal.any([stop, AbortSignal.timeout(10_000)]),
      });
    } catch {
      throw new Error("Lific could not confirm the request. Retry the same request.");
    }
    if (!response.ok) {
      void response.body?.cancel().catch(() => {});
      if (response.status === 404 && body === undefined && /^\/api\/(issues|plans)\/resolve\//.test(endpoint)) {
        throw new MissingReference("Check the linked task.");
      }
      throw new Error(`Lific request failed (HTTP ${response.status}).`);
    }
    return responseJson(response);
  }

  async function access(input, stop) {
    if (!config || input.channel !== config.channel) return { enabled: false, project: null, canCreate: false };
    if (!hex.test(input.root ?? "") || (await relay(input.root, stop))?.allowed !== true) {
      throw new Error("Buzz could not verify pilot thread access.");
    }
    const reads = await Promise.allSettled([
      lific("/api/instance", stop),
      lific(`/api/projects/${config.project}`, stop),
      lific(`/api/projects/${config.project}/my-role`, stop),
    ]);
    const [info, project, role] = reads.map((result) => {
      if (result.status === "rejected") throw result.reason;
      return result.value;
    });
    if ((config.hosted && project?.identifier !== "BUZZ") || !Array.isArray(info?.capabilities) || !info.capabilities.includes("idempotency-key") ||
        info.web_auto_login !== false || project?.id !== config.project || project.is_public !== false ||
        !projectCode.test(project.identifier ?? "") || role?.is_admin !== false ||
        !["viewer", "maintainer", "lead"].includes(role.role)) {
      throw new Error("Lific pilot requires a private project, a scoped role, and authenticated idempotent writes.");
    }
    return { enabled: true, ...(config.repository ? { repository: config.repository, branch: config.branch } : {}), project: project.identifier, canCreate: ["maintainer", "lead"].includes(role.role) };
  }

  // Read only on explicit request. Thread content supplies suggestions and
  // never chooses a repository, branch, authority or executable operation.
  async function draft(input, stop) {
    const permission = await access(input, stop);
    if (!permission.enabled) throw new Error("Thread unavailable.");
    const response = await cli(["--format", "json", "messages", "thread", "--channel", config.channel,
      "--event", input.root], undefined, stop);
    if (response.code !== 0 || response.stdout.length > 2_000_000) throw new Error("Cannot read this thread.");
    let rows;
    try { rows = JSON.parse(response.stdout); } catch { throw new Error("Cannot read this thread."); }
    const eligible = (row) => row?.kind === 9 && typeof row.content === "string" && Array.isArray(row.tags) &&
      row.tags.some((tag) => tag[0] === "h" && tag[1] === config.channel) &&
      !row.tags.some((tag) => tag[0] === "auth" || tag[0] === "expiration") &&
      !row.content.trimStart().startsWith("{");
    const root = Array.isArray(rows) && rows.find((row) => row.id === input.root && eligible(row));
    if (!root) throw new Error("Open the original task thread to draft.");
    const replies = rows.filter((row) => eligible(row) && row.id !== root.id &&
      row.tags.some((tag) => tag[0] === "e" && tag[1] === input.root && ["root","reply"].includes(tag[3])));
    const messages = [root, ...replies.slice(-20)].map((row) => row.content.trim().slice(0, 4000));
    const pattern = new RegExp("\\b" + permission.project + "-(?:PLAN-)?[1-9][0-9]{0,15}\\b", "g");
    const refs = [...new Set(messages.flatMap((text) => text.match(pattern) ?? []))].slice(0, 5);
    const [first, ...lines] = messages[0].split(/\r?\n/);
    const matches = [];
    for (const ref of refs) {
      const plan = ref.includes("-PLAN-");
      const collection = plan ? "plans" : "issues";
      const item = checked(await lific(`/api/${collection}/resolve/${ref}`, stop), permission.project, plan);
      if (item.identifier !== ref) throw new Error("Existing task changed.");
      matches.push({ ref, status: ["todo", "backlog", "active", "done", "cancelled"].includes(item.status) ? item.status : "linked" });
    }
    const criteria = [...lines, ...messages.slice(1).flatMap((v) => v.split(/\r?\n/))]
      .filter((line) => /^(?:[-*] |acceptance|verify|test |when |ensure |after |must |should )/i.test(line.trim()));
    if (!(await relay(input.root, stop))?.allowed) throw new Error("Thread unavailable.");
    return { title: first.slice(0, 150), text: criteria.join("\n").slice(0, 1500), refs, matches,
      repository: permission.repository, branch: permission.branch, project: permission.project };
  }

  function checked(row, project, plan) {
    const pattern = plan ? "PLAN-" : "";
    const suffix = typeof row?.identifier === "string" ? row.identifier.slice(project.length + 1) : "";
    if (!positive(row?.id) || row.project_id !== config.project || typeof row.identifier !== "string" ||
        !row.identifier.startsWith(`${project}-${pattern}`) || !new RegExp(`^${pattern}[1-9][0-9]{0,15}$`).test(suffix)) {
      throw new Error("Lific item does not belong to the pilot project.");
    }
    return row;
  }

  async function preview(input, stop) {
    const permission = await access(input, stop);
    if (!permission.enabled || !input.ref) return permission;
    const plan = input.ref.includes("-PLAN-");
    if (plan && input.action !== "link") throw new Error("Choose an issue for progress.");
    const collection = plan ? "plans" : "issues";
    const item = checked(await lific(`/api/${collection}/resolve/${input.ref}`, stop), permission.project, plan);
    if (item.identifier !== input.ref || (plan && !positive(item.issue_id))) throw new Error("Check the linked task.");
    return { ...permission, id: item.id, anchor: item.issue_id,
      url: `${config.origin}/#/${permission.project}/${collection}/${plan ? item.id : item.identifier}` };
  }

  async function requireLink(issue, linkLine, stop) {
    const linked = (value) => typeof value === "string" && value.split(/\r?\n/).includes(linkLine);
    if (!linked(issue.description)) {
      let found = false;
      for (let offset = 0; offset < 2000;) {
        const comments = await lific(`/api/issues/${issue.id}/comments?limit=100&order=desc&offset=${offset}`, stop);
        if (!Array.isArray(comments) || !comments.length) break;
        if (comments.some((comment) => linked(comment?.content))) { found = true; break; }
        offset += comments.length;
      }
      if (!found) {
        throw new Error("Link this issue to the thread before adding evidence.");
      }
    }
  }

  async function apply(input, allowHandoff, stop, delivery, confirmed) {
    const { action, root } = input;
    if (config?.hosted) throw new Error("Hosted tracker writes unavailable.");
    if (!allowHandoff && action === "bind-handoff") throw new Error("Binding needs verified Order Up delivery.");
    const { at, nonce } = validate(input, now());
    const permission = await access(input, stop);
    if (!permission.enabled || (action.startsWith("create-") && !permission.canCreate)) {
      throw new Error("This pilot action is unavailable for your Buzz and Lific roles.");
    }
    const { project } = permission;
    if (confirmed && confirmed.project !== project) throw new Error("Project changed. Review again.");
    const account = await lific("/api/auth/me", stop);
    if (!positive(account?.id)) throw new Error("Cannot confirm the Lific identity.");
    const backlink = `buzz://message?channel=${config.channel}&id=${root}`;
    const linkLine = `Buzz thread: ${backlink}`;
    const criteria = `## Acceptance criteria\n\n${input.text?.trim() ?? ""}\n\n${linkLine}`;
    const idempotency = createHash("sha256").update(JSON.stringify(input.request)).digest("hex");
    const post = async (endpoint, body) => {
      if (delivery && !await delivery.current(stop)) throw new Error("Order Up authorization expired.");
      await delivery?.reserveUpdate?.();
      await reserveWrite(journal, idempotency, [
        config.owner, config.channel, root, config.origin, config.project, account.id, endpoint, body,
      ]);
      return lific(endpoint, stop, body, `buzz-paseo-${idempotency}`, root);
    };
    const plan = action === "create-plan" || (action === "link" && input.ref.startsWith(`${project}-PLAN-`));
    const collection = plan ? "plans" : "issues";
    let item;
    if (action.startsWith("create-")) {
      const created = checked(await post(`/api/${collection}`, {
        project_id: config.project, title: input.title.trim(),
        ...(plan ? { steps: [{ title: "Acceptance criteria", description: criteria }] }
          : { description: criteria, status: "backlog" }),
      }), project, plan);
      // An idempotent replay returns the original response even after a move or deletion.
      item = checked(await lific(`/api/${collection}/${created.id}`, stop), project, plan);
      if (item.id !== created.id || item.identifier !== created.identifier) throw new Error("The created Lific item changed.");
    } else {
      item = checked(await lific(`/api/${collection}/resolve/${input.ref}`, stop), project, plan);
    }
    if (confirmed && !action.startsWith("create-") && (confirmed.id !== item.id || confirmed.anchor !== item.issue_id)) {
      throw new Error("The destination changed. Review again.");
    }
    const url = `${config.origin}/#/${project}/${collection}/${plan ? item.id : item.identifier}`;
    let detail = "";
    if (!action.startsWith("create-")) {
      if (item.identifier !== input.ref) throw new Error("Lific returned a different item.");
      if (plan && !positive(item.issue_id)) throw new Error("Anchor the plan to an issue in this project before linking it.");
      const issue = plan
        ? checked(await lific(`/api/issues/${item.issue_id}`, stop), project, false)
        : item;
      if (delivery && issue.id !== delivery.issue) {
        throw new Error("Linked issue changed.");
      }
      if (action !== "link") {
        await requireLink(issue, linkLine, stop);
      }
      if (action === "bind-handoff") {
        const proof = await relay(root, stop, ["--handoff", input.handoff]);
        if (!positive(issue.seq) || proof?.reference !== `${config.origin} ${config.project} ${issue.id} ${issue.seq}`) {
          throw new Error("The signed handoff names a different Lific issue.");
        }
        detail = `Verified Order Up handoff: ${input.handoff}`;
      } else if (action === "sync") {
        detail = `${evidence[input.category]}\n\n${input.text.trim()}${input.category === "pr" ? `\n\n${input.pr}` : ""}`;
      }
      // Binding is a signed relay receipt. A tracker comment here would
      // immediately advance the issue sequence and invalidate the approval.
      if (action !== "bind-handoff") {
        const endpoint = `/api/issues/${issue.id}/comments`;
        const body = {
          content: action === "link" ? `${plan ? `Lific plan: ${url}\n\n` : ""}${criteria}` : `${detail}\n\n${linkLine}`,
        };
        // Store a digest only after Lific confirms the comment. A lost relay
        // reply can then be retried even after the comment advances issue.seq.
        const marker = idempotency + ".confirmed";
        const binding = delivery && [config.owner, config.channel, root, config.origin,
          config.project, account.id, endpoint, body, delivery.seq, delivery.repository,
          delivery.branch, input.ref, delivery.handoff ?? null];
        let committed = false;
        if (delivery) {
          try {
            const saved = await readFile(path.join(journal, marker), "utf8");
            if (saved !== createHash("sha256").update(JSON.stringify(binding)).digest("hex")) {
              throw new Error("Delivery changed after confirmation.");
            }
            committed = true;
          } catch (error) {
            if (error.code !== "ENOENT") throw error;
          }
          if (!committed && issue.seq !== delivery.seq) throw new Error("Linked issue changed.");
        }
        if (!committed) {
          const comment = await post(endpoint, body);
          if (!positive(comment?.id) || comment.issue_id !== issue.id) throw new Error("Lific did not confirm the issue comment.");
          if (delivery) await reserveWrite(journal, marker, binding);
        }
      } else if (delivery && issue.seq !== delivery.seq) {
        throw new Error("Linked issue changed.");
      }
    }
    const label = action === "link" ? "Linked" : action.startsWith("create-") ? "Created" : "Recorded on";
    const status = !plan && ["backlog","todo","active","done","cancelled"].includes(item.status) ? item.status : undefined;
    const receipt = `[${item.identifier}](${url}) · ${action === "create-issue" ? "backlog · Not queued" : label}${detail ? `\n\n${detail}` : ""}`;
    // Recheck both permissions before mirroring a committed Lific operation.
    try {
      if (!(await access(input, stop)).enabled) throw new Error();
      if (delivery && !await delivery.current(stop)) throw new Error("Order Up authorization expired.");
      const result = await relay(root, stop, ["--receipt", String(at), "--nonce", nonce], receipt);
      if (!hex.test(result?.event_id ?? "")) throw new Error();
      return { id: item.id, project, identifier: item.identifier, url, ...(status ? { status } : {}), eventId: result.event_id };
    } catch {
      if (action === "bind-handoff") throw new Error("Buzz did not confirm the binding. Retry the same request.");
      throw new Error("Lific saved the update. Buzz did not confirm the receipt. Retry the same request.");
    }
  }

  // Only a trusted local host adapter can supply current(). Never register
  // this callback as a client RPC or accept an event body from a chat tool.
  async function onDelivery(delivery, stop) {
    if (!config?.repository || delivery.repository !== config.repository || delivery.branch !== config.branch ||
        delivery.owner !== config.owner || delivery.origin !== config.origin || delivery.project !== config.project ||
        delivery.channel !== config.channel || !positive(delivery.issue) || !positive(delivery.seq) ||
        typeof delivery.current !== "function" || !await delivery.current(stop)) {
      throw new Error("Order Up delivery unavailable.");
    }
    const { channel, root, ref, at, nonce, category, text, pr, handoff } = delivery;
    if (category === "pr" && (!validPr(pr) || !pr.startsWith("https://github.com/" + config.repository + "/pull/"))) {
      throw new Error("Pull request does not match this repository.");
    }
    const action = category === "binding" ? "bind-handoff" : "sync";
    return apply({ channel, root, ref, category, text, pr, handoff, action,
      request: `${action}/${at}/${nonce}` }, true, stop, delivery);
  }

  // Host only. Return an unsigned preview for the existing owner signing
  // flow. Neither saving nor preparing a task reserves or queues a run.
  async function prepareQueue({ channel, root, ref }, stop) {
    const permission = await access({ channel, root }, stop);
    if (!permission.canCreate || config.repository !== "voltagecloud/ghost-kitchen" ||
        config.branch !== "main" || !clean(config.controllerOwner, 128) ||
        !workId.test(ref) || ref.includes("-PLAN-") || !config.origin.startsWith("https://")) {
      throw new Error("Queue preview unavailable.");
    }
    const item = checked(await lific(`/api/issues/resolve/${ref}`, stop), permission.project, false);
    const link = `Buzz thread: buzz://message?channel=${channel}&id=${root}`;
    if (item.identifier !== ref || item.status !== "backlog" || !positive(item.seq) ||
        !clean(item.title, 240) || !clean(item.description, 64000)) throw new Error("Check the backlog issue.");
    await requireLink(item, link, stop);
    if ((await relay(root, stop))?.allowed !== true) throw new Error("Thread unavailable.");
    return { operation: "order-up.enqueue.lific.v1", channel, root, owner: config.controllerOwner,
      target: "ghost-kitchen", repository: config.repository, title: item.title,
      instructions: `Lific issue: ${config.origin} ${config.project} ${item.id} ${item.seq}\n${item.description}` };
  }

  // Keep hung readers isolated from backlog requests. Count underlying
  // operations until they settle, even when the caller has already left.
  let returning = 0;
  let outstanding = 0;
  async function controllerRead(handoff, stop, root) {
    stop.throwIfAborted();
    if (outstanding >= 2) throw new Error("Controller busy.");
    outstanding++;
    const pending = Promise.resolve().then(() => readRun(handoff, stop, root)).finally(() => { outstanding--; });
    let abort;
    const cancelled = new Promise((_, reject) => {
      abort = () => reject(stop.reason);
      stop.addEventListener("abort", abort, { once: true });
    });
    try {
      return await Promise.race([pending, cancelled]);
    } finally {
      stop.removeEventListener("abort", abort);
    }
  }

  // The host provides a fresh authenticated Order Up read, never a payload
  // from a tool. Progress stays in the thread so it cannot advance issue.seq.
  async function returnRun({ handoff, ref, at, nonce, root: requestedRoot }, stop) {
    if (typeof readRun !== "function" || typeof handoff !== "string" || !hex.test(handoff) ||
        config?.repository !== "voltagecloud/ghost-kitchen" || config.branch !== "main") {
      throw new Error("Controller unavailable.");
    }
    const read = async () => {
      const value = await controllerRead(handoff, stop, requestedRoot);
      if (!value || (config.hosted && value.root !== requestedRoot) || value.handoff !== handoff || typeof value.run !== "string" || !uuid.test(value.run) ||
          value.owner !== config.owner || value.channel !== config.channel || typeof value.root !== "string" || !hex.test(value.root) ||
          value.target !== "ghost-kitchen" || value.repository !== config.repository || value.branch !== config.branch ||
          value.origin !== config.origin || value.project !== config.project || !positive(value.issue) || !positive(value.seq)) {
        throw new Error("Invalid controller binding.");
      }
      const { run, owner, channel, root, target, repository, branch, origin, project, issue, seq, stage, head, pr } = value;
      return { handoff, run, owner, channel, root, target, repository, branch, origin, project, issue, seq, stage, head, pr };
    };
    const row = await read();
    const { channel, root, run, stage, head, pr } = row;
    const request = `sync/${at}/${nonce}`;
    validate({ action: "sync", root, request, ref, text: "Order Up", category: "progress" }, now());
    if (now() - at > 720) throw new Error("Expired return request. Check the thread before retrying.");
    const proof = await relay(root, stop, ["--handoff", handoff]);
    if (proof?.reference !== `${config.origin} ${config.project} ${row.issue} ${row.seq}`) {
      throw new Error("Signed issue mismatch.");
    }
    const current = async () => JSON.stringify(await read()) === JSON.stringify(row);
    const digest = createHash("sha256").update(request).digest("hex");
    const reserveUpdate = () => reserveWrite(journal, digest + ".controller", [row, ref]);
    let text;
    if (stage === "pr_open") {
      if (typeof head !== "string" || !/^[a-f0-9]{40}$/.test(head ?? "")) throw new Error("Missing published revision.");
      if (!config.hosted) return onDelivery({ ...row, at, nonce, ref, current, reserveUpdate, category: "pr",
        text: `Order Up run ${run} published ${head}.` }, stop);
      if (!validPr(pr) || !pr.startsWith("https://github.com/" + config.repository + "/pull/")) {
        throw new Error("Pull request does not match this repository.");
      }
      text = `Order Up run ${run} published ${head} · ${pr}`;
    } else if (!["queued", "coding", "reviewing", "verifying", "interrupted"].includes(stage) || pr || head) {
      throw new Error("Unknown controller state.");
    }
    text ??= `Order Up run ${run} · ${stage}`;
    const input = { channel, root, ref, text, action: "sync", category: "progress", request: `sync/${at}/${nonce}` };
    validate(input, now());
    const destination = await preview(input, stop);
    if (config.hosted) {
      const item = checked(await lific(`/api/issues/${row.issue}`, stop), destination.project, false);
      if (item.id !== row.issue || item.identifier !== ref || item.seq !== row.seq) throw new Error("Issue changed.");
      await requireLink(item, `Buzz thread: buzz://message?channel=${channel}&id=${root}`, stop);
    }
    if (destination.id !== row.issue || !await current()) throw new Error("Controller binding changed.");
    await reserveUpdate();
    const receipt = await relay(root, stop, ["--receipt", String(at), "--nonce", nonce], `[${ref}](${destination.url}) · ${text}`);
    if (!hex.test(receipt?.event_id ?? "")) throw new Error("Unconfirmed controller receipt.");
    return { eventId: receipt.event_id };
  }

  function bounded(work, cancel) {
    if (active >= 4) throw new Error("Too many Lific requests. Retry shortly.");
    const stop = AbortSignal.any([AbortSignal.timeout(120_000), ...[signal, cancel].filter(Boolean)]);
    active += 1;
    return Promise.resolve().then(() => work(stop)).finally(() => { active -= 1; });
  }

  return {
    async submit(input) {
      try {
        return await bounded((stop) => apply(input, false, stop), undefined);
      } catch (error) {
        if (error instanceof MissingReference) return { invalidReference: true };
        throw error;
      }
    },
    preview: (input, cancel) => bounded((stop) => preview(input, stop), cancel),
    confirmed: (input, destination, cancel) => bounded((stop) => apply(input, false, stop, null, destination), cancel),
    prepareQueue: (input, cancel) => bounded((stop) => prepareQueue(input, stop), cancel),
    async returnRun(input, cancel) {
      if (returning >= 2) throw new Error("Controller busy.");
      returning++;
      try {
        const stop = AbortSignal.any([AbortSignal.timeout(30_000), ...[signal, cancel].filter(Boolean)]);
        return await returnRun(input, stop);
      } finally {
        returning--;
      }
    },
    onDelivery: (delivery, cancel) => bounded((stop) => onDelivery(delivery, stop), cancel),
    validate: (input) => validate(input, now()),
    draft: (input, cancel) => bounded((stop) => draft(input, stop), cancel),
    access: (input, cancel) => bounded((stop) => access(input, stop), cancel),
    apply: (input, allowHandoff = false, cancel) => bounded((stop) => apply(input, allowHandoff, stop), cancel),
  };
}

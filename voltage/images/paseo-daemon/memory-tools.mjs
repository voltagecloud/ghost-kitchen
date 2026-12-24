// Pure validation and CLI invocation builders for owner-scoped relay memory
// (NIP-AE), proactivity budget controls, and ACL-scoped shared memory (NIP-SM)
// exposed to the Paseo Personal Assistant.

const HEX64 = /^[0-9a-f]{64}$/;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const ENG_SLUG = /^[a-zA-Z0-9][a-zA-Z0-9/_-]{0,127}$/;
const NIP_SM_SLUG = /^(?:skill|profile|person-skill)\/[a-z0-9][a-z0-9/_-]{0,127}$/;
const TOPIC_SLUG = /^[a-z0-9][a-z0-9_-]{0,63}$/;
const IANA_TZ = /^[A-Za-z0-9_+-]+(?:\/[A-Za-z0-9_+-]+){0,2}$/;
const CONTROL_CHARS = /[\x00-\x1f\x7f]/;
const PROACTIVITY_STATUSES = new Set(["accepted", "declined"]);

export const MEMORY_READ_OPS = [
  "history_search",
  "persona_history",
  "memory_list",
  "memory_get",
  "memory_hash",
  "shared_memory_list",
  "shared_memory_get",
  "proactivity_status",
  "proactivity_check",
];

export const MEMORY_WRITE_OPS = [
  "memory_set",
  "memory_append",
  "memory_patch",
  "memory_remove",
  "proactivity_configure",
  "proactivity_record",
  "proactivity_resolve",
  "proactivity_reopen",
];

export const MEMORY_NEEDS_TEXT = [
  "memory_set",
  "memory_append",
  "memory_patch",
];

const ALL_MEMORY_OPS = new Set([...MEMORY_READ_OPS, ...MEMORY_WRITE_OPS]);

export function isMemoryOperation(operation) {
  return ALL_MEMORY_OPS.has(operation);
}

function requireOwner(owner, message = "relay memory needs a configured owner") {
  if (!HEX64.test(owner ?? "")) {
    throw new Error(message);
  }
  return owner;
}

function parseSharedScope(args, op) {
  if (args.length === 1 && args[0] === "--workspace") {
    return ["--workspace"];
  }
  if (args.length === 2 && args[0] === "--channel" && UUID.test(args[1])) {
    return ["--channel", args[1].toLowerCase()];
  }
  throw new Error(`${op} requires either [--workspace] or [--channel, <uuid>]`);
}

function parseStrictFlags(args, allowed, op) {
  if (args.length % 2 !== 0) {
    throw new Error(`${op} requires flag/value pairs`);
  }
  const out = {};
  for (let i = 0; i < args.length; i += 2) {
    const flag = args[i];
    const value = args[i + 1];
    if (!allowed.includes(flag)) {
      throw new Error(`${op} unsupported flag ${flag}`);
    }
    if (out[flag] !== undefined) {
      throw new Error(`${op} duplicate flag ${flag}`);
    }
    if (typeof value !== "string" || !value.length || value.startsWith("-")) {
      throw new Error(`${op} invalid value for ${flag}`);
    }
    out[flag] = value;
  }
  return out;
}

function validateTopic(topic, op) {
  if (typeof topic !== "string" || !TOPIC_SLUG.test(topic)) {
    throw new Error(`${op} requires --topic matching ^[a-z0-9][a-z0-9_-]{0,63}$`);
  }
  return topic;
}

function validateIanaTimezone(tz) {
  if (typeof tz !== "string" || tz.length > 64 || !IANA_TZ.test(tz)) {
    throw new Error("proactivity_configure requires a valid IANA --tz");
  }
  try {
    new Intl.DateTimeFormat("en-US", { timeZone: tz });
  } catch {
    throw new Error(`proactivity_configure unknown IANA timezone: ${tz}`);
  }
  return tz;
}

function validateBoundedInt(raw, min, max, label) {
  if (typeof raw !== "string" || !/^(?:0|[1-9][0-9]*)$/.test(raw)) {
    throw new Error(`${label} must be an integer ${min}..=${max}`);
  }
  const value = Number(raw);
  if (!Number.isInteger(value) || value < min || value > max) {
    throw new Error(`${label} must be an integer ${min}..=${max}`);
  }
  return value;
}

function validateDays(raw) {
  if (typeof raw !== "string" || !/^[1-7](?:,[1-7])*$/.test(raw)) {
    throw new Error("proactivity_configure --days must be comma-separated weekdays 1..7");
  }
  const parts = raw.split(",");
  if (new Set(parts).size !== parts.length) {
    throw new Error("proactivity_configure --days must not contain duplicates");
  }
  return raw;
}

/**
 * Build `[command, args, stdin]` for owner-scoped memory, shared memory
 * (NIP-SM), and proactivity operations exposed via `buzz_read` / `buzz_write`.
 * Throws fail-closed on any invalid operation, scope, slug, flag, or value.
 */
export function buildMemoryInvocation(operation, args = [], text, owner, recordChannel) {
  if (!Array.isArray(args) || args.some((a) => typeof a !== "string" || a.includes("\0"))) {
    throw new Error("unsupported operation arguments");
  }

  const expectsText = MEMORY_NEEDS_TEXT.includes(operation);
  if (expectsText !== (text !== undefined)) {
    throw new Error("provide inline text only for memory_set, memory_append, or memory_patch");
  }

  if (operation === "persona_history") {
    const [channel, start, end, persona] = args;
    const date = /^\d{4}-\d{2}-\d{2}$/;
    if (args.length < 3 || args.length > 4 || !UUID.test(channel) ||
        !date.test(start) || !date.test(end) || start >= end ||
        (persona !== undefined && !/^[a-zA-Z0-9][a-zA-Z0-9:_-]{0,127}$/.test(persona))) {
      throw new Error("persona_history requires [channel UUID, start date, exclusive end date, optional persona ID]");
    }
    const flags = ["messages", "persona-history", "--owner", requireOwner(owner),
      "--channel", channel, "--start", start, "--end", end];
    if (persona) flags.push("--persona", persona);
    return ["/usr/local/bin/buzz", flags, undefined];
  }

  if (operation === "history_search") {
    if (!UUID.test(recordChannel ?? "")) throw new Error("assistant recording channel unavailable");
    const query = args[0]?.trim();
    if (args.length !== 1 || !query || query.startsWith("-") || query.length > 512 || CONTROL_CHARS.test(query)) {
      throw new Error("history_search requires one search phrase of up to 512 characters");
    }
    return ["/usr/local/bin/buzz", ["--format", "compact", "messages", "search",
      "--channel", recordChannel, "--query", query, "--limit", "5"], undefined];
  }

  if (operation === "shared_memory_list") {
    const scopeFlags = parseSharedScope(args, operation);
    return ["/usr/local/bin/buzz", ["mem", "shared", "ls", ...scopeFlags, "--json"], undefined];
  }

  if (operation === "shared_memory_get") {
    if (args.length < 2 || args.length > 3) {
      throw new Error("shared_memory_get requires [<slug>, --workspace] or [<slug>, --channel, <uuid>]");
    }
    const [targetSlug, ...rest] = args;
    if (!NIP_SM_SLUG.test(targetSlug) || targetSlug.includes("//") || targetSlug.endsWith("/")) {
      throw new Error("invalid NIP-SM shared memory slug");
    }
    const scopeFlags = parseSharedScope(rest, operation);
    return ["/usr/local/bin/buzz", ["mem", "shared", "get", targetSlug, ...scopeFlags, "--json"], undefined];
  }

  if (operation.startsWith("proactivity_")) {
    const boundOwner = requireOwner(owner, "proactivity operations require a configured owner");

    if (operation === "proactivity_status") {
      if (args.length !== 0) {
        throw new Error("proactivity_status takes no arguments");
      }
      return ["/usr/local/bin/buzz", ["mem", "proactivity", "status", "--owner", boundOwner, "--json"], undefined];
    }

    if (operation === "proactivity_check") {
      const flags = parseStrictFlags(args, ["--topic"], operation);
      const topic = validateTopic(flags["--topic"], operation);
      return ["/usr/local/bin/buzz", ["mem", "proactivity", "check", "--topic", topic, "--owner", boundOwner, "--json"], undefined];
    }

    if (operation === "proactivity_configure") {
      const flags = parseStrictFlags(
        args,
        ["--tz", "--start", "--end", "--days", "--min-interval-hours", "--unanswered-cooldown-days"],
        operation,
      );
      if (flags["--tz"] === undefined || flags["--start"] === undefined || flags["--end"] === undefined) {
        throw new Error("proactivity_configure requires --tz, --start, and --end");
      }
      const tz = validateIanaTimezone(flags["--tz"]);
      const start = validateBoundedInt(flags["--start"], 0, 23, "proactivity_configure --start");
      const end = validateBoundedInt(flags["--end"], 1, 24, "proactivity_configure --end");
      if (start >= end) {
        throw new Error("proactivity_configure requires --start < --end");
      }
      const cliArgs = ["mem", "proactivity", "configure", "--tz", tz, "--start", String(start), "--end", String(end)];
      if (flags["--days"] !== undefined) {
        cliArgs.push("--days", validateDays(flags["--days"]));
      }
      if (flags["--min-interval-hours"] !== undefined) {
        const hours = validateBoundedInt(flags["--min-interval-hours"], 1, 720, "proactivity_configure --min-interval-hours");
        cliArgs.push("--min-interval-hours", String(hours));
      }
      if (flags["--unanswered-cooldown-days"] !== undefined) {
        const days = validateBoundedInt(flags["--unanswered-cooldown-days"], 1, 90, "proactivity_configure --unanswered-cooldown-days");
        cliArgs.push("--unanswered-cooldown-days", String(days));
      }
      cliArgs.push("--owner", boundOwner);
      return ["/usr/local/bin/buzz", cliArgs, undefined];
    }

    if (operation === "proactivity_record") {
      const flags = parseStrictFlags(args, ["--topic", "--summary"], operation);
      const topic = validateTopic(flags["--topic"], operation);
      const rawSummary = flags["--summary"];
      if (rawSummary === undefined) {
        throw new Error("proactivity_record requires --topic and --summary");
      }
      if (CONTROL_CHARS.test(rawSummary)) {
        throw new Error("proactivity_record --summary must not contain control characters");
      }
      const summary = rawSummary.trim();
      if (!summary.length || rawSummary.length > 280 || summary.length > 280) {
        throw new Error("proactivity_record --summary must be 1..=280 characters");
      }
      if (summary.startsWith("-")) {
        throw new Error("proactivity_record --summary must not start with '-'");
      }
      return [
        "/usr/local/bin/buzz",
        ["mem", "proactivity", "record", "--topic", topic, `--summary=${summary}`, "--owner", boundOwner, "--json"],
        undefined,
      ];
    }

    if (operation === "proactivity_resolve") {
      const flags = parseStrictFlags(args, ["--topic", "--status"], operation);
      const topic = validateTopic(flags["--topic"], operation);
      const status = flags["--status"];
      if (!PROACTIVITY_STATUSES.has(status)) {
        throw new Error("proactivity_resolve --status must be accepted or declined");
      }
      return [
        "/usr/local/bin/buzz",
        ["mem", "proactivity", "resolve", "--topic", topic, "--status", status, "--owner", boundOwner],
        undefined,
      ];
    }

    if (operation === "proactivity_reopen") {
      const flags = parseStrictFlags(args, ["--topic"], operation);
      const topic = validateTopic(flags["--topic"], operation);
      return [
        "/usr/local/bin/buzz",
        ["mem", "proactivity", "reopen", "--topic", topic, "--owner", boundOwner],
        undefined,
      ];
    }

    throw new Error(`unsupported proactivity operation ${operation}`);
  }

  if (operation.startsWith("memory_")) {
    const boundOwner = requireOwner(owner);
    const action = operation.slice(7);
    const count = action === "list" ? 0 : action === "patch" ? 2 : 1;
    if (args.length !== count || (count && !ENG_SLUG.test(args[0])) || (action === "patch" && !HEX64.test(args[1]))) {
      throw new Error("invalid memory slug or base hash");
    }
    const isWriteAction = ["set", "append", "patch", "remove"].includes(action);
    if (isWriteAction) {
      const normalizedTarget = args[0].toLowerCase();
      if (normalizedTarget === "mem/proactivity" || normalizedTarget === "proactivity") {
        throw new Error(`${operation} cannot modify mem/proactivity; use proactivity_* operations`);
      }
    }
    if (action === "append") {
      if (args[0].toLowerCase() === "core") {
        throw new Error("memory_append cannot target core; use memory_patch");
      }
      if (typeof text !== "string" || !text.trim()) {
        throw new Error("memory_append requires non-empty inline text");
      }
      return ["/usr/local/bin/buzz", ["mem", "append", args[0], "-", "--owner", boundOwner], text];
    }
    const verb = { list: "ls", get: "get", hash: "hash", set: "set", patch: "patch", remove: "rm" }[action];
    if (!verb) {
      throw new Error(`unsupported memory operation ${operation}`);
    }
    return [
      "/usr/local/bin/buzz",
      [
        "mem",
        verb,
        ...(count ? [args[0]] : []),
        ...(action === "set" ? ["-"] : []),
        ...(action === "patch" ? ["--base-hash", args[1]] : []),
        "--owner",
        boundOwner,
        ...(action === "list" ? ["--json"] : []),
      ],
      text,
    ];
  }

  throw new Error(`unsupported memory operation ${operation}`);
}

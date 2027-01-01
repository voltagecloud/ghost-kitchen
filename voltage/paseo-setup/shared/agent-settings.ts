import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
import { publicKey } from "./contracts";

// Per-agent launch settings that the owner edits on the host holding the
// agent's signer. Save is local only; Apply deploys the saved settings.

export const agentRuntimes = [
  {
    id: "codex",
    label: "Codex",
    modelHint: "An OpenAI model ID, as Codex's /model lists it. Leave blank for Codex's default.",
  },
  {
    id: "claude",
    label: "Claude Code",
    modelHint: "A Claude model ID, such as claude-opus-5-5. Leave blank for Claude Code's default.",
  },
  {
    id: "gemini",
    label: "Gemini (Antigravity CLI)",
    modelHint: "A model the Antigravity CLI lists with `agy models`. Leave blank for its default.",
  },
  {
    id: "grok",
    label: "Grok (Grok Build CLI)",
    modelHint: "A Grok model ID such as grok-4.6 or grok-4.5. Leave blank for its default.",
  },
  {
    id: "buzz-agent",
    label: "Ghost Kitchen agent",
    modelHint: "Required. With an OpenRouter key, an OpenRouter model ID such as qwen/qwen3-coder.",
  },
] as const;
export type AgentRuntime = (typeof agentRuntimes)[number]["id"];

export const agentEfforts = [
  { id: "low", label: "Low" },
  { id: "medium", label: "Medium" },
  { id: "high", label: "High" },
  { id: "xhigh", label: "Extra high" },
  { id: "max", label: "Max" },
] as const;
export type AgentEffort = (typeof agentEfforts)[number]["id"];

export const agentSettingsLimits = {
  modelBytes: 256,
  instructionsBytes: 16384,
  environmentEntries: 16,
  environmentNameBytes: 128,
  environmentValueBytes: 256,
  /** Raw text kept in a form field; longer input is cut so parsing stays bounded. */
  modelText: 257,
  instructionsText: 16385,
  environmentText: 8192,
  environmentLines: 64,
  /** Diagnostics listed for one field. */
  errors: 6,
} as const;

/** UTF-8 length; a lone surrogate counts as its 3-byte replacement. */
export function utf8Bytes(text: string): number {
  let bytes = 0;
  for (const character of text) {
    const point = character.codePointAt(0) ?? 0;
    bytes += point < 0x80 ? 1 : point < 0x800 ? 2 : point < 0x10000 ? 3 : 4;
  }
  return bytes;
}

const controlCharacter = /[\u0000-\u001f\u007f-\u009f]/;
// With the u flag, a valid surrogate pair is one code point and does not match.
const loneSurrogate = /[\ud800-\udfff]/u;
const posixName = /^[A-Za-z_][A-Za-z0-9_]*$/;

// The settings and credential boundary for this editor, not a backend-wide
// rule. Matched case-insensitively.
export const protectedEnvironmentPrefixes = ["BUZZ_", "NOSTR_", "LD_", "DYLD_"] as const;
export const protectedEnvironmentNames = [
  "ANTHROPIC_MODEL",
  "PATH",
  "HOME",
  "CODEX_HOME",
  "GROK_HOME",
  "ENV",
  "BASH_ENV",
  "NODE_OPTIONS",
  "PYTHONPATH",
] as const;
/** Variables that select a command for a process to run. */
export const commandEnvironmentNames = [
  "EDITOR",
  "VISUAL",
  "PAGER",
  "SHELL",
  "BROWSER",
  "GIT_SSH",
  "GIT_EXTERNAL_DIFF",
] as const;
export const commandEnvironmentSuffixes = ["_COMMAND", "_CMD", "_EDITOR", "PAGER", "_ASKPASS"] as const;
/** Underscore-separated name segments that mark a credential. */
export const credentialEnvironmentSegments = [
  ["TOKEN"],
  ["PASSWORD"],
  ["SECRET"],
  ["PRIVATE", "KEY"],
  ["AUTH", "TAG"],
  ["API", "KEY"],
] as const;

function containsSegments(segments: string[], wanted: readonly string[]) {
  for (let start = 0; start + wanted.length <= segments.length; start += 1)
    if (wanted.every((segment, offset) => segments[start + offset] === segment))
      return true;
  return false;
}

// Diagnostics never repeat the entered text, which may be a credential.

/** Why `name` cannot be an agent environment variable, or null. */
export function environmentNameError(name: string): string | null {
  if (!posixName.test(name))
    return "This is not an environment variable name. Use letters, digits and underscores, and do not start with a digit.";
  if (utf8Bytes(name) > agentSettingsLimits.environmentNameBytes)
    return `This name is longer than ${agentSettingsLimits.environmentNameBytes} bytes.`;
  const upper = name.toUpperCase();
  if (upper.startsWith("BUZZ_") || upper.startsWith("NOSTR_"))
    return "This name is reserved for Ghost Kitchen identity and runtime settings.";
  if (upper === "ANTHROPIC_MODEL") return "This variable is set by the Model field.";
  if (
    protectedEnvironmentNames.some((reserved) => reserved === upper) ||
    upper.startsWith("LD_") ||
    upper.startsWith("DYLD_")
  )
    return "This variable controls how the agent's processes start and cannot be set here.";
  if (
    commandEnvironmentNames.some((command) => command === upper) ||
    commandEnvironmentSuffixes.some((suffix) => upper.endsWith(suffix))
  )
    return "This variable selects a command and cannot be set here.";
  if (credentialName(name))
    return "This name marks a credential. Add credentials through the account setup, not the agent environment.";
  return null;
}

function credentialName(name: string) {
  const segments = name.toUpperCase().split("_");
  return credentialEnvironmentSegments.some((wanted) => containsSegments(segments, wanted));
}

/**
 * Text shaped like a credential: URLs or connection strings with a password,
 * private key blocks, JSON web tokens and well-known token formats. This is
 * defense in depth on top of the name rules; it cannot recognise every
 * secret.
 */
const credentialValue = [
  /[a-z][a-z0-9+.-]*:\/\/[^\s/@:]*:[^\s/@]+@/i,
  /-----BEGIN [A-Z ]*PRIVATE KEY-----/,
  /\beyJ[\w-]{8,}\.[\w-]{8,}\./,
  /\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_\w{20,}|glpat-[\w-]{20,}|xox[abposr]-[\w-]{10,}|sk-(?:ant-|proj-)?[\w-]{20,}|sk_(?:live|test)_\w{16,}|(?:AKIA|ASIA)[0-9A-Z]{16}|ops_[\w-]{20,}|nsec1[02-9ac-hj-np-z]{50,})/,
];

/**
 * A nonempty `password`, `passwd` or `pwd` parameter in a URI query or a
 * keyword connection string. Delimiters are found before decoding, and only
 * parameter names are percent-decoded, so encoded delimiters in values or
 * user names change neither the split nor the result.
 */
function passwordParameter(text: string) {
  for (const [, name, value] of text.matchAll(/(?:^|[?&;\s])([^=\s?&;]+)\s*=\s*([^\s&;]*)/g)) {
    const decoded = name.replace(/%([0-9a-f]{2})/gi, (_, hex: string) =>
      String.fromCharCode(parseInt(hex, 16)),
    );
    if (/^(?:password|passwd|pwd)$/i.test(decoded) && value) return true;
  }
  return false;
}

function looksLikeCredential(text: string) {
  return passwordParameter(text) || credentialValue.some((pattern) => pattern.test(text));
}

/** Why `value` cannot be an agent environment value, or null. */
export function environmentValueError(value: string): string | null {
  if (utf8Bytes(value) > agentSettingsLimits.environmentValueBytes)
    return `The value is longer than ${agentSettingsLimits.environmentValueBytes} bytes.`;
  if (controlCharacter.test(value) || loneSurrogate.test(value))
    return "The value contains a control or invalid character.";
  if (looksLikeCredential(value))
    return "The value looks like a credential. Add credentials through the account setup, not the agent environment.";
  return null;
}

/** The entry's problem, from its name first, or null. */
function environmentEntryError(name: string, value: string) {
  return environmentNameError(name) ?? environmentValueError(value);
}

export function modelError(model: string | null, runtime: AgentRuntime): string | null {
  if (model === null)
    return runtime === "buzz-agent" ? "Ghost Kitchen agent requires a model." : null;
  if (!model || model !== model.trim())
    return "Remove spaces around the model ID, or leave it blank for the default.";
  if (utf8Bytes(model) > agentSettingsLimits.modelBytes)
    return `The model ID is longer than ${agentSettingsLimits.modelBytes} bytes.`;
  if (controlCharacter.test(model) || loneSurrogate.test(model))
    return "The model ID contains a control or invalid character.";
  return null;
}

export function instructionsError(instructions: string): string | null {
  if (utf8Bytes(instructions) > agentSettingsLimits.instructionsBytes)
    return `Instructions are longer than ${agentSettingsLimits.instructionsBytes} bytes.`;
  if (instructions.includes("\0") || loneSurrogate.test(instructions))
    return "Instructions contain a NUL or invalid character.";
  return null;
}

/** Every reason this environment cannot be saved, by variable position. */
export function environmentErrors(environment: Record<string, string>): string[] {
  const errors: string[] = [];
  const entries = Object.entries(environment);
  if (entries.length > agentSettingsLimits.environmentEntries)
    errors.push(`Use at most ${agentSettingsLimits.environmentEntries} environment variables.`);
  entries.slice(0, agentSettingsLimits.environmentEntries).forEach(([name, value], index) => {
    const error = environmentEntryError(name, value);
    if (error) errors.push(`Variable ${index + 1}: ${error}`);
  });
  return errors;
}

export const agentSettingsValue = z
  .object({
    runtime: z.enum(agentRuntimes.map(({ id }) => id) as [AgentRuntime, ...AgentRuntime[]]),
    model: z.string().nullable(),
    effort: z.enum(agentEfforts.map(({ id }) => id) as [AgentEffort, ...AgentEffort[]]).nullable(),
    fast: z.boolean(),
    instructions: z.string(),
    environment: z.record(z.string(), z.string()),
  })
  .superRefine((settings, context) => {
    const model = modelError(settings.model, settings.runtime);
    if (model) context.addIssue({ code: "custom", path: ["model"], message: model });
    const instructions = instructionsError(settings.instructions);
    if (instructions)
      context.addIssue({ code: "custom", path: ["instructions"], message: instructions });
    for (const message of environmentErrors(settings.environment))
      context.addIssue({ code: "custom", path: ["environment"], message });
  });
export type AgentSettings = z.infer<typeof agentSettingsValue>;

export const agentSettingsSummary = z.object({
  pubkey: publicKey,
  name: z.string(),
  /** Optimistic-concurrency revision of the locally saved settings. */
  revision: z.number().int().nonnegative(),
  /** Saved on this host; not necessarily applied. */
  desired: agentSettingsValue.nullable(),
  /** Last apply this host confirmed; not the manager's current state. */
  applied: agentSettingsValue.nullable(),
  /** This host retained a launch snapshot for the agent. */
  known: z.boolean(),
  /**
   * An apply was accepted and is not yet confirmed or refused. When no setup
   * job is running, it must be retried with its saved request.
   */
  pending: z.boolean(),
  /** Distinguish an uncertain response from an explicit refusal during retry. */
  applyStatus: z.enum(["idle", "uncertain", "refused"]).optional(),
});
export type AgentSettingsSummary = z.infer<typeof agentSettingsSummary>;

const agentRequest = z.object({ targetRevision: z.string(), agent: publicKey });

export const agentSettingsRead = defineRpc({
  name: "setup.agent-settings.read",
  input: agentRequest,
  output: agentSettingsSummary,
});

/** Saves on this host only. It never changes the remote agent. */
export const agentSettingsSave = defineRpc({
  name: "setup.agent-settings.save",
  input: agentRequest.extend({
    revision: z.number().int().nonnegative(),
    replaceUnknown: z.boolean(),
    settings: agentSettingsValue,
  }),
  output: agentSettingsSummary,
});

/**
 * Starts deploying the saved settings at `revision`, the revision the owner
 * reviewed. A stale revision is refused. Acceptance is not confirmation.
 * Before returning `accepted`, the host durably marks the agent's record
 * `pending`. It clears `pending` only when the apply is confirmed (`applied`
 * then equals `desired`) or definitely refused, so the client reads the
 * outcome from the record rather than from the global job.
 */
export const agentSettingsApply = defineRpc({
  name: "setup.agent-settings.apply",
  input: agentRequest.extend({ revision: z.number().int().nonnegative() }),
  output: z.object({ accepted: z.literal(true) }),
});

/** Initial values for an explicitly marked replacement form, never shown as current settings. */
export const defaultAgentSettings: AgentSettings = {
  runtime: "codex",
  model: null,
  effort: null,
  fast: false,
  instructions: "",
  environment: {},
};

/** `NAME=value` lines in the record's order. */
export function formatEnvironment(environment: Record<string, string>): string {
  return Object.entries(environment)
    .map(([name, value]) => `${name}=${value}`)
    .join("\n");
}

/**
 * Parse `NAME=value` lines. Blank lines are ignored; the value is everything
 * after the first `=`. Valid entries are kept when other lines are invalid.
 * Work and diagnostics are bounded, and diagnostics name lines, not text.
 */
export function parseEnvironment(text: string): {
  environment: Record<string, string>;
  errors: string[];
} {
  const limits = agentSettingsLimits;
  const entries = new Map<string, string>();
  const errors: string[] = [];
  let lines = 0;
  let tooMany = text.length > limits.environmentText;
  for (const [index, line] of text.slice(0, limits.environmentText).split(/\r?\n/).entries()) {
    if (!line.trim()) continue;
    if (++lines > limits.environmentLines) {
      tooMany = true;
      break;
    }
    const separator = line.indexOf("=");
    const name = line.slice(0, separator).trim();
    const value = line.slice(separator + 1);
    const error =
      separator < 0
        ? "Use NAME=value."
        : entries.has(name)
          ? "This variable is already set above."
          : environmentEntryError(name, value);
    if (error) errors.push(`Line ${index + 1}: ${error}`);
    if (separator >= 0 && !entries.has(name)) entries.set(name, value);
  }
  if (tooMany || entries.size > limits.environmentEntries)
    errors.unshift(`Use at most ${limits.environmentEntries} environment variables.`);
  const shown =
    errors.length > limits.errors
      ? [...errors.slice(0, limits.errors - 1), `${errors.length - limits.errors + 1} more problems.`]
      : errors;
  // fromEntries defines own properties, so no name can reach a prototype.
  return { environment: Object.fromEntries(entries), errors: shown };
}

/**
 * Lines of entered environment text that hold credential-shaped material: a
 * recognised token or key anywhere on the line, or a value for a credential
 * name. Callers reject the whole input, so nothing on these lines is stored
 * and no previous value is silently replaced with an empty one.
 */
export function environmentCredentialLines(text: string): number[] {
  const lines: number[] = [];
  text.split(/\r?\n/).forEach((line, index) => {
    const separator = line.indexOf("=");
    const value = separator > 0 ? line.slice(separator + 1) : "";
    const named = separator > 0 && credentialName(line.slice(0, separator).trim()) && !!value.trim();
    // The whole line catches standalone tokens and key headers; the value
    // alone catches connection strings that start with `password=`.
    if (named || looksLikeCredential(line) || looksLikeCredential(value)) lines.push(index + 1);
  });
  return lines;
}

function canonical(settings: AgentSettings) {
  return JSON.stringify({
    ...settings,
    environment: Object.entries(settings.environment).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)),
  });
}

export function sameAgentSettings(a: AgentSettings | null, b: AgentSettings | null) {
  return a === b || (!!a && !!b && canonical(a) === canonical(b));
}

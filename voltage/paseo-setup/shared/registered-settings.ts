import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
import { publicKey } from "./contracts";
import { agentSettingsValue, utf8Bytes } from "./agent-settings";

/**
 * Instructions as a JSON string, quotes and escapes included, may use at most
 * this many bytes, as the manager's `MAX_INSTRUCTIONS_WIRE_BYTES` requires.
 * A control character escapes to six bytes, so short text can exceed it.
 */
export const instructionsWireBytes = 32768;
export function instructionsWireError(instructions: string): string | null {
  return utf8Bytes(JSON.stringify(instructions)) > instructionsWireBytes
    ? `Instructions use more than ${instructionsWireBytes} bytes once escaped for sending. Remove control characters or shorten them.`
    : null;
}

/** Existing registration settings, with no launch payload or environment. Every field is required; null clears model or effort. */
export const registeredSettings = z.object({
  runtime: z.enum(["codex", "claude", "gemini", "grok", "buzz-agent"]),
  model: z.string().nullable(),
  effort: z.enum(["low", "medium", "high", "xhigh", "max"]).nullable(),
  instructions: z.string(),
}).strict().superRefine((value, context) => {
  const parsed = agentSettingsValue.safeParse({ ...value, fast: false, environment: {} });
  if (!parsed.success) for (const issue of parsed.error.issues) context.addIssue({ code: "custom", path: issue.path, message: issue.message });
  const wire = instructionsWireError(value.instructions);
  if (wire) context.addIssue({ code: "custom", path: ["instructions"], message: wire });
});
export type RegisteredSettings = z.infer<typeof registeredSettings>;
/**
 * Stored instructions that cannot travel. The manager keeps them unchanged,
 * never truncated or emptied, until the owner replaces or clears them.
 */
export const registeredRecovery = z.object({ code: z.literal("stored_instructions_unavailable"), stored_bytes: z.number().int().positive() }).strict();
/** Settings as read: `instructions` is null exactly when `recovery` explains why. */
const registeredStored = z.object({
  runtime: z.enum(["codex", "claude", "gemini", "grok", "buzz-agent"]),
  model: z.string().nullable(),
  effort: z.enum(["low", "medium", "high", "xhigh", "max"]).nullable(),
  instructions: z.string().nullable(),
}).strict();
export const registeredSummary = z.object({ agent: publicKey, revision: z.string().min(1).max(256), settings: registeredStored, recovery: registeredRecovery.nullable() }).strict()
  .superRefine(({ settings, recovery }, context) => {
    if ((settings.instructions === null) !== (recovery !== null)) context.addIssue({ code: "custom", path: ["recovery"], message: "Withheld instructions need a recovery state." });
    // A stored buzz-agent launch without a model still reads, so its owner can add one; an apply requires it.
    const shown = registeredSettings.safeParse({ ...settings, instructions: settings.instructions ?? "" });
    if (!shown.success) for (const issue of shown.error.issues)
      if (!(settings.model === null && issue.path[0] === "model")) context.addIssue({ code: "custom", path: ["settings", ...issue.path], message: issue.message });
  });
export type RegisteredSummary = z.infer<typeof registeredSummary>;
/** The owner's registrations from the manager; no local journal is involved. */
export const registeredAgents = z.object({
  // The manager and CLI bound names to 64 characters (code points), not UTF-16 units.
  agents: z.array(z.object({ agent: publicKey, name: z.string().min(1).refine(name => [...name].length <= 64, "A registered agent name is longer than 64 characters.") }).strict()).max(64),
  truncated: z.boolean(),
}).strict();
export type RegisteredAgents = z.infer<typeof registeredAgents>;
export const registeredList = defineRpc({ name: "setup.registered-settings.list", input: z.object({ targetRevision: z.string() }), output: registeredAgents });
const target = z.object({ targetRevision: z.string(), agent: publicKey });
export const registeredRead = defineRpc({ name: "setup.registered-settings.read", input: target, output: registeredSummary });
export const registeredApply = defineRpc({ name: "setup.registered-settings.apply", input: target.extend({ revision: z.string().min(1).max(256), settings: registeredSettings }), output: registeredSummary });

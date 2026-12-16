import { defineSubscription } from "@getpaseo/plugin";
import { z } from "zod";
const agent = z.object({
  pubkey: z.string().regex(/^[0-9a-f]{64}$/), name: z.string().max(240),
  state: z.enum(["unknown", "working", "waiting", "blocked", "needs-you", "stopped", "paused"]),
  reason: z.string().max(600), headline: z.string().max(240), root: z.string(),
  /** `live`: the daemon's own telemetry; `summary`: a public owner's progress summary, posted `at` (seconds). */
  source: z.enum(["live", "summary", ""]).optional(), at: z.number().int().nullable().optional(),
});
export const threadActivity = defineSubscription({
  name: "thread.activity",
  input: z.object({ agentId: z.string().min(1).max(200), threadLink: z.string().max(200) }),
  event: z.object({ notice: z.string().max(200), workItem: z.object({ id: z.string(), channel: z.string(), stations: z.array(z.object({ id: z.string(), agents: z.array(agent).max(100) })).max(1) }) }),
});
export type Activity = { notice: string; workItem: { id: string; channel: string; stations: { id: string; agents: z.infer<typeof agent>[] }[] } };

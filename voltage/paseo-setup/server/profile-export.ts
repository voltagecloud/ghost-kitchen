import { open } from "node:fs/promises";
import { join } from "node:path";
import { z } from "zod";

const profile = z.object({
  name: z.string().trim().min(1),
  provider: z.enum(["claude", "codex"]),
  model: z.string().nullish(),
  notes: z.string().nullish(),
  thinkingOptionId: z.string().nullish(),
  systemPrompt: z.string().nullish(),
});
const config = z.object({ daemon: z.object({
  agentProfiles: z.array(z.object({ provider: z.string() }).passthrough()).default([]),
}) });
const maxBytes = 4 * 1024 * 1024;

/** Read only on the paired user's request. Export portable role settings, never provider configuration. */
export async function exportProfiles() {
  const home = process.env.PASEO_HOME;
  if (!home || !process.env.BUZZ_PASEO_OWNER) throw new Error("Choose your hosted Ghost Kitchen daemon.");
  const file = await open(join(home, "config.json"), "r");
  try {
    const size = (await file.stat()).size;
    if (size > maxBytes) throw new Error("Paseo configuration exceeds the export limit.");
    const buffer = Buffer.alloc(size + 1);
    let length = 0;
    while (length < buffer.length) {
      const { bytesRead } = await file.read(buffer, length, buffer.length - length);
      if (!bytesRead) break;
      length += bytesRead;
    }
    if (length !== size) throw new Error("Paseo configuration changed. Retry.");
    const rows = config.parse(JSON.parse(buffer.toString("utf8", 0, length))).daemon.agentProfiles;
    const members = rows.filter(row => row.provider === "claude" || row.provider === "codex").map(row => {
      const { name, provider, model, thinkingOptionId, systemPrompt, notes } = profile.parse(row);
      const effort = thinkingOptionId && ["low", "medium", "high", "xhigh", "max"].includes(thinkingOptionId) ? thinkingOptionId : undefined;
      return {
        format: "buzz-agent-snapshot", version: 1,
        definition: {
          name, runtime: provider,
          ...(model && model !== "default" ? { model } : {}),
          ...(effort ? { effort } : {}),
          ...(systemPrompt ? { systemPrompt } : {}),
        },
        profile: { displayName: name, ...(notes ? { about: notes } : {}) },
      };
    });
    if (!members.length) return { message: "No personal Claude or Codex profiles were found." };
    if (members.length > 32) return { message: "A Ghost Kitchen team import supports up to 32 profiles." };
    if (new Set(members.map(member => member.definition.name.toLowerCase())).size !== members.length)
      return { message: "Give each personal profile a distinct name in Agent Profiles, then copy again." };
    const snapshot = JSON.stringify({ format: "buzz-team-snapshot", version: 1, team: { name: "paseo-workers" }, members });
    if (Buffer.byteLength(snapshot) > maxBytes) return { message: "The profiles exceed the 4 MiB import limit." };
    return { snapshot, count: members.length };
  } finally {
    await file.close();
  }
}

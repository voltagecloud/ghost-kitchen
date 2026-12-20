import { createRecordedSource } from "./server/summary.mjs";
import type { PluginServerContext } from "@getpaseo/plugin/server";
import { z } from "zod";
import { createHostedUsageSource } from "./server/usage.mjs";

import { createHostedClaudeUsageSource } from "./server/claude.mjs";

export default function contribute(server: PluginServerContext) {
  server.registerUsageSource({ ...createRecordedSource(), input: z.object({}).strict() });
  server.registerUsageSource({
    ...createHostedUsageSource(),
    input: z.object({ account: z.string() }).strict(),
  });
  server.registerUsageSource({
    ...createHostedClaudeUsageSource(),
    input: z.object({ account: z.string() }).strict(),
  });
  return () => {};
}

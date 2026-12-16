import { defineSettings } from "@getpaseo/plugin";
import { z } from "zod";

export const relayPattern = /^wss?:\/\/[^\s]+$/;
export const managerPattern = /^[a-f0-9]{64}$/;

export const hostSettings = defineSettings({
  id: "buzz-host", scope: "host", version: 1,
  schema: z.object({
    enabled: z.boolean().default(false),
    bundleDirectory: z.string().max(4096).default(""),
    relay: z.string().default("").refine(value => !value || relayPattern.test(value)),
    manager: z.string().default("").refine(value => !value || managerPattern.test(value)),
  }),
});
export type HostTarget = { enabled: boolean; relay: string; manager: string; bundleDirectory?: string };

import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";

export const accountProvider = z.enum(["codex", "claude"]);
export const accountName = z.string().trim().regex(/^[a-z][a-z0-9-]{0,47}$/);
export const newAccountName = accountName.refine(name => name !== "voltage", "Voltage is reserved for the existing work login.");
const accountInput = z.object({ provider: accountProvider, name: newAccountName });
const route = z.object({ id: z.string(), label: z.string(), provider: accountProvider, org: z.uuid().optional() });

export const workAccounts = defineRpc({
  name: "work-accounts.list", input: z.object({}),
  output: z.object({ local: z.boolean(), routes: z.array(route) }),
});
export const prepareWorkAccount = defineRpc({
  name: "work-accounts.prepare", input: accountInput,
  output: z.object({ command: z.string() }),
});
export const addWorkAccount = defineRpc({
  name: "work-accounts.add", input: accountInput,
  output: route,
});

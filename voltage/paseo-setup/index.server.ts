import { registerWorkAccounts } from "./server/work-accounts";
import setup from "./server/setup";
import { registerActivity } from "./server/activity";
import type { PluginServerContext } from "@getpaseo/plugin/server";
export default function contribute(server: PluginServerContext) {
  registerActivity(server);
  registerWorkAccounts(server);
  return setup(server);
}

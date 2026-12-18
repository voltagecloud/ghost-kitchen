// Allow the image-bundled, root-owned `buzz-hosted-usage` plugin to inspect the
// host provider launch for built-in Claude/Codex accounts (matching Paseo's own
// built-in usage plugins) while keeping untrusted directory plugins isolated.
import { readFileSync, writeFileSync } from "node:fs";

const target =
  process.argv[2] ??
  "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/plugins/index.js";
const source = readFileSync(target, "utf8");
if (source.includes('pluginId === "buzz-hosted-usage"')) {
  throw new Error("Hosted usage launch patch already applied.");
}
const marker = `                const ownsProviderLaunch = source.provider !== undefined &&
                    (pluginRegistersProvider || this.builtinPluginIds.has(pluginId));`;
if (source.split(marker).length !== 2) {
  throw new Error("Review Paseo usage launch ownership before upgrading.");
}
const replacement = `                const ownsProviderLaunch = source.provider !== undefined &&
                    (pluginRegistersProvider || this.builtinPluginIds.has(pluginId) || pluginId === "buzz-hosted-usage");`;
writeFileSync(target, source.replace(marker, replacement));

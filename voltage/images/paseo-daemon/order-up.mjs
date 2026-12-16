import { accessSync, constants, readFileSync } from "node:fs";

export function orderUpPlugins(enabled, path = "/opt/paseo-buzz/order-up", binary = "/usr/local/bin/order-up-server") {
  if (!enabled) return {};
  accessSync(binary, constants.X_OK);
  const { id } = JSON.parse(readFileSync(`${path}/paseo-plugin.json`, "utf8"));
  if (typeof id !== "string" || !/^[a-z][a-z0-9-]*$/.test(id) || id.startsWith("buzz-") || id === "constructor") {
    throw new Error("Invalid OrderUp plugin ID");
  }
  return { [id]: { source: "directory", path, enabled: true } };
}

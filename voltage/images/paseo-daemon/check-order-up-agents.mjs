import { readFileSync } from "node:fs";
import { buzzProviders } from "./providers.mjs";

try {
  const file = process.env.BUZZ_PASEO_AGENTS_FILE;
  const agents = JSON.parse(file ? readFileSync(file, "utf8") : process.env.BUZZ_PASEO_AGENTS);
  buzzProviders(agents, process.env.BUZZ_PASEO_OWNER, []);
  if (!agents.length) throw new Error();
} catch {
  console.error("OrderUp requires a valid, nonempty Buzz agent list");
  process.exit(64);
}

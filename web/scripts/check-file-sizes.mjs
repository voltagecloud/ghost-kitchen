import { realpathSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { runFileSizeCheck } from "../../scripts/check-file-sizes-core.mjs";
import { rules } from "./file-size-policy.mjs";

const scriptPath = realpathSync(fileURLToPath(import.meta.url));
const projectRoot = path.resolve(path.dirname(scriptPath), "..");

export const policy = {
  projectRoot,
  rules,
  label: "Web",
};

if (
  process.argv[1] &&
  realpathSync(path.resolve(process.argv[1])) === scriptPath
) {
  // Order Up checks out a HEAD-only bundle with no origin/main ref.
  const { CHECK_FILE_SIZES_BASE, KITCHEN_BASE } = process.env;
  if (!CHECK_FILE_SIZES_BASE && KITCHEN_BASE) {
    if (!/^[0-9a-f]{40}$/.test(KITCHEN_BASE)) {
      throw new Error("Expected a full Order Up base commit SHA");
    }
    process.env.CHECK_FILE_SIZES_BASE = KITCHEN_BASE;
  }
  await runFileSizeCheck(policy);
}

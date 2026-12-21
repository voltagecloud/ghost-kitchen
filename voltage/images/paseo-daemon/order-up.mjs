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

export function stagingRequest(operation, args, text) {
  const [run, sha, ...images] = args;
  const submit = operation === "release_staging";
  if ((!submit && operation !== "release_status") || text !== undefined ||
      !/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(run) ||
      (!submit && args.length !== 1)) {
    throw new Error("Expected a dedicated release UUID without text");
  }
  const path = `/api/v1/releases/ghost-kitchen/staging/${run}`;
  if (!submit) return { method: "GET", path };
  if (!/^[a-f0-9]{40}$/.test(sha) || !images.length ||
      images.some(image => !["buzz-agent", "buzz-sandbox-reaper"].includes(image)) ||
      new Set(images).size !== images.length) {
    throw new Error("Expected full lowercase SHA and distinct staging images");
  }
  return {
    method: "POST", path,
    body: { repository: "voltagecloud/ghost-kitchen", environment: "staging", sha, images: images.sort() },
  };
}

export function stagingStatus(raw, expectedRun, expectedOwner) {
  const invalid = () => { throw new Error("Invalid staging status. Reconcile the same release UUID."); };
  let status;
  try { status = JSON.parse(raw); } catch { invalid(); }
  const { run, approver, publication, deployment, verification, step, recovery, workflows, prs } = status ?? {};
  const summary = value => typeof value === "string" && /^[a-zA-Z0-9 _.,/-]{1,160}$/.test(value);
  const links = (values, pattern) => Array.isArray(values) &&
    values.every(value => typeof value === "string" && pattern.test(value));
  if (run !== expectedRun || approver !== expectedOwner ||
      !["pending", "partial or failed", "verified"].includes(publication) ||
      !["pending", "failed", "healthy"].includes(deployment) ||
      !["pending", "verified"].includes(verification) ||
      !summary(step) || !(recovery === null || summary(recovery)) ||
      (verification === "verified") !== (step === "complete") ||
      (step === "complete" && (publication !== "verified" || deployment !== "healthy" || recovery !== null)) ||
      !links(workflows, /^https:\/\/github\.com\/voltagecloud\/ghost-kitchen\/actions\/runs\/[1-9][0-9]*$/) ||
      !links(prs, /^https:\/\/github\.com\/voltagecloud\/(cd|voltage-terraform)\/pull\/[1-9][0-9]*$/)) invalid();
  return JSON.stringify({ run, approver, publication, deployment, verification, step, recovery, workflows, prs });
}

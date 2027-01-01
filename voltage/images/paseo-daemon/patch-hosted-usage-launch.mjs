// Allow the image-bundled, root-owned `buzz-hosted-usage` plugin to inspect the
// host provider launch for built-in Claude/Codex accounts (matching Paseo's own
// built-in usage plugins) while keeping untrusted directory plugins isolated.
import { pathToFileURL } from "node:url";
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

// Paseo 0.22.4. Capture raw provider counts before projection drops the
// cumulative total and cache writes. Never record timeline replay or the
// bridge's copy of a worker transcript.
const server = new URL("../", pathToFileURL(target));
const ledger = process.argv[3] ?? "/opt/paseo-buzz/usage/server/ledger.mjs";
function patch(relative, edits) {
  const file = new URL(relative, server);
  let js = readFileSync(file, "utf8");
  for (const [needle, replacement] of edits) {
    if (js.split(needle).length !== 2) throw new Error("Review hosted token accounting in " + relative);
    js = js.replace(needle, replacement);
  }
  writeFileSync(file, js);
}
patch("agent/providers/codex-app-server-agent.js", [
  ["this.latestUsage = toAgentUsage(parsed.tokenUsage);", `this.latestUsage = toAgentUsage(parsed.tokenUsage);
        this.hostedMeasurement = parsed.threadId && parsed.threadId === this.currentThreadId ? {
            provider: "codex", session: parsed.threadId,
            tokens: parsed.tokenUsage?.total?.totalTokens, last: parsed.tokenUsage?.last?.totalTokens,
            fresh: parsed.threadId === this.hostedFreshThreadId
        } : undefined;`],
  // Only thread/start in this process makes a thread whose whole history is this daemon's own.
  // Resume, fork and rewind never set it, so their older usage is never imported.
  ["this.currentThreadId = threadId;\n        this.instructionSnapshot.recordNewThread(threadId);",
   "this.currentThreadId = threadId;\n        this.hostedFreshThreadId = threadId;\n        this.instructionSnapshot.recordNewThread(threadId);"],
  ["usage: this.latestUsage,\n            });\n        }\n        this.clearForegroundTurn();",
   "usage: this.latestUsage, hostedMeasurement: this.hostedMeasurement,\n            });\n        }\n        this.clearForegroundTurn();"],
  ["clearForegroundTurnFields() {", "clearForegroundTurnFields() {\n        this.hostedMeasurement = undefined;"],
]);
patch("agent/providers/claude/agent.js", [
  ['provider: "claude", usage, metrics: turnMetrics', `provider: "claude", usage, metrics: turnMetrics,
                hostedMeasurement: {provider: "claude", result: message.uuid,
                    tokens: [message.usage?.input_tokens, message.usage?.output_tokens,
                        message.usage?.cache_read_input_tokens ?? 0, message.usage?.cache_creation_input_tokens ?? 0]
                        .reduce((sum, n) => Number.isSafeInteger(n) && n >= 0 ? sum + n : NaN, 0)}`],
]);
if (!readFileSync(new URL("agent/providers/acp-agent.js", server), "utf8").includes("this.defaultCommand = options.defaultCommand;")) {
  throw new Error("Review hosted ACP command attribution in agent/providers/acp-agent.js");
}
patch("agent/providers/acp-agent.js", [
  ["usage: this.currentTurnUsage,", `usage: this.currentTurnUsage,
                    hostedMeasurement: {provider: this.defaultCommand?.[1] === "/usr/local/lib/paseo-buzz/work-account-launch.mjs" && this.defaultCommand[3] === "grok" ? "grok" : "gemini", tokens: response.usage?.totalTokens},`],
]);
patch("agent/agent-manager.js", [
  ["const event = withTurnMetrics(params);", `const event = withTurnMetrics(params);
        const measurement = event.hostedMeasurement;
        if (measurement) delete event.hostedMeasurement;
        if (measurement && event.type === "turn_completed" && !options?.fromHistory && terminalDisposition !== "stale") {
            try {
                recordTurn(agent, eventTurnId, measurement);
            } catch (error) { this.logger.error({ err: error }, "Hosted token measurement could not be recorded or queued; usage is incomplete"); }
        }`],
  ["export class AgentManager ", 'import { recordTurn, recoverPending } from ' + JSON.stringify(ledger) + ';\n// Count anything a previous daemon process could not write.\ntry { recoverPending(); } catch { /* retried on the next turn */ }\nexport class AgentManager '],
]);
patch("plugins/usage-sources/index.js", [
  // Global discovery enumerates the complete mounted inventory. Keep
  // per-session selectors available for pins without reintroducing merged
  // work logins (or stale removed accounts) into the global response.
  ["return this.fetchReportEntries([...sourceKnown.keys()], sourceKnown, options, checkProvider, discoveredReports);",
   `const visible = ["buzz-hosted-codex", "buzz-hosted-claude"].includes(source.id) ? sourceDefaults : sourceKnown;
            return this.fetchReportEntries([...visible.keys()], visible, options, checkProvider, discoveredReports);`],
  ["providerId: entry.sourceId,", 'providerId: entry.sourceId.startsWith("buzz-hosted-") ? entry.id : entry.sourceId,'],
  ["...entry,\n        sourceLabel: known.source.label,", `...entry,
        sourceLabel: ["buzz-hosted-codex", "buzz-hosted-claude"].includes(entry.sourceId)
            ? (known.label ?? known.source.label)
            : known.source.label,`],
  ["displayName: entry.account.label", 'displayName: entry.account.label && !entry.sourceId.startsWith("buzz-hosted-")'],
]);

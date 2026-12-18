// Stop agents that follow each other from notifying each other forever.
//
// Paseo 0.19.1 follows a child whose turn ended while it still waits on other
// agents, and reports each later turn end to the caller. When two agents follow
// each other, each turn end notifies the other, which starts its next turn. The
// upstream cycle check ignores the mutual wait only when it is the sole delegation,
// so any other open delegation keeps both follows alive for the 24 h limit.
//
// This patch makes two changes:
// - A child's pending work never counts the caller itself. The caller is the agent
//   that receives the notice, not work that starts the child's next turn.
// - While the child also follows the caller, intermediate "finished, still waiting"
//   notices are skipped. The caller still hears the final result, permission
//   requests, and errors.
import { readFileSync, writeFileSync } from "node:fs";

const dir = "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/agent/finish-subscriptions";
const indexTarget = process.argv[2] ?? `${dir}/index.js`;
const followingTarget = process.argv[3] ?? `${dir}/internal/following.js`;

function replaceOnce(source, marker, replacement) {
  if (source.split(marker).length !== 2) throw new Error("Review Paseo finish-subscription cycles before upgrading: " + marker);
  return source.replace(marker, replacement);
}

let index = readFileSync(indexTarget, "utf8");
if (index.includes("buzzMutualFollow")) throw new Error("Finish-subscription cycle patch already applied.");
index = replaceOnce(
  index,
  "awaitsDelegates(record.childAgentId, new Set(), observer)",
  "awaitsDelegates(record.childAgentId, new Set([record.callerAgentId]), observer)",
);
index = replaceOnce(
  index,
  "                reportedToCaller: () => watch.reportTracker.isReported(),\n",
  "                reportedToCaller: () => watch.reportTracker.isReported(),\n" +
    "                buzzMutualFollow: () => !record.serverId && delegations(record.childAgentId).some((delegation) => !delegation.serverId && delegation.childAgentId === record.callerAgentId),\n",
);
writeFileSync(indexTarget, index);

let following = readFileSync(followingTarget, "utf8");
following = replaceOnce(
  following,
  "            if (outcome.workChanged || reported || (wasFollowing && outcome.notificationOnly))\n                return KEEP_WATCHING;",
  "            if (outcome.workChanged || reported || (wasFollowing && outcome.notificationOnly) || options.buzzMutualFollow?.())\n                return KEEP_WATCHING;",
);
writeFileSync(followingTarget, following);

// The records lookup over a fake daemon's agents, matching what the real one reads from disk.
import { storedThread } from "../channels/shared/handoffs.mjs";
import { sessionIdOf } from "../channels/shared/threads.mjs";

export const fakeRecords = (agents) => async (sessions, thread) => structuredClone(agents().filter((agent) =>
  sessions.includes(sessionIdOf(agent.persistence)) || sessions.includes(agent.persistence?.nativeHandle) ||
  storedThread(agent) === thread));

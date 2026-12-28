// The records lookup over a fake daemon's agents, matching what the real one reads from disk.
import { storedThread } from "../channels/shared/handoffs.mjs";
import { holdsSession } from "../channels/shared/threads.mjs";

export const fakeRecords = (agents) => async (sessions, thread) => structuredClone(agents().filter((agent) =>
  sessions.some((id) => holdsSession(agent.persistence, id)) ||
  storedThread(agent) === thread));

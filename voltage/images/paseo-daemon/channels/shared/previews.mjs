import { markedEvent } from "./speakers.mjs";

export const PREVIEW = "buzz-run-preview";
const marker = /\n\[preview ([a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}) ([1-9]\d*) ([A-Za-z0-9_-]{1,96}) ([1-9]\d*)\]$/i;

export function previewItems(item, phase) {
  if (phase !== "complete" || item?.type !== "assistant_message" || item.hidden || item.visible === false ||
      markedEvent(item.messageId) || typeof item.text !== "string" || item.text.length > 4096) return;
  const match = marker.exec(item.text.trimEnd());
  if (!match || !item.text.slice(0, match.index).trim()) return;
  const [, run_id, attempt, item_id, revision] = match;
  if (![attempt, revision].every(n => Number.isSafeInteger(Number(n)))) return;
  return { items: [{ type: "plugin", kind: PREVIEW, version: 1, data: {
    text: item.text.slice(0, match.index), run_id, item_id, attempt: Number(attempt), revision: Number(revision),
  } }] };
}

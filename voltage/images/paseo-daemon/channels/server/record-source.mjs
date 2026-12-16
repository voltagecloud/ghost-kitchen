// Stock Paseo saves JSON with two-space indentation. A compact 1 MiB record
// can grow by orders of magnitude without changing any values. Bound the
// retained bytes separately from I/O. Keep LF so even malformed tokens can
// never be joined. An unescaped LF is never valid inside a JSON string.
import { createReadStream } from "node:fs";
import { constants } from "node:buffer";

// readdir cannot be cancelled once submitted. A retry can still recover
// while one call is stuck, but further retries must not fill the worker pool.
// Hold each slot until the underlying read settles, even after its scan times out.
let pendingDirectories = 0;
const MAX_PENDING_DIRECTORIES = 2;

/** Enumerate one history directory without queuing behind stalled reads. */
export async function listRecordDirectory(list, dir, signal) {
  signal?.throwIfAborted();
  if (pendingDirectories >= MAX_PENDING_DIRECTORIES) throw new Error("Paseo directory reads still pending");
  pendingDirectories++;
  try {
    const entries = await list(dir, { withFileTypes: true });
    signal?.throwIfAborted();
    return entries;
  } finally {
    pendingDirectories--;
  }
}

const MAX_SOURCE_BYTES = 4 * 1024 * 1024;
export const MAX_READ_BYTES = constants.MAX_STRING_LENGTH + MAX_SOURCE_BYTES;

/** Read a stock JSON save without retaining its indentation. */
export async function recordSource(file, signal) {
  const chunks = [];
  let bytes = 0;
  let read = 0;
  let indent = true;
  for await (const chunk of createReadStream(file, { signal })) {
    // Paseo serializes one JS string before its atomic write. Include room
    // for multibyte values and a trailing newline, even on a growing file.
    read += chunk.length;
    if (read > MAX_READ_BYTES) return null;
    let kept = 0;
    for (const byte of chunk) {
      if (indent && (byte === 32 || byte === 9)) continue;
      indent = byte === 10;
      chunk[kept++] = byte;
    }
    bytes += kept;
    if (bytes > MAX_SOURCE_BYTES) return null;
    if (kept) chunks.push(Buffer.from(chunk.subarray(0, kept)));
  }
  return Buffer.concat(chunks, bytes).toString("utf8");
}

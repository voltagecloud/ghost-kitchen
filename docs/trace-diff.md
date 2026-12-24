# Compare runtime traces

Use `buzz-relay` to record the same request before and after a fix.
The [spanshot CLI](https://docs.rs/spanshot/0.1.0/spanshot/) compares the two span trees.
It shows where the paths diverged, which errors appeared or disappeared,
and how call counts and durations changed.

## Recording

Set `BUZZ_TRACE_FILE` to enable recording. The recorder captures instrumented spans
independently of the log and OpenTelemetry filters. Leave the variable unset to
keep the existing logging and export behavior.

| Variable | Effect |
| --- | --- |
| `BUZZ_TRACE_FILE` | Append one JSON line per finished root span to this file. Unset turns recording off. |
| `BUZZ_TRACE_SLOW_MS` | Keep spans at least this slow in full. Default `5`. |
| `BUZZ_TRACE_PLAIN_FIELDS` | Comma-separated field names to record in plain text. Add `message` to keep event messages. |

Use fresh paths for each comparison. The relay appends to existing files.

```sh
BUZZ_TRACE_FILE=before.jsonl cargo run -p buzz-relay
# Reproduce the problem, stop the relay, and apply the fix.
BUZZ_TRACE_FILE=after.jsonl cargo run -p buzz-relay
# Repeat the same request and stop the relay.
```

### Trace files

Use one writer per trace path, with one file for each relay process. Do not
share a trace file between processes. Each process counts the size limit on its
own, and cleanup after a failed write truncates the file to the length that
process last knew, which can cut off another writer's records.

Point `BUZZ_TRACE_FILE` at a local disk, not a network mount. Trace writes
block: the thread that closes a root span writes the line itself, and other
threads that close a root span wait for it. A slow disk can delay requests and
change the durations you are comparing.

If the relay cannot parse the slow threshold or open the file, it logs a warning
and continues without recording.

The file can hold 64 MiB, including anything it held at startup.
If the next trace would exceed that, or a write fails, the relay logs one warning,
stops recording and keeps serving. The capture is incomplete.
Restart the relay with a fresh path to record again.

Cleanup of partial lines is best effort. The relay does not start a line that
would pass the size limit. After a failed write it tries to truncate the partial
line, but ignores a failure to do so. A relay that crashes or is killed during a
write runs no cleanup. `spanshot` rejects the whole file if any line is invalid.
If it reports an invalid record on the last line, copy the file without that line
and read the copy:

```sh
sed '$d' before.jsonl > before.trimmed.jsonl
```

## Reading and comparing

Install the CLI with the same version as the recorder.

```sh
cargo install spanshot --version 0.1.0 --features cli
spanshot show before.jsonl --errors
spanshot diff before.jsonl after.jsonl
```

Use the same slow threshold for both runs. If only one run folded a path,
the diff counts that path as hidden. Lower `BUZZ_TRACE_SLOW_MS` and repeat
both recordings to expand it.

### Read past library spans

The recorder captures spans from every crate at every level, including
libraries. A library span that starts outside any other span becomes its own
root trace, next to relay roots such as `http.request` and `ws.event`. These
extra roots add changes to the diff and can take over the
`first divergence` line, which compares only the first root name that both
files share.

The relay has no setting that filters the recording by level or target:
`RUST_LOG` and `BUZZ_OTEL_FILTER` do not affect it, and `spanshot` 0.1.0 has no
such option. A filter in the relay or the CLI is a possible future addition.
For now, filter copies of the files with [jq](https://jqlang.org/). Each line
holds one root with a `name` and a `target`.

```sh
# Keep the roots for one kind of request.
jq -c 'select(.root.name == "ws.event")' before.jsonl > before.ws.jsonl
jq -c 'select(.root.name == "ws.event")' after.jsonl > after.ws.jsonl
spanshot diff before.ws.jsonl after.ws.jsonl

# Or keep every root that comes from a Buzz crate.
jq -c 'select(.root.target | startswith("buzz_"))' before.jsonl > before.buzz.jsonl
```

This removes whole root traces only. Library spans nested under a relay span
stay. A dropped root can hold an error, so also check
`spanshot show before.jsonl --errors` on the unfiltered file.

### Example

In this illustrative pair of files, filtered to `ws.event`, an event's side
effects fail before the fix and succeed after it. Source line numbers change as
the code does.

```text
before: 1 trace(s), after: 1 trace(s)
first divergence under ws.event: before handle_event_operation (error), after handle_event_operation ×1
- error  ws.event > handle_event_operation: 1 -> 0 gone from crates/buzz-relay/src/handlers/ingest.rs:5148
```

The first line counts root traces. `ws.event > handle_event_operation` is the
span path, and `×1` marks a fast call without errors that was folded. The source
location is the `error!` call that no longer fires.

### Artifact sync subscriptions

`ws.artifact_sync` covers the whole subscription, not only the initial set and
`EOSE`. It is recorded only when the subscription ends, for example when the
client sends `CLOSE`, disconnects or reuses the subscription ID, or when the
relay refuses or closes it. Until then, the file holds nothing from that span or
its children, including their errors.

- A `ws.artifact_sync` path missing from one side does not prove that the
  request never ran. The subscription may still have been open.
- Its duration includes the time the subscription stayed open. A `slower` or
  `faster` line can reflect only how long the client kept it.
- Child call counts can grow with the time it stayed open and the live traffic
  it handled.

End each subscription in the same way and after the same steps in both runs.
Do it before you stop the relay, and check that the line is in the file:

```sh
grep -c '"name":"ws.artifact_sync"' before.jsonl
```

## What reaches the file

By default the recorder stores field shapes such as `str(13)` and `u64`.
For `ERROR` and `WARN` events it records the source location and target.
Add `message` to `BUZZ_TRACE_PLAIN_FIELDS` only if you need the event text.

New files on Unix use owner-only permissions (`0600`). Check the permissions
of existing files before you reuse them. Allowlisted fields can contain
public keys and community identifiers. Keep trace files out of Git and PRs.
Review the diff for sensitive data before sharing it.

## Instrumenting new paths

Use `#[tracing::instrument(skip_all)]` to omit argument values.
Select the fields you want to record explicitly. For very large async
functions, attach the span at the call site with `.instrument(span)` to
avoid an extra async block in the function body.

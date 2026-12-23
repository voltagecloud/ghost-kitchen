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

If the relay cannot parse the slow threshold or open the file, it logs a warning
and continues without recording.

The file can hold 64 MiB, including anything it held at startup.
If the next trace would exceed that, or a write fails, the relay logs one warning,
stops recording and keeps serving. The lines already in the file stay readable,
but the capture is incomplete. Restart the relay with a fresh path to record again.

## Reading and comparing

Install the CLI with the same version as the recorder.

```sh
cargo install spanshot --version 0.1.0 --features cli
spanshot show before.jsonl --errors
spanshot diff before.jsonl after.jsonl
```

```text
before: 1 trace(s), after: 1 trace(s)
first divergence under conn: before publish (error), after publish ×1
- error  conn > publish: 1 -> 0 gone from crates/buzz-relay/src/api.rs:214
~ faster conn > publish: 20.1ms -> 1.1ms per call
```

Use the same slow threshold for both runs. If only one run folded a path,
the diff counts that path as hidden. Lower `BUZZ_TRACE_SLOW_MS` and repeat
both recordings to expand it.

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

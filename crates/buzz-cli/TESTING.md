# buzz-cli Live Testing Guide

Manual testing runbook for verifying every CLI command against a local relay.
An agent or developer follows this step by step, running each command and
checking the output.

---

## 1. Prerequisites

Docker services running and healthy:

```bash
docker compose ps
# buzz-postgres   healthy
# buzz-redis      healthy
```

If not running: `just setup` from the repo root.

Tools: `jq`, `curl`, Rust toolchain.

---

## 2. Build the CLI

```bash
cargo build -p buzz-cli
```

Use `cargo run -p buzz-cli --` or the built binary at `target/debug/ghost-kitchen`.

---

## 3. Start the Relay

In a separate terminal, from the repository root:

```bash
just relay
```

Verify:

```bash
curl -s http://localhost:3000/_liveness
# "ok" or 200 status
```

The `.env` should have `BUZZ_REQUIRE_AUTH_TOKEN=false` for local dev.

---

## 4. Create a Test Identity

The CLI signs every request with `BUZZ_PRIVATE_KEY` (NIP-98). The relay gives
every authenticated key all scopes; NIP-29 channel membership and roles decide
the rest. The creator of a channel is its owner, so the owner-or-admin
commands below work on channels this identity creates.

```bash
cargo run -p buzz-admin -- generate-key
export BUZZ_RELAY_URL="http://localhost:3000"
export BUZZ_PRIVATE_KEY="<secret key>"   # from the generate-key output
```

If the relay runs with `BUZZ_REQUIRE_RELAY_MEMBERSHIP=true`, admit the key first:

```bash
set -a && source .env && set +a
cargo run -p buzz-admin -- add-member --pubkey <public key>
```

---

## 5. Unit Tests

```bash
cargo test -p buzz-cli
# Expected: see cargo test -p buzz-cli for current count

cargo clippy -p buzz-cli -- -D warnings
# Expected: zero warnings
```

---

## 6. Live Testing — Command by Command

Run each command, verify exit code 0 and check output. Most commands
return JSON (pipe through `jq .` to validate). Commands are ordered so
earlier ones create resources that later ones need.

### 6.1 Channels

```bash
# channels create (stream)
ghost-kitchen channels create --name "test-stream" --type stream --visibility open \
  --description "CLI test channel" | jq .
# Save the channel ID:
CHANNEL_ID=$(ghost-kitchen channels create --name "test-cli" --type stream --visibility open | jq -r '.channel_id')
# Expected: {"event_id":"...","accepted":true,"message":"...","channel_id":"<uuid>"}

# channels create (forum) — needed for messages vote later
FORUM_ID=$(ghost-kitchen channels create --name "test-forum" --type forum --visibility open | jq -r '.channel_id')

# channels list
ghost-kitchen channels list | jq .
# Expected: [{"channel_id":"...","name":"...","description":"...","created_at":N}]
ghost-kitchen channels list --visibility open | jq .
ghost-kitchen channels list --member | jq .

# channels get
ghost-kitchen channels get --channel "$CHANNEL_ID" | jq .
# Expected: {"channel_id":"...","name":"...","description":"...","created_at":N,"pubkey":"..."} or null

# channels update
ghost-kitchen channels update --channel "$CHANNEL_ID" --name "test-cli-updated" \
  --description "Updated" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"..."}

# channels topic
ghost-kitchen channels topic --channel "$CHANNEL_ID" --topic "Test topic" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"..."}

# channels purpose
ghost-kitchen channels purpose --channel "$CHANNEL_ID" --purpose "Testing" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"..."}

# channels join (may already be a member from create)
ghost-kitchen channels join --channel "$CHANNEL_ID" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"..."}

# channels leave
# NOTE: Fails with 400 "cannot remove the last owner" if this identity is the
# sole owner (which it is after channels create). To test leave successfully,
# first add-member a second pubkey as owner. The relay enforces ≥1 owner.
ghost-kitchen channels leave --channel "$CHANNEL_ID" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"..."} (or 400 if last owner)

# Re-join so we can send messages
ghost-kitchen channels join --channel "$CHANNEL_ID" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"..."}

# channels archive (requires channel owner or admin)
ghost-kitchen channels archive --channel "$CHANNEL_ID" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"..."}

# channels unarchive
ghost-kitchen channels unarchive --channel "$CHANNEL_ID" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"..."}
```

### 6.2 Canvas

```bash
# canvas set
ghost-kitchen canvas set --channel "$CHANNEL_ID" --content "# Test Canvas" | jq .

# canvas set from stdin
echo "# Canvas from stdin" | ghost-kitchen canvas set --channel "$CHANNEL_ID" --content - | jq .

# canvas get
ghost-kitchen canvas get --channel "$CHANNEL_ID"
# Expected: raw markdown string, or: null
```

### 6.3 Messages

```bash
# messages send
MSG=$(ghost-kitchen messages send --channel "$CHANNEL_ID" --content "Hello from CLI test" | jq .)
echo "$MSG"
EVENT_ID=$(echo "$MSG" | jq -r '.event_id')

# messages send with reply + broadcast
REPLY=$(ghost-kitchen messages send --channel "$CHANNEL_ID" --content "Reply" \
  --reply-to "$EVENT_ID" --broadcast | jq .)
echo "$REPLY"
REPLY_ID=$(echo "$REPLY" | jq -r '.event_id')

# messages send with mentions — @name in content is auto-resolved, no flag needed
ghost-kitchen messages send --channel "$CHANNEL_ID" --content "Hey @someone" | jq .

# messages send with NIP-27 nostr:npub1… inline mention — auto-resolved to p-tag
ghost-kitchen messages send --channel "$CHANNEL_ID" \
  --content "Check with nostr:npub10elfcs4fr0l0r8af98jlmgdh9c8tcxjvz9qkw038js35mp4dma8qzvjptg on this" | jq .

# messages send from stdin — safe path for content with shell metacharacters
# (backticks, $vars, code blocks) that would otherwise be expanded by the shell.
echo 'Body with `backticks` and $vars stays literal.' \
  | ghost-kitchen messages send --channel "$CHANNEL_ID" --content - | jq .

# messages get
ghost-kitchen messages get --channel "$CHANNEL_ID" | jq .
ghost-kitchen messages get --channel "$CHANNEL_ID" --limit 5 | jq .

# messages thread from the root, a reply, and a canonical link
ghost-kitchen messages thread --channel "$CHANNEL_ID" --event "$EVENT_ID" | jq .
ghost-kitchen messages thread --channel "$CHANNEL_ID" --event "$REPLY_ID" | jq .
ghost-kitchen messages thread \
  --link "buzz://message?channel=$CHANNEL_ID&id=$REPLY_ID&thread=$EVENT_ID" | jq .

# messages search
ghost-kitchen messages search --query "Hello" | jq .
ghost-kitchen messages search --channel "$CHANNEL_ID" --query "Hello" --limit 5 | jq .
ghost-kitchen messages search --query "CLI test" --limit 5 | jq .

# messages edit
ghost-kitchen messages edit --event "$EVENT_ID" --content "Edited by CLI test" | jq .

# messages delete
ghost-kitchen messages delete --event "$REPLY_ID" | jq .
```

### 6.4 Diff Messages

```bash
# messages send-diff from stdin
echo '--- a/foo.rs
+++ b/foo.rs
@@ -1,3 +1,3 @@
-fn old() {}
+fn new() {}' | ghost-kitchen messages send-diff \
  --channel "$CHANNEL_ID" \
  --diff - \
  --repo "https://github.com/example/repo" \
  --commit "abcdef1234567890abcdef1234567890abcdef12" | jq .

# messages send-diff with metadata
echo "diff content" | ghost-kitchen messages send-diff \
  --channel "$CHANNEL_ID" \
  --diff - \
  --repo "https://github.com/example/repo" \
  --commit "abcdef1234567890abcdef1234567890abcdef12" \
  --file "src/main.rs" \
  --lang "rust" \
  --description "Refactored main" | jq .

# messages send-diff with branch + PR metadata
echo "diff content" | ghost-kitchen messages send-diff \
  --channel "$CHANNEL_ID" \
  --diff - \
  --repo "https://github.com/example/repo" \
  --commit "abcdef1234567890abcdef1234567890abcdef12" \
  --parent-commit "1234567890abcdef1234567890abcdef12345678" \
  --source-branch "feature/cli" \
  --target-branch "main" \
  --pr 42 | jq .
```

### Generic attachment round trip

With `CHANNEL_ID` set to a test channel, run the rebuilt CLI:

```bash
FIXTURE=crates/buzz-cli/tests/fixtures/bitgo-events-test.jsonl
ghost-kitchen messages send --channel "$CHANNEL_ID" --content "JSONL attachment test" --file "$FIXTURE"
ghost-kitchen messages get --channel "$CHANNEL_ID" --limit 1
# Expect [bitgo-events-test.jsonl](URL) and an imeta m application/octet-stream entry.
# Copy URL from that message:
ghost-kitchen media get "$URL" --output /tmp/bitgo-events-downloaded.jsonl
cmp "$FIXTURE" /tmp/bitgo-events-downloaded.jsonl
# Expect exit 0: byte-identical content.
ghost-kitchen upload file --file "$FIXTURE"
# Expect type: application/octet-stream in the JSON descriptor.
```

Generic files have a 100 MiB client cap. Known blocked MIME types, audio,
unsupported images/video, and `.svg` filenames fail before uploading.
Parquet currently uses `application/octet-stream`: `infer` 0.19 has no Parquet matcher.

### 6.5 Reactions

```bash
# Send a message to react to
REACT_MSG=$(ghost-kitchen messages send --channel "$CHANNEL_ID" --content "React to this")
REACT_ID=$(echo "$REACT_MSG" | jq -r '.event_id')

# reactions add
ghost-kitchen reactions add --event "$REACT_ID" --emoji "👍" | jq .

# reactions get
ghost-kitchen reactions get --event "$REACT_ID" | jq .
# Expected: {"reactions":[{"emoji":"...","count":N,"pubkeys":["..."]}]}

# reactions remove
ghost-kitchen reactions remove --event "$REACT_ID" --emoji "👍" | jq .
```

### 6.6 DMs

```bash
# dms list
ghost-kitchen dms list | jq .
# Expected: [{"dm_id":"...","participants":["..."],"created_at":N}]

# dms open (needs a real pubkey — use your own or a test one)
# Get your own pubkey first:
MY_PUBKEY=$(ghost-kitchen users get | jq -r '.[0].pubkey // empty')
echo "My pubkey: $MY_PUBKEY"

# dms open with a synthetic pubkey (relay will create the user)
DM_RESULT=$(ghost-kitchen dms open --pubkey "0000000000000000000000000000000000000000000000000000000000000001")
echo "$DM_RESULT" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"...","dm_id":"<uuid>"}
DM_ID=$(echo "$DM_RESULT" | jq -r '.dm_id')

# dms add-member
ghost-kitchen dms add-member --channel "$DM_ID" \
  --pubkey "0000000000000000000000000000000000000000000000000000000000000002" | jq .
```

### 6.7 Users & Presence

```bash
# users get — own profile (0 pubkeys)
ghost-kitchen users get | jq .
# Expected: [{...profile...}] — always returns an array, even for single results

# users get — single pubkey
ghost-kitchen users get --pubkey "$MY_PUBKEY" | jq .

# users get — batch (2+ pubkeys)
ghost-kitchen users get --pubkey "$MY_PUBKEY" --pubkey "$MY_PUBKEY" | jq .

# users set-profile
ghost-kitchen users set-profile --name "CLI Test Agent" --about "Testing buzz-cli" | jq .

# users presence
ghost-kitchen users presence --pubkeys "$MY_PUBKEY" | jq .

# users set-presence
ghost-kitchen users set-presence --status online | jq .
ghost-kitchen users set-presence --status away | jq .
ghost-kitchen users set-presence --status offline | jq .
# Note: set-presence may fail — the HTTP bridge rejects kind:20001; presence is WebSocket-only

# users set-status — NIP-38 kind:30315 on the d:general coordinate
ghost-kitchen users set-status --text "reviewing PRs" --emoji "🔍" | jq .
ghost-kitchen users set-status --text "no emoji this time" | jq .

# users set-status — emoji-only status (intentional: text is blank, emoji is kept)
ghost-kitchen users set-status --text "" --emoji "🎶" | jq .

# users set-status --clear — removes the status (empty content, d:general only)
ghost-kitchen users set-status --clear | jq .

# --clear is mutually exclusive with --text/--emoji
ghost-kitchen users set-status --clear --text "nope" 2>&1; echo "exit: $?"
# Expected: exit 1 — clap conflict error
```

### 6.8 Channel Members (add/remove require channel owner or admin)

```bash
# channels add-member
ghost-kitchen channels add-member --channel "$CHANNEL_ID" \
  --pubkey "0000000000000000000000000000000000000000000000000000000000000001" \
  --role member | jq .

# channels members
ghost-kitchen channels members --channel "$CHANNEL_ID" | jq .
# Expected: [{"pubkey":"...","role":"..."}]

# channels remove-member
ghost-kitchen channels remove-member --channel "$CHANNEL_ID" \
  --pubkey "0000000000000000000000000000000000000000000000000000000000000001" | jq .
```

### 6.9 Workflows

```bash
# workflows create
# NOTE: trigger uses `on:` tag (serde internally tagged enum).
# Valid triggers: message_posted, reaction_added, diff_posted, schedule, webhook
# Steps use `action:` tag: send_message, send_dm, set_channel_topic, add_reaction, etc.
WF=$(ghost-kitchen workflows create --channel "$CHANNEL_ID" \
  --yaml 'name: test-wf
trigger:
  on: webhook
steps:
  - id: step1
    action: send_message
    text: "Hello from workflow"' | jq .)
echo "$WF"
WF_ID=$(echo "$WF" | jq -r '.workflow_id')

# workflows list
ghost-kitchen workflows list --channel "$CHANNEL_ID" | jq .

# workflows get
ghost-kitchen workflows get --workflow "$WF_ID" | jq .
# Expected: {"workflow_id":"...","content":"<yaml>","created_at":N,"pubkey":"..."} or null

# workflows update (requires --channel)
ghost-kitchen workflows update --channel "$CHANNEL_ID" --workflow "$WF_ID" \
  --yaml 'name: test-wf-updated
trigger:
  on: webhook
steps:
  - id: step1
    action: send_message
    text: "Updated"' | jq .

# workflows trigger
# NOTE: May return 400 "workflow not found" — the relay indexes workflow
# definitions into a DB table asynchronously. If the definition event hasn't
# been indexed yet, the trigger handler won't find it.
ghost-kitchen workflows trigger --workflow "$WF_ID" | jq .

# workflows runs
ghost-kitchen workflows runs --workflow "$WF_ID" | jq .
# Expected: [] — relay stores runs in DB, not as Nostr events; empty is normal

# workflows approve — requires a workflow run waiting for approval
# This is hard to test ad-hoc without a workflow that has an approval gate.
# Test the validation instead:
ghost-kitchen workflows approve --token "00000000-0000-0000-0000-000000000000" 2>&1 || true
# Should fail with relay error (token not found), not a validation error
# To test the deny path: ghost-kitchen workflows approve --token <UUID> --approved false

# workflows delete
ghost-kitchen workflows delete --workflow "$WF_ID" | jq .
```

### 6.10 Feed

```bash
ghost-kitchen feed get | jq .
ghost-kitchen feed get --limit 5 | jq .
# Expected: complete signed Nostr events with
# {id,pubkey,kind,content,created_at,sig,tags}, sorted newest-first
```

### 6.11 Forum & Voting

```bash
# Send a forum post (kind 45001) to the forum channel
FORUM_POST=$(ghost-kitchen messages send --channel "$FORUM_ID" \
  --content "Forum post for vote testing" --kind 45001 | jq .)
echo "$FORUM_POST"
FORUM_EVENT_ID=$(echo "$FORUM_POST" | jq -r '.event_id')

# messages vote (up)
ghost-kitchen messages vote --event "$FORUM_EVENT_ID" --direction up | jq .

# messages vote (down)
ghost-kitchen messages vote --event "$FORUM_EVENT_ID" --direction down | jq .
```

### 6.12 Notes (NIP-23 long-form, kind:30023)

Editable team-knowledge notes keyed by `(kind:30023, you, d=slug)`. `set` is an
idempotent upsert; `rm` is a NIP-09 a-tag deletion. Output is plain text (refs),
not JSON — except `get`/`ls`, which emit JSON.

```bash
# set (first publish — --title required, body from stdin)
cat <<'EOF' | ghost-kitchen notes set --name dco-check --title "DCO Check" \
  --summary "How we verify DCO" --tag dco --tag ci --content -
Run `git log --format='%(trailers:key=Signed-off-by)'` ...
EOF
# → prints event_id / naddr / coordinate / slug / title

# set (edit — omit --title to carry it forward; published_at preserved)
echo "Updated body." | ghost-kitchen notes set --name dco-check --content -

# get by name (own author resolves directly; cross-author #d query otherwise)
ghost-kitchen notes get --name dco-check | jq .
ghost-kitchen notes get --name dco-check --content-only

# get by naddr (exact coordinate; paste the naddr from a set/get above)
ghost-kitchen notes get --naddr "$NADDR" | jq .

# ls (own by default; --author all across the team; --tag filters)
ghost-kitchen notes ls | jq .
ghost-kitchen notes ls --tag dco | jq .
ghost-kitchen notes ls --author all --limit 10 | jq .

# rm (NIP-09 a-tag deletion; subsequent get must 404)
ghost-kitchen notes rm --name dco-check
# → prints deleted <coordinate> / deletion <event-id>
ghost-kitchen notes get --name dco-check   # exits non-zero: not found

# rm of a slug you never published → NotFound, no kind:5 emitted
ghost-kitchen notes rm --name does-not-exist   # exits non-zero
```

### 6.13 Gateway Delegation and Paseo Workspaces

These commands need the owner's own key: they refuse a `BUZZ_AUTH_TAG`
(NIP-OA agent) identity, except `paseo workspace list`, `paseo inbox`,
`paseo replies` and `paseo speakers`.
`paseo setup`, `paseo pairing`, and `paseo import-team` talk to the staging
Sandbox manager and cannot run against a local relay; see
[developer onboarding](../../voltage/onboarding.md).

```bash
# gateway grant / list / revoke — use a second generated key as the gateway
GATEWAY=<public key from a second generate-key>
ghost-kitchen gateway grant "$GATEWAY" --expires 24h | jq .
ghost-kitchen gateway list | jq .
ghost-kitchen gateway grant "$MY_PUBKEY" 2>&1; echo "exit: $?"
# Expected: exit 1 — the gateway must be a separate key
ghost-kitchen gateway grant "$GATEWAY" --expires 91d 2>&1; echo "exit: $?"
# Expected: exit 1 — maximum 90d

# paseo workspace create — slug derived from --name; also adds your live
# gateways to the channel. Warns on stderr that the metadata is community-readable.
ghost-kitchen paseo workspace create --name "CLI Test" --channel "$CHANNEL_ID" \
  --source https://github.com/example/repo | jq .
# Expected: {"event_id":"...","accepted":true,...,"slug":"cli-test","warnings":[...]}
ghost-kitchen paseo workspace list | jq .
ghost-kitchen paseo workspace update --slug cli-test --name "CLI Test Renamed" | jq .
ghost-kitchen paseo workspace update --slug cli-test 2>&1; echo "exit: $?"
# Expected: exit 1 — update requires at least one change

# paseo inbox — one JSON line per workspace thread that mentions you or your agents
ghost-kitchen paseo inbox --owner "$MY_PUBKEY"
ghost-kitchen paseo inbox --owner "$MY_PUBKEY" read "$EVENT_ID"

# paseo replies — prints "connected", then one line per new reply until interrupted
ghost-kitchen paseo replies --channel "$CHANNEL_ID" --root "$EVENT_ID"

ghost-kitchen paseo workspace delete --slug cli-test | jq .
ghost-kitchen gateway revoke "$GATEWAY" | jq .
```

---

## 7. Error Path Testing

Verify the CLI produces correct JSON on stderr and correct exit codes.

```bash
# Exit 1: Invalid UUID
ghost-kitchen channels get --channel "not-a-uuid" 2>&1; echo "exit: $?"
# stderr: {"error":"user_error","message":"invalid UUID: not-a-uuid"}
# exit: 1

# Exit 1: Invalid hex64
ghost-kitchen messages delete --event "not-hex" 2>&1; echo "exit: $?"
# stderr: {"error":"user_error","message":"must be a 64-character hex string: not-hex"}
# exit: 1

# Exit 1: Invalid --type value (clap validates the enum — multi-line error)
ghost-kitchen channels create --name x --type invalid --visibility open 2>&1; echo "exit: $?"
# stderr: {"error":"user_error","message":"error: invalid value 'invalid' for '--type <CHANNEL_TYPE>'\n  [possible values: stream, forum]\n..."}
# exit: 1

# Exit 1: Invalid --direction value
ghost-kitchen messages vote --event "$(printf '0%.0s' {1..64})" \
  --direction sideways 2>&1; echo "exit: $?"
# exit: 1

# Exit 1: Empty body guard
ghost-kitchen users set-profile 2>&1; echo "exit: $?"
# exit: 1 (at least one field required)

# Exit 3: No auth configured
env -u BUZZ_PRIVATE_KEY \
  cargo run -p buzz-cli -- channels list 2>&1; echo "exit: $?"
# stderr: {"error":"auth_error","message":"auth error: BUZZ_PRIVATE_KEY is required (use --private-key or set env var)"}
# exit: 3

# Not-found returns null, not an error (exit 0)
ghost-kitchen channels get --channel "00000000-0000-0000-0000-000000000000"
# stdout: null
# exit: 0
```

---

## 8. Auth Testing

Test authentication.

```bash
# Private key (BUZZ_PRIVATE_KEY)
BUZZ_PRIVATE_KEY="nsec1..." ghost-kitchen channels list | jq .
# Should succeed

# No auth → exit 3
env -u BUZZ_PRIVATE_KEY \
  cargo run -p buzz-cli -- channels list 2>&1; echo "exit: $?"
# stderr: {"error":"auth_error","message":"auth error: BUZZ_PRIVATE_KEY is required (use --private-key or set env var)"}
# exit: 3
```

---

## 9. Cleanup

```bash
# Delete test channels
ghost-kitchen channels delete --channel "$CHANNEL_ID" | jq .
ghost-kitchen channels delete --channel "$FORUM_ID" | jq .
```

---

## 10. Checklist

| # | Command | Tested | Notes |
|---|---------|:------:|-------|
| 1 | `messages send` | ☐ | Basic, reply, broadcast, mentions, stdin |
| 2 | `messages send-diff` | ☐ | Stdin, metadata, branch/PR |
| 3 | `messages edit` | ☐ | |
| 4 | `messages delete` | ☐ | |
| 5 | `messages get` | ☐ | With limit |
| 6 | `messages thread` | ☐ | |
| 7 | `messages search` | ☐ | With limit |
| 8 | `messages vote` | ☐ | Up and down |
| 9 | `channels list` | ☐ | With visibility, member |
| 10 | `channels get` | ☐ | |
| 11 | `channels create` | ☐ | Stream and forum |
| 12 | `channels update` | ☐ | |
| 13 | `channels topic` | ☐ | |
| 14 | `channels purpose` | ☐ | |
| 15 | `channels join` | ☐ | |
| 16 | `channels leave` | ☐ | |
| 17 | `channels archive` | ☐ | Needs channel owner or admin |
| 18 | `channels unarchive` | ☐ | Needs channel owner or admin |
| 19 | `channels delete` | ☐ | Needs channel owner or admin |
| 20 | `channels members` | ☐ | |
| 21 | `channels add-member` | ☐ | Needs channel owner or admin |
| 22 | `channels remove-member` | ☐ | Needs channel owner or admin |
| 23 | `canvas get` | ☐ | |
| 24 | `canvas set` | ☐ | Direct and stdin |
| 25 | `reactions add` | ☐ | |
| 26 | `reactions remove` | ☐ | |
| 27 | `reactions get` | ☐ | |
| 28 | `dms list` | ☐ | |
| 29 | `dms open` | ☐ | |
| 30 | `dms add-member` | ☐ | |
| 31 | `users get` | ☐ | Self, single, batch |
| 32 | `users set-profile` | ☐ | |
| 33 | `users presence` | ☐ | |
| 34 | `users set-presence` | ☐ | online, away, offline |
| 35 | `workflows list` | ☐ | |
| 36 | `workflows create` | ☐ | |
| 37 | `workflows update` | ☐ | |
| 38 | `workflows delete` | ☐ | |
| 39 | `workflows trigger` | ☐ | |
| 40 | `workflows runs` | ☐ | |
| 41 | `workflows get` | ☐ | |
| 42 | `workflows approve` | ☐ | Validation only (needs approval gate); bare = approve, `--approved false` = deny |
| 43 | `feed get` | ☐ | |
| 44 | `social publish` | ☐ | |
| 45 | `social set-contacts` | ☐ | |
| 46 | `social event` | ☐ | |
| 47 | `social notes` | ☐ | |
| 48 | `social contacts` | ☐ | |
| 49 | `repos create` | ☐ | |
| 50 | `repos get` | ☐ | |
| 51 | `repos list` | ☐ | |
| 52 | `repos protect list` | ☐ | Empty/populated rules; unknown rules visible; malformed rule reported in validation_error |
| 53 | `repos protect set` | ☐ | Create and replace complete exact-ref rule; verify metadata is preserved |
| 54 | `repos protect remove` | ☐ | Remove exact ref; missing rule → NotFound |
| 55 | `upload file` | ☐ | |
| 56 | `pack validate` | ☐ | Local, no relay |
| 57 | `pack inspect` | ☐ | Local, no relay |
| 58 | `notes set` | ☐ | First publish, edit/carry, --clear-tags, ambiguity, empty-stdin guard |
| 59 | `notes get` | ☐ | By name, by naddr, --content-only, cross-author, ambiguous → exit 1 |
| 60 | `notes ls` | ☐ | Own, --author all, --tag, --limit |
| 61 | `notes rm` | ☐ | Delete→get 404, double-delete idempotent, missing slug → NotFound |
| 62 | `users set-status` | ☐ | Text+emoji, text only, emoji-only (`--text ""`), `--clear`, `--clear` + `--text` → exit 1 |
| 63 | `gateway grant` / `list` / `revoke` | ☐ | Separate key, `--expires` ≤ 90d |
| 64 | `paseo workspace create` / `list` / `update` / `delete` | ☐ | Derived slug, update without change → exit 1 |
| 65 | `paseo inbox` | ☐ | Snapshot and `read` |
| 66 | `paseo replies` | ☐ | `connected`, then a line for a reply sent from another terminal |

## GitHub PR snapshots

In a Sandbox, call the built `buzz` through the Codex shell tool.

```bash
ghost-kitchen pr-snapshot --repo voltagecloud/ghost-kitchen 123 456 789
```

The command returns one compact JSON object. Supply up to eight PR numbers.
The command sorts and deduplicates the numbers. Compare the
`comparison_key` between polls to detect changes in the reported fields.

The snapshot includes the PR state, draft flag, review decision, head SHA,
and links to the PR and its checks. CI evidence applies to the returned
head SHA. The command returns `inaccessible` if GitHub supplies CI for
a different commit.

- `observed_ci` reports GitHub's rollup and any available check counts.
- `required_checks` summarizes checks GitHub identifies as required among
  reported contexts. If permissions or the 50-context limit leave coverage
  incomplete, `incomplete: true` marks the partial result. A confirmed required
  failure still returns `failed` with partial counts. Other incomplete results
  return `inaccessible`. A required check that GitHub has yet to report can be
  absent from the contexts.
- `missing` means GitHub reported no evidence. `inaccessible` means the
  command could not establish the result. Both can occur in a mixed snapshot
  with exit code zero. A request-level failure returns `request_error` in
  the snapshot and exits nonzero. Check each PR's status before acting.

The command uses the existing authenticated GitHub CLI for one read-only
GraphQL request. It does not connect to the Buzz relay or return log bodies.

Use the signal output when a caller wants to act only on PR or CI changes.

```sh
ghost-kitchen pr-snapshot --repo voltagecloud/ghost-kitchen --signal 370
ghost-kitchen pr-snapshot --repo voltagecloud/ghost-kitchen --signal 370 --previous "$previous_signal_key"
```

Save the emitted `signal_key` for that repository and PR set. The first read
returns `baseline`. Identical evidence returns `unchanged`. A different head,
review decision, PR state, or CI rollup returns `changed`. If a PR or its CI
evidence is missing or inaccessible, the command returns `unavailable` and
lists the affected PRs. Keep the previous baseline in that case. A signal key
for a different repository or PR set is an input error.

An authenticated event handler can publish material changes in an existing
Buzz thread. Use its configured relay signer and a persistent directory
with access limited to the handler.

```sh
ghost-kitchen pr-snapshot --repo voltagecloud/ghost-kitchen --signal 370 \
  --signal-state "$state_dir/buzz-370.json" \
  --notify-channel "$channel" --notify-thread "$thread" --notify-agent "$agent"
```

The first complete read seeds the baseline. On a material change the
command signs a thread reply and saves it before publishing. If publication
is interrupted, the next invocation checks for the same signed event and
resumes delivery. The relay rejects events more than 15 minutes old, so a
saved reply that never reached the relay and is older than that is signed
again with the same content and tags before the retry. An unavailable
snapshot retains the last complete baseline. Configure the caller to invoke
the command on its approved GitHub event path.

Before it signs or resends a reply, the command checks that the destination
is a stream thread root in the notification channel and that the relay-signed
roster lists the agent as a posting member. A forum post is rejected because
forum comments do not wake agents. A missing member is an input error, and the
saved reply stays pending until the agent can receive it or the evidence
changes.

## Project thread signals

Read a thread in a project home channel with the authenticated CLI:

```sh
ghost-kitchen projects thread-signal --channel "$project_channel" --thread "$source_root"
ghost-kitchen projects thread-signal --channel "$project_channel" --thread "$source_root" \
  --previous "$signal_key"
```

Save the key only after a complete read. The command reports an unavailable
signal if it cannot establish the project binding or reach the thread root,
or if the complete reply set exceeds 1,000 events.

For notifications, replace `--previous` with `--state-file "$state_file"`
and supply `--notify-thread "$other_root" --notify-agent "$agent"`. The
destination is a separate thread in the same project channel. The message
contains a link to the source thread. The outbox stores the signed notification
before publishing so a retry can recover the same event.

## Return a worker outcome from a handoff

Use a fixture or an authorized worker pool. Start a handoff for a build of a
published commit. In the receiving agent's Sandbox, run:

```sh
job_id="job-$(python3 -c 'import uuid; print(uuid.uuid4().hex)')"
buzz-subagent job submit --id "$job_id" --repo https://github.com/voltagecloud/ghost-kitchen \
  --revision "$published_sha" -- cargo test -p buzz-acp
ghost-kitchen agents return --from "$handoff_event_id" --job "$job_id"
```

The return command reports a usage error while the job is pending. Once the
job has an outcome, repeat the return command. The signed thread message
has the job ID, state, and tested SHA when available. It carries no raw
output. If the requesting agent has a turn in progress, its normal
completion queue delivers this result when the turn ends. Use `--urgent`
only when the result should follow the target's interrupt policy.

The return is signed by the returning agent, not by the worker. A peer can
send the same text with `--message`, so the receiver must treat a `--job`
return as that peer's claim, not as CI evidence. To rely on the result, check
the commit's hosted CI or run the job yourself.

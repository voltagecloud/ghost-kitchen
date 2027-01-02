# Remote developer agent image

Run the Ghost Kitchen harness and developer tools inside a Kubernetes [Agent Sandbox](https://agent-sandbox.sigs.k8s.io/docs/sandbox/custom_sandbox/image/).
Each developer supplies their own accounts at runtime.

The image contains Codex and Claude ACP adapters, Rust, Node, Go, Python, Git, GitHub CLI, `via`, `kubectl`, and SQL clients.
It also contains the Antigravity CLI (`agy` 1.6.5), whose `agy acp` server runs Gemini workers. `install-agy.sh` pins Google's release by SHA-512 for each architecture, and the paseo-daemon image installs the same release. The binary is root-owned, so its background updater cannot replace it.
For the `rust-crap-score` engineering skill, it also has `cargo-llvm-cov` 0.8.5 (checksum-pinned release), `knots` 1.16.0 (built from crates.io with its published lockfile), and the toolchain's `llvm-tools-preview` component. The skill rejects other versions.
For browser tests and the `walkthrough-video` skill, it also contains Chromium's system libraries, Playwright `1.66.1` in `/opt/playwright` (`/usr/local/bin/playwright` on `PATH`), pre-baked Chromium binaries (including headless shell) in `/opt/playwright-browsers` (`PLAYWRIGHT_BROWSERS_PATH`), ffmpeg, and Piper with two voices in `/opt/walkthrough-video` (`WALKTHROUGH_CACHE`).
All of these live outside `/home/agent` as root-owned, read-only paths, so repositories without `playwright` in `package.json` can run Playwright and Chromium completely offline (CLI via `playwright`, or programmatically via `/opt/playwright/node_modules/playwright`).
Launch Chromium with `chromium.launch({ chromiumSandbox: true })`. Playwright's default launch and screenshot CLI can disable the sandbox. Report a missing user namespace instead of bypassing the sandbox.
For frontend-turbo, run `bash scripts/dev-setup.sh` from the checkout in a fresh session. It uses the installed `mkcert` and `certutil` to configure local HTTPS in the current user's NSS database. Run `buzz-browser-check` and `buzz-browser-check packages/admin/.etc` as that user before testing. Both must pass with normal certificate verification. Keep all private keys out of git and logs.
If a target repository pins a different Playwright version, set `PLAYWRIGHT_BROWSERS_PATH` to a writable scratch directory and run `npx playwright install chromium` there at runtime — the required OS libraries are already installed.
Ghost Kitchen selects the runtime, model, persona, and arguments for each session.
The image builds the Ghost Kitchen source of the commit it is built from; npm dependencies use the committed lockfile.

## Long-running commands

For cold builds and test suites, request `timeout_ms=1200000` on the `buzz-dev-mcp` shell.
Shorter explicit timeouts still apply. The default is two minutes and the maximum is twenty.
The result reports the effective `timeout_ms` and whether the shell timed out.

The image patches the pinned Codex ACP adapter when it translates the harness's
per-session `buzz-dev-mcp` entry into Codex configuration. Its `tool_timeout_sec`
is 1260, leaving one minute after the shell cap for cleanup and returning output.
The harness idle timeout defaults to 1500 seconds. When upgrading the adapter,
check that a shell call lasting over 300 seconds returns its result through Codex.

## Build and test

The build context is the repository root. `Dockerfile.dockerignore` next to the Dockerfile selects it.
From the repository root:

```bash
sh voltage/images/buzz-agent/select-skills.sh --none /tmp/engineering-skills
docker build --platform linux/amd64 -f voltage/images/buzz-agent/Dockerfile \
  --build-context engineering-skills=/tmp/engineering-skills -t buzz-agent:local .
cd voltage/images/buzz-agent
bash test-image.sh buzz-agent:local
bash test-harness.sh buzz-agent:local
bash test-walkthrough.sh buzz-agent:local
python3 -O test-native-agent.py buzz-agent:local
python3 test-policy.py buzz-agent:local
python3 test-accounts.py buzz-agent:local
python3 test-gitleaks.py buzz-agent:local
python3 test-checkpoint.py buzz-agent:local
python3 test-checkpoint-shallow.py buzz-agent:local
python3 test-checkpoint-storage.py buzz-agent:local
python3 test-restore.py buzz-agent:local
python3 test-gate.py buzz-agent:local
python3 test-worker.py buzz-agent:local
python3 test-cache.py buzz-agent:local
python3 -O test-profile.py buzz-agent:local
python3 test-cluster.py buzz-agent:local
python3 test-skills.py buzz-agent:local
python3 test-environment.py buzz-agent:local
```

To build with the engineering skills, replace `--none` with a local checkout:
`sh voltage/images/buzz-agent/select-skills.sh ../engineering-skills /tmp/engineering-skills`.

`test-image.sh` also runs `test-review.py`; run the Python script directly for focused review checks.
These checks use synthetic tasks and accounts. Live GitHub, signing, `via`, cache, and staging behavior require end-to-end validation.
Run the bundled Rust suites with `docker build --platform linux/amd64 --target package-checks -f voltage/images/buzz-agent/Dockerfile .`.
Build and test `linux/arm64` on an arm64 host.

## Sandbox contract

The Sandbox starts Ghost Kitchen ACP with a short guide. The full Ghost Kitchen procedures are available in `/etc/buzz-agent/buzz-reference.md`. Explicit base prompt settings take precedence. Agent handoffs carry the objective, constraints, evidence and result.

Use an immutable registry digest in `spec.podTemplate.spec.containers[].image`.
Mount a disk-backed workspace at `/home/agent`; configure resource bounds and a shutdown grace period in the Pod template.
Set `BUZZ_ACP_ACTIVITY_LOG=true` to emit tool and lifecycle records for external Alloy collection.
Alloy retains sanitized events in Loki; workspace deletion must not delete the collected history.

The provider supplies `BUZZ_SANDBOX_POD_UID` through the downward API and binds its Secret to `BUZZ_SANDBOX_INITIAL_POD_UID`.
If these UIDs differ, the entrypoint refuses startup. A replacement Pod requires explicit workspace recovery.
New sessions load the developer's current account profile.
Checkpoints use the developer's S3 prefix and service account from Terraform.
The harness stops adapter processes before invoking `buzz-agent-checkpoint save`, including cancellation during startup.
Each full snapshot records shallow Git boundaries and validates its bundle in an independent repository before upload.
Full-snapshot restore preserves these boundaries, local branches, tags, and remote-tracking refs without contacting the forge.
For older full snapshots without boundary metadata, restore reconstructs missing parent boundaries and then runs `git fsck`.
Missing trees, missing blobs, and other integrity failures stop recovery and remove the staged destination.
Full snapshots retain manifest version 1. Older images restore complete histories, but cannot restore shallow bundles.
Publish and promote the updated agent image before recovering a session with shallow repositories.
A failed final save is quarantined (below). Only if the quarantine also fails does the reaper hold the Sandbox for 24 hours; do not delete its workspace then.

**Quarantine.** When the final save on stop fails, the harness runs `buzz-agent-checkpoint quarantine` (90-second limit).
It packs the workspace like a save, but runs no secret scan and validates no bundle, and stores it as `<prefix><session>/quarantine/<uuid>.tar.gz`.
Excluded paths (private runtime files, `.env*`, and the credential names in `PRIVATE_NAMES`) stay out. A credential the agent wrote into other files is kept.
A repository without a usable origin is saved whole. One whose HEAD has no commit (a new `git init`, an orphan checkout) keeps its other branches, its latest stash, and every file, unstaged.
Restoring a repository without a usable origin clears the origin URL but keeps its remote-tracking refs.
If restore refuses a quarantined repository's saved history (for example a replace ref or a commit that fails `git fsck`), it restores that repository's files on its branch with no commits and keeps the history at `.git/quarantined-history.bundle`. The other repositories restore normally, and `restore-once` reports the count as `history_refused`.
The harness still exits non-zero, writes no termination receipt, and reports `checkpoint_quarantined` or `checkpoint_quarantine_failed` in activity.
The Pod's `emptyDir` lives only as long as its node: spot interruptions and autoscaler scale-down remove it within minutes. The quarantine archive is the copy that survives.
A checkpoint holds at most 256 MiB of source and 50,000 files.
It also carries the harness's handoff-return claims, `.buzz/handoff-returns/<agent hex>.json` (at most 16 files of 1 MiB each, secret-scanned like source), so a restored deny-only gate still drops a return to a handoff it already claimed. A restore of the previous session's final save (`BUZZ_CHECKPOINT_RESTORE_SOURCE` is `receipt` or `quarantine`) keeps full coverage. Any other restore, including one with no source, may predate a lost session's claims, so its first start refuses a return to any unclaimed handoff sent before it, with a `Return outcome unknown` notice that links the handoff. Lock files, temporary files and the rest of `.buzz` stay behind. An image that does not carry them leaves the store missing, and the harness then refuses a return to any handoff sent before it started.
A repository whose HTTPS `origin` shares a branch tip with it, as `git ls-remote` reports at save time, is saved against origin: only commits beyond origin's branches, changed and untracked files, deletions, local branches, and tags origin lacks (annotated tag objects by content).
The save asks every origin at once, using the normalized URL and global Git configuration that restore uses, with one 20-second deadline for all of them.
Its restore clones `origin` with the Sandbox's GitHub credential, so pushed content of any size does not count against the budget.
The bundle holds only what the agent owns: HEAD, local branches, the stash, and tags origin lacks, beyond origin's branch tips.
If a branch the checkpoint builds on was deleted or force-pushed after the save, restore fetches its commit from origin by name, which GitHub still serves; restore fails only if origin no longer has the commit.
Any other repository (no remote, an SSH origin, origin unreachable in time, or nothing pushed) is saved whole: full history and every file.
A checkpoint without an origin-based repository keeps manifest version 1, which older images restore.
Origin-based snapshots do not save Git notes (`refs/notes`) or stash entries other than the latest.

Explicit checkpoint recovery sets `BUZZ_CHECKPOINT_RESTORE_KEY` in the launch Secret; it is empty otherwise.
After the developer profile bootstrap and before the harness starts, the entrypoint runs `buzz-agent-checkpoint restore-once`.
The key must be under the developer's `BUZZ_CHECKPOINT_PREFIX`. A failed restore stops startup; the harness never starts with an empty workspace.
A key under a session's `quarantine/` prefix restores without the restore-time secret scan, which would refuse it again. The key decides this, not the archive's manifest.
The restore moves repositories into `/home/agent` without overwriting existing paths, places the harness's claim files file by file (an identical file is kept, a different one stops the restore), then writes `.config/buzz-agent/checkpoint-restored.json`.
A container restart with that marker skips the restore and keeps newer edits.
After a successful save, the harness writes `{"version":1,"checkpoint":"<key>"}` to `/dev/termination-log` for the reaper.

In an isolated Order Up job, leave independent review to Order Up. The tools
container has no provider login. Local review exits before starting a provider.

In other sessions, `buzz-subagent review` runs an independent static review of committed local work without publishing it.
Quality, security, and independent roles use fresh Codex or Claude sessions in separate checkouts.
Codex uses bounded MCP file reads, disables shell tools, and retains read-only sandbox enforcement.
Claude exposes only `Read`, `Grep`, and `Glob`, with external MCP servers disabled.
The supervisor bounds runtime and captured output, and reaps detached descendants on every exit path.
Reviews reject changed source revisions, dirty worktrees, malformed results, and contradictory verdicts.
A per-session lock permits one review at a time; reviews need no Kubernetes token or additional Pod.
See [the agent guide](subagents.md) for commands and exit statuses.

Implementation sub-agents run as short-lived worker Sandboxes, each in its own Pod, so one busy or failing worker does not stop the others.
An orchestrating session with the Ghost Kitchen `subagent_token` Pod option gets `buzz-subagent` credentials at `/var/run/secrets/buzz-subagents`; `buzz-agent-profile run` then links `/etc/buzz-agent/subagents.md` from the Claude Code and Codex global instructions.
`buzz-subagent spawn` creates a SandboxClaim against the developer's `agent-worker` pool with `BUZZ_WORKER_*` variables; `list`, `status`, `wait`, `result`, and `cancel` follow it.
A worker runs `buzz-agent-profile work`: the same profile bootstrap, then `buzz-agent-worker`, which clones the repository, works on `worker/<task>` from the base branch with Claude Code or Codex non-interactively, commits any remaining edits, pushes the branch, writes `<developer>/workers/<task>/result.json`, and exits with the runtime's status.
Worker activity records carry metadata only, not the focus or runtime output.
Headless Codex workers store diagnostics in `/home/agent/.codex-logs/private`. The optional memory volume lasts for the life of the Pod.
Worker lifetimes must be at least three minutes, including two minutes reserved for publishing results.
The runner retains only the final 4,000 output characters and stops the runtime process group before inspecting the checkout.
Timeouts return 124; SIGTERM returns 143 after stopping the runtime's children.
Result reads distinguish missing results from AWS permission or connection failures.

The image includes Debian's `bubblewrap` (`/usr/bin/bwrap`, without the setuid bit), so build jobs can run a checkout command in separate user, mount, PID, and network namespaces.
Bubblewrap works only where the worker Pod permits unprivileged user namespaces and an unmasked `/proc`.
The staging worker template in the infrastructure configuration enables this; interactive session Pods keep the default restricted profile, where `bwrap` fails to create namespaces.

### Build and test jobs

A thread-bound Sandbox can wake on a terminal result when the submission
includes `--wake-from` with the event ID of the request that authorized the
job. The request must be an event of the current turn: the harness records
each turn's events before the prompt starts, and `job submit` stores the
harness's turn nonce with the job. A retry from a later turn replays the
recorded binding. The harness checks that request, its turn, and the thread
before publishing the signed completion and again before starting a turn. A
busy recipient receives the completion after its current turn ends.

On Linux the harness watches the inbox for new job requests and queue receipts.
While a request is outstanding, it also retries remote status checks because
worker results can arrive without a local file change.

A registered wake holds idle shutdown until the completion is queued, or until
five minutes after the wake deadline (worker shutdown plus two minutes). This
hold stays on while job status or the inbox is unreadable. A missing worker
outcome (`lost` or `unknown`) does not wake the recipient before the deadline,
so a late outcome record can still arrive. After the deadline, the unresolved
state is the wake. Once a wake is queued, its request and signed event are
deleted; the newest 64 queue and ACP receipts stay for `job status`.
A wake that is not queued by the end of that hold, for example because its
source lost access, is retired: the harness stops polling it, and `job status`
reports `wake_delivery: expired`. Read the outcome there; no wake follows.

A queued wake is checked again before its turn starts. If the relay cannot
answer that check, the wake stays queued and is retried. A wake is delivered at
most once: if its prompt fails after dispatch (the agent exits, or an idle or
hard timeout), it is not requeued, and `job status` reports
`wake_delivery: outcome_unknown`. A turn the harness interrupts for a new
message keeps the wake in its merged re-prompt. When that re-prompt finishes,
the wake is `acknowledged`. With interrupt framing, the new message supersedes
the interrupted request, so `acknowledged` means the result was shown to the
agent, not that the agent acted on it.

Use `buzz-subagent job` from the normal agent shell. Submit the trusted
`voltagecloud/ghost-kitchen` repository at a full commit SHA. Reuse the job ID if a
submission acknowledgement is lost.

```sh
job_id="job-$(python3 -c 'import uuid; print(uuid.uuid4().hex)')"
buzz-subagent job submit --id "$job_id" --repo https://github.com/voltagecloud/ghost-kitchen \
  --revision "$published_sha" --wake-from "$request_event_id" -- git diff --check HEAD^ HEAD
buzz-subagent job status "$job_id"
```

Omit `--wake-from` for a job that you will inspect or return manually. Use
`buzz-subagent job cancel "$job_id"` to record cancellation before deleting its
claim. A missing worker outcome can report `lost` or `unknown`. If the ACP
request has no durable acknowledgement, status reports
`wake_delivery: outcome_unknown` once a wake was reserved. Check the prior
recipient turn before asking for another wake.

The worker checks durable admission before cloning and takes a
`buzz-heavy` slot before execution. The command runs in a private namespace
with the checkout and image tools mounted, and no network. It cannot create
nested user namespaces. Of `/etc`, only `/etc/alternatives` is mounted, so
Debian's `cc`, `c++`, `awk` and similar symlinks resolve. Jobs require an
image and worker kernel that support this namespace. If the checkout has
`Cargo.toml` and `Cargo.lock`, the worker first runs `cargo fetch --locked`
without credentials, from outside the checkout, into a per-job Cargo home. It
mounts the fetched registry and Git dependencies read-only and sets
`CARGO_NET_OFFLINE=true`. A failed fetch is `unavailable` with no tested
revision. Cargo commands also need the checkout's pinned toolchain in the
image; the preflight runs `cargo -V` offline and reports `unavailable` if it
is missing. Other package managers get no prefetch, so their inputs must
already be in the checkout.
The controller keeps the output tail in `work/<job-id>/job.log` and records
the tested revision when execution is established. Bubblewrap reports through
`--json-status-fd` whether it executed the command. If it did not, the outcome
is `unavailable` with no tested revision or exit code, even if Bubblewrap
exited 1. A command exit of 126 or 127 is `failed`. The outcome's `log` field
is `retained`, `truncated` (only the final 16,000 bytes), or `none` (no log
was written).

Run `python3 voltage/images/buzz-agent/test-job.py` for local protocol
fixtures. `test-image.sh` runs the same fixtures inside the image in CI. The
real Bubblewrap test skips there, because Docker denies nested user
namespaces. Set `BUZZ_REQUIRE_ISOLATION_TEST=1` on a worker with Bubblewrap,
so it fails instead of skipping, to verify the command cannot read controller
fixtures during execution.

Heavy jobs share each worker through a node-local gate. `/opt/buzz-heavy/bin` is first on `PATH`; its `cargo` and `go` wrappers run compiling commands (`build`, `check`, `clippy`, `test`, `run`, and similar) through `buzz-heavy`, which holds one of the node's slots while the command runs.
Other heavy commands, such as browser test suites, can use `buzz-heavy -- <command>` directly. Nested calls reuse the outer slot.
The gate is the same image run as `buzz-agent-gate` by a DaemonSet on agent workers when `BUZZ_HEAVY_GATE=host:port` is set. It defaults to off. Unless
`BUZZ_HEAVY_SLOTS` is set, each node admits one slot per 8 CPUs and 12 GiB
after reserving 3 GiB, with at least one slot. The Cargo wrapper respects
`CARGO_BUILD_JOBS`. Otherwise it uses CPU affinity and cgroup v2 quota, with
one job per 2 GiB after reserving 1 GiB and a minimum of one job.
A slot is released when its connection closes, including when the job crashes. If the gate is unreachable, the command runs without admission and prints a warning.

After the entrypoint verifies the Kubernetes Sandbox Pod binding, it uses
`BUZZ_ACP_AGENT_COMMAND` to default `BUZZ_ACP_PERMISSION_MODE` to
`agent-full-access` for Codex and `bypassPermissions` for Claude.
An explicit mode takes precedence. The harness negotiates the mode when it
creates a session. If the requested mode is `agent-full-access`, Codex must
advertise and confirm it before the harness sends a prompt.
Claude can still enforce managed permission settings and explicit tool rules.

### Private job timing

Job timing is off by default. A trusted launcher can dedicate a bound developer
harness to one job attempt and supply `BUZZ_JOB_EVENT_SOCKET`,
`BUZZ_JOB_EVENT_SCOPE`, and either direct HTTP ingest settings or a signed
[NIP-JE](../../../docs/nips/NIP-JE.md) grant.

- `BUZZ_JOB_EVENT_SOCKET` is an absolute path ending in `.sock` in a private
  directory owned by the harness user (`0700`). Managed Kubernetes Sandboxes
  back `/run/buzz-job` with a Pod-local in-memory `emptyDir` (`medium: Memory`,
  `sizeLimit: 4Mi`) mounted only on `agent` (UID `10001`), never on `tools`
  (UID `10002`). On startup, `buzz-acp` creates `/run/buzz-job/private`
  (`0700`, clearing any `fsGroup` setgid bit) without pre-seeding, per-attempt
  PVCs, `seed-job-*` Pods, or `check-job-journal` initContainers.
- `BUZZ_JOB_EVENT_SCOPE` is a JSON object with opaque string IDs `kitchen`,
  `run`, `session`, `attempt`, and `project`.
- **Direct HTTP ingest (preferred for Order Up):** Set `BUZZ_JOB_EVENT_INGEST_URL`
  and `BUZZ_JOB_EVENT_INGEST_TOKEN_FILE` (`/run/buzz-job-ingest/token`, mounted
  mode `0400` from a per-Sandbox owner-referenced Secret on `agent` UID `10001`
  only), plus optional `BUZZ_JOB_EVENT_REPOSITORY`. `buzz-acp` posts JSON batches
  directly to Order Up's `POST /api/v1/job-events` with `Authorization: Bearer`
  and exponential backoff (`1s` to `30s`), bypassing `Op::JobBind`,
  `job-bind-*` Secrets, mention-launch, and `buzz-job-receiver`.
- **Nostr relay path:** Leave `BUZZ_JOB_EVENT_INGEST_URL` unset and supply
  `BUZZ_JOB_EVENT_GRANT` (plus optional `BUZZ_JOB_EVENT_OWNER` for a controller
  key separate from the chat owner). The harness publishes signed NIP-JE events
  to the relay and retires each entry only on a matching signed owner receipt.
  This is a launch-time choice: when the ingest URL is set, failed HTTP
  deliveries are retried over HTTP and never sent through the relay.

Reserve all `BUZZ_JOB_EVENT_*` settings against caller overrides. Keep signing
keys and ingest tokens out of `tools` and helper subprocesses.

The harness validates the grant or token file fail-closed at startup. It accepts
one newline-terminated JSON body (up to 512 bytes) per Unix stream followed by
write shutdown. Its `OK` line confirms a durable local enqueue (`0600` outbox
files even under `umask 002`). On shutdown, `buzz-acp` drains pending outbox
observations and unlinks `submit.sock`.

For local tools the bound harness passes only the socket path through the Ghost Kitchen MCP server's
private environment file so the shell can report even when the adapter clears
its environment. Keep the scope, grant, ingest settings, and controller public
key in the harness.

A separately provisioned worker needs
a local producer sharing that socket with its supervisor. Keep the isolated
command offline and never mount the socket into its checkout. The wrappers
report the outer invocation after releasing admission. A gate bypass counts
as observed time, a granted slot as managed time. No idle time is inferred
from wait time. Abrupt termination before enqueue or an unavailable socket
can leave gaps. Treat these as agent observations, never verification evidence.

## Developer accounts

Each developer enrolls one profile with `buzz paseo setup`, through the Sandbox manager over the relay. Every one of their Sandboxes and workers loads it.
Two profile sources are supported:

- **Projected profile Secret (fast boot):** Set `pod_options.profile_secret_name`
  so Kubernetes mounts the profile Secret read-only (`defaultMode: 0o400`) at
  `/run/buzz-profile/profile.json` exclusively on `agent` (UID `10001`, never
  `tools`) and sets `BUZZ_DEVELOPER_PROFILE_FILE=/run/buzz-profile/profile.json`.
  `profile.py` reads and validates the file fail-closed (`O_NOFOLLOW`, regular
  file, mode `& 0o077 == 0`) with zero `aws` CLI subprocess fork.
- **AWS Secrets Manager (fallback):** Terraform creates the empty Secrets Manager
  secret per developer; the manager writes it, and the developer's
  `agent-workspace` and `agent-worker` service accounts read its exact ARN via
  `BUZZ_DEVELOPER_PROFILE_ARN`.

The manager sets `BUZZ_DEVELOPER_ID`, `BUZZ_DEVELOPER_PROFILE_ARN` (or the
projected `BUZZ_DEVELOPER_PROFILE_FILE`), `BUZZ_CHECKPOINT_BUCKET`, and
`BUZZ_CHECKPOINT_PREFIX` (`<id>/`) in each launch from its developer config,
replacing any value the request sends, and fills in the profile's `developer`
from the signing owner's entry.
[profile.example.json](profile.example.json) shows the stored shape.

On profile-backed Sandboxes, `entrypoint.sh` execs `buzz-agent-profile run`,
which runs `tool-isolation.py` in-process after stripping `BUZZ_JOB_EVENT_*`
(eliminating a redundant Python interpreter startup).
The bootstrap checks the profile against Ghost Kitchen's verified owner, then
uses `buzz_env.py` to write Git identity, GitHub, via, the agent signing key,
and the vault's Depot credential atomically (`0700` directories, `0600` files)
under `/home/agent-provider/.config/buzz-agent` when `BUZZ_TOOLS_SOCKET` is set
(or `/home/agent/.config/buzz-agent` without isolation).
`buzz_env.py` scopes `umask 0077` strictly to those private writes and restores
`umask 002` before checkpoint restore, skill linking, and `buzz-acp` exec so
`tools` (UID `10002`, `fsGroup: 10001`) can read and write shared workspace files.
Missing profiles, owner mismatches, and unsafe paths refuse startup. A new enrollment takes effect for new sessions; running sessions keep their credentials, so revoke upstream tokens when required.
Credential files are excluded from checkpoints, including quarantines. The image test uses a Secrets Manager emulator.

With named GitHub credentials, the worker selects the owner in this order.

1. An explicit target wins, even in another owner's checkout. Examples include
   `gh pr list --repo example-org/project`, `gh secret list --org example-org`,
   `gh search repos --owner example-org`, a GitHub PR or issue URL,
   `gh repo view example-org/project` and `gh api repos/example-org/project`.
   For `gh pr create --head example-user:branch`, the base repository selects
   the credential. The head identifies the source branch.
2. Without an explicit target, most commands use `GH_REPO=OWNER/REPO`
   when set. Bare `gh repo view` ignores it. Pass `gh repo view OWNER/REPO`
   to override the checkout for that command.
3. For commands that resolve a base repository, the worker reads the
   checkout's `remote.<name>.gh-resolved` setting written by
   `gh repo set-default`. A value of `base` selects that remote's fetch URL.
   An `OWNER/REPO` value selects that repository. Multiple or invalid
   defaults stop dispatch. The worker leaves branch discovery to GitHub CLI.
   In the packaged CLI, `secret` and `variable` use the current remote
   directly when no explicit target or `GH_REPO` is set.
4. Otherwise the GitHub fetch and push URLs must agree on one owner.
   For a fork, set `GH_REPO=example-org/project` to choose the target for
   `gh pr create --fill`, `gh stack merge 42 --squash --yes`,
   `gh api 'repos/{owner}/{repo}/pulls'` or `gh api graphql`. The wrapper
   selects by context for GraphQL and does not inspect query bodies.

The named-credential wrapper does not support `gh repo fork`,
`gh repo set-default` or `gh auth setup-git`. It reads existing repository
defaults. Git authentication is configured by the worker at startup.

The worker refuses conflicting targets in one command, unsupported commands,
unknown flags and ambiguous short options. Split `-dR` into
`--draft -R example-org/project`. For stack operations, a named `--remote`
must agree with the selected repository owner. Stack checkout and link use
the repository in an explicit PR URL.

With named credentials, Git sends each remote's HTTPS path to the helper
and the worker disables GitHub redirects. When the last named grant is
removed, initialization restores earlier Git settings, including repeated
values. The API wrapper accepts HTTPS release asset uploads on
`uploads.github.com` and selects by the owner in the repository path.
A default-only profile keeps
Git's usual redirect behavior and accepts pathless HTTPS credentials for
`github.com`. Both `gh auth status` and `gh auth status --hostname github.com`
use the default in that profile.
The worker refuses `gh auth token` and token display options in all profiles
with enrolled credentials.

`models` accepts these optional credentials:

| Field | Account | Runtime |
| --- | --- | --- |
| `openai_api_key` | OpenAI API billing | `OPENAI_API_KEY`; Codex login through its CLI |
| `codex_access_token` | ChatGPT Business or Enterprise seat | `CODEX_ACCESS_TOKEN` |
| `anthropic_api_key` | Anthropic API billing | `ANTHROPIC_API_KEY` |
| `claude_oauth_token` | Claude subscription seat | `CLAUDE_CODE_OAUTH_TOKEN` |
| `openrouter_api_key` | OpenRouter billing | `OPENROUTER_API_KEY`; `BUZZ_AGENT_PROVIDER=openrouter` unless the agent sets one |

To use both subscriptions in parallel, enroll `codex_access_token` and `claude_oauth_token` together. Neither has a refresh token, so any number of Sandboxes can use them at once.
- **Codex:** a workspace owner allows [Codex access tokens](https://learn.chatgpt.com/docs/enterprise/access-tokens); the developer creates one (`at-…`) at `chatgpt.com/admin/access-tokens`, within the workspace's expiry limit. Re-enroll before it expires.
- **Claude:** run `claude setup-token` on the developer workstation and store the one-year token.

A profile can contain `openai_api_key` or `codex_access_token`, not both: Codex reads the access token first, so mixing them would hide which account runs.
A profile can contain `anthropic_api_key` or `claude_oauth_token`, not both. Claude Code prefers an API key, so mixing them would bill the API silently.
`openrouter_api_key` serves the Ghost Kitchen agent runtime (`buzz-agent`), which can run any OpenRouter model: set the agent's model to an OpenRouter model ID such as `qwen/qwen3-coder`.
For a [routed Codex worker](../../../docs/work-account-routing.md#codex-subscription), the manager selects a workspace token for one Sandbox generation.
The bootstrap requires the packaged adapter and a routed profile without model credentials.
It removes the launch token before running helpers and sets `CODEX_ACCESS_TOKEN` when starting the harness.
An absent token, mixed credentials or a mismatched profile stops the launch.

The bootstrap refuses an inherited `OPENAI_API_KEY`, `CODEX_API_KEY`, `CODEX_ACCESS_TOKEN`, `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN`, `OPENROUTER_API_KEY`, `GEMINI_API_KEY`, `GOOGLE_API_KEY`, or `AGY_ADC_AUTH`.

### Gemini

The `gemini` runtime runs the pinned Antigravity CLI (`agy acp`) under `buzz-acp`. It requires a manager-authorized Gemini work-account launch. Unrouted Sandboxes and standalone subagent claims have no Gemini credential delivery.

- **Storage and delivery:** the manager keeps native Google sign-in in its Kubernetes work-account store and delivers the chosen account through that Sandbox generation's Secret. Sandbox identities can read the AWS developer profile, which contains no Gemini sign-in. Kubernetes diagnostics exclude Secrets.
- **Startup:** the bootstrap consumes the launch credential, runs the pinned `/usr/local/bin/agy` against the fixed `voltage.cloud` domain, and refuses Gemini startup if the credential is missing or rejected. ACP uses fixed arguments, a controlled environment, and the system CA bundle.
- **Pre-release profiles:** if a prerelease build ever enrolled Gemini into a shared AWS profile, revoke that Google sign-in before enrolling it again through work accounts. A successful profile update removes the legacy field from the current AWS version. Earlier AWS versions can remain readable under existing permissions, so updating the profile alone does not revoke the old sign-in.
- **Trust limit:** the cached email helps a trusted developer catch accidental account selection. It provides no independent identity verification. A token refresh does not re-derive it. The Sandbox and its tools run as the same user as agy, so they can replace the auth state after startup.
- **Validation limits:** live Google sign-in, real quota exhaustion, and Gemini Team seat entitlement still need verification.
- **Limits:** `buzz-acp` maps agy's "You've reached your … quota limit" and "N-hour usage limit reached" errors to the `account_limit` stop (`usage_limit`).

With tool isolation enabled, the profile keeps only `BUZZ_TOOLS_SOCKET` in
`BUZZ_ACP_MCP_FORWARD_ENV`. The fixed Pod route reaches the connector even
when an adapter clears the child environment. The connector exits if the
tools bridge is unavailable. Model credentials stay with the provider.

For local tools, the bootstrap lists model credentials in `BUZZ_ACP_MCP_FORWARD_ENV`.
`buzz-acp` forwards them into the tool shell through a 0600 file outside the
workspace. `buzz-agent-review` uses them to run its reviewer.
The profile bootstrap also forwards present Pod identity settings including
`AWS_ROLE_ARN`, `AWS_WEB_IDENTITY_TOKEN_FILE`, `AWS_REGION`, `AWS_DEFAULT_REGION`, and `AWS_STS_REGIONAL_ENDPOINTS`.
For EKS Pod Identity, it forwards `AWS_CONTAINER_CREDENTIALS_FULL_URI` and `AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE`.
Unset or empty settings are skipped. The projected tokens stay in pod-local files; only their paths and identity configuration are forwarded.
Tool shells use the same pod identity as native harness shells.
This requires an agent-image rebuild and deployment, followed by Pod recreation.
The entrypoint path without `BUZZ_DEVELOPER_PROFILE_ARN`, `BUZZ_DEVELOPER_PROFILE_FILE`, or `BUZZ_DEVELOPER_ID` does not generate this forward list and is unchanged.
The checkpoint secret scan also refuses Claude subscription tokens and the agent's Nostr private key, as an `nsec` anywhere or as hex after `BUZZ_PRIVATE_KEY`, `BUZZ_ACP_PRIVATE_KEY`, or `NOSTR_PRIVATE_KEY`.
Its allowlist names only the public test keys in this repository, by exact value; `test-gitleaks.py` fails if a tracked file holds any other.

When the manager config sets `paseo_daemons`, it generates pairing and gateway credentials only in the narrow Secret `paseo-daemon-<id>`.
The profile carries no Paseo or gateway fields. Sandbox images need no profile-schema change for daemon provisioning.
The manager preserves existing credentials on enrollment and returns only the password, server ID, offer URL, and gateway public key.

### Commit signing

The worker image [disables Claude Code’s default commit and PR attribution](claude-managed-settings.json).
The harness still asks agents to include their public key in an `Agent-Pubkey` trailer and preserve human co-authors.

Every commit and tag is signed with an agent-only SSH key, `git.ssh_signing_key` in the profile: one OpenSSH Ed25519 private key.
The GPUI enroll form generates it with `ssh-keygen`. Once the manager stores the profile, the developer's local GitHub CLI (`gh`) adds the public half to their GitHub account as a signing key; otherwise the form shows the key and the steps to add it. Commits then show as Verified with the developer's verified Git email. The agents' GitHub token needs no account permission.
The bootstrap writes it via `buzz_env.py` to `/home/agent-provider/.config/buzz-agent/ssh-signing-key` under tool isolation (or `/home/agent/.config/buzz-agent/ssh-signing-key` without isolation; mode `0600`, excluded from checkpoints), and `buzz-agent-account init` configures `gpg.format ssh` with `commit.gpgsign` and `tag.gpgsign`. Without the key, Git refuses to commit.
The developer's own GPG key never leaves their device. Revoke agent signing by deleting that key under GitHub → Settings → SSH and GPG keys; enrolling again creates a new one.

### Git for isolated Order Up jobs

An operator can install a root-owned `/etc/buzz-agent/job-repositories.json` in a private image. Each developer entry pins the signed controller and the project mapping. A missing entry keeps this feature off.

```json
{"alice":{"controller":"<64 lowercase hex>","projects":{"example":{"repository":"org/example","base":"main"}}}}
```

The manager verifies the grant and creates the isolated observation mount. Profile startup checks the controller, project and scope of the managed job. A process in the provider container accepts requests on a separate Unix socket on that mount until the grant expires. It receives the profile Git identity and GitHub token over a pipe. It only runs Git inside a new private bare repository. Tools cannot supply a remote, Git command, provider path or signer.

For ordinary direct jobs, Order Up sends the base commit and protected paths in
`ORDER_UP_PUBLISH_POLICY`. Before signing, the helper compares the entire proposed
tree to that base, including earlier draft commits and both sides of renames.
If it refuses an edit, restore protected files to the base and restage the intended
changes. For a rejected draft, the helper also checks the PR number, branch and
head before publishing the repair. Older controllers and maintenance tasks omit
this extra check. The controller still applies its own task policy after fetching
the candidate.

Native provider shells such as Gemini’s forward `buzz-job-git` through
`buzz-tools-shell` to the tools UID. The bridge preserves the arguments and
requires a matching working directory. Use the tools shell for edits, tests
and staging too. Keep files under `/home/agent` because `/tmp` is private to
each container. The provider keeps the signing key and the Git service.

Run these commands from the tools shell. For an existing pull request, pass
`--pr NUMBER` to both commands. By default, the PR must be an open,
same-repository Order Up draft by the enrolled user against the configured base.
An open non-draft PR requires open-revision authorization and the exact assigned
branch. By default this is the branch derived from the run ID.

To continue a PR created by another run, use an explicit Order Up `pr-revise`
job. The authenticated direct launch must set `job_events.allow_open_revision`
to true and supply `job_events.revision` with the verified `number`, `branch`
and `head`. The manager reserves `BUZZ_JOB_EVENT_REVISION` for this assignment.
The worker checks the assigned repository, configured base, author, open state
and branch, then requires the expected revision tip before checkout and
publication. Within the same live `pr-revise` job, `job-git.py` keeps the
launch grant, original pin and policy base immutable, and tracks the expected
tip in memory inside the trusted provider starting from the pinned head. The
tip advances only after `publish --pr NUMBER` confirms that its own signed
child commit is the exact remote head of the assigned PR and branch, allowing
sequential signed fast-forward updates on that PR (existing draft or eligible
open PR) without re-authorizing. Any external movement, failed or ambiguous
confirmation, lease race, deleted/closed/merged ref, or daemon restart after
the remote moved requires a fresh revision; the helper never auto-retries a
push or adopts an unconfirmed remote SHA. A pinned job cannot create another PR.
Deploy the manager and worker before the controller sends revision assignments.

Because `buzz-job-git publish` does not advance the local checkout, check out
into a fresh directory for each follow-up commit in the same `pr-revise` job so
you never discard local work or publish from a stale parent:

```sh
buzz-job-git status --pr NUMBER
buzz-job-git checkout work-2 --pr NUMBER
cd work-2
# Edit, test, review the diff and stage the intended files.
git add path/to/file
buzz-job-git publish --pr NUMBER -m 'fix: follow-up change'
```

New pull requests always remain drafts (`draft=True`).

```sh
buzz-job-git checkout work
cd work
# Edit, test, review the diff and stage the intended files.
git add path/to/file
buzz-job-git publish -m 'fix: describe the change' --body-file /tmp/pr.md
```

The checkout is shallow. When `pod_options.git_mirror_claim` mounts a read-only
cluster bare Git mirror at `/var/lib/buzz-git-mirror` on `agent` (UID `10001`
only) and sets `BUZZ_GIT_MIRROR_DIR`, `job-git.py` prefetches the matching
`<mirror>/<owner>/<repo>.git` bare repository locally before fetching the delta
from GitHub. Publishing compares the exact parent and staged tree, signs the
commit with the enrolled SSH key and pushes without force. It creates a draft
for a new run or verifies the updated PR head. The response includes the branch,
full commit ID and PR URL. The local checkout stays at the original parent.
Patches are limited to 16 MiB. Changes to workflow files and submodule
configuration are refused. When GitHub still shows the previous head after a
push, the helper checks the same PR up to three more times. It never repeats the
push. If confirmation fails, inspect the PR and branch before retrying. If the
branch moved, start a fresh checkout and reapply the changes. If a push
succeeded and opening the draft failed, preserve the branch for recovery.

#### Read-only sources for isolated jobs

`buzz-job-git source ID DIR` gives the tools shell a read-only snapshot of a
source the operator approved by ID. It is a separate operation from `checkout`
and `publish`. A missing `sources` map denies everything, so an existing
deployment changes nothing until an operator adds entries. Only the provider
process reads the policy. The tools side sends an ID and a new directory name,
never a repository, URL, revision or permission.

The policy sits next to the existing project mapping in `job-repositories.json`,
so it is tied to the same enrolled developer, pinned controller, assigned
project, live job grant and expiry. Each entry is one of two exact shapes. This
example is the Terraform deployment (the SHAs are the approved revisions and
the entries are not defaults):

```json
{"alice":{"controller":"<64 lowercase hex>","projects":{"terraform":{
  "repository":"voltagecloud/voltage-terraform","base":"master",
  "sources":{
    "terraform-pr-1344":{"repository":"voltagecloud/voltage-terraform",
      "pull":{"number":1344,"head":"d579a5ebe61f304384be6ab64ff48ba75f04b068","base":"master"}},
    "terraform-1344-head":{"repository":"voltagecloud/voltage-terraform",
      "commit":"d579a5ebe61f304384be6ab64ff48ba75f04b068"},
    "buzz":{"repository":"voltagecloud/buzz","commit":"754520945bf9d8238987f813fe6537a5e1e3c8b5"},
    "cs-scripts":{"repository":"voltagecloud/voltage-cs-scripts","commit":"9b005527cc2206dce8ea3b67b38ca9fbc533819d"}}}}}}
```

- A `commit` entry names a repository and a full 40-hex commit. An annotated tag
  object is refused because it is not the commit. The snapshot holds that one
  commit and no history.
- A `pull` entry names a same-repository pull request by number, expected head
  and base branch. The provider checks GitHub's metadata: open, same
  repository for head and base, not merged, base branch and head SHA equal to the
  policy. A moved head, a different base, a fork and a closed PR are refused. The
  PR may be a draft or not.
- IDs match `[a-z0-9][a-z0-9-]{0,62}`; at most 32 entries. Any other shape is a
  startup error, so the job has no Git helper rather than a looser one.

For a `pull` entry the provider fetches the base branch and the exact head SHA
with bounded depth (64, 512, then 4096 commits), requires exactly one merge base
and cross-checks it, and the base tip, against GitHub's compare API. A base is
accepted only when every commit hidden by the shallow boundary is an ancestor of
it (and, while base ancestry is truncated, no apparent root commit remains in
the PR range), so no unseen common ancestor can be a better base or leak an
older base commit; otherwise it deepens and, at the limit, refuses. It refuses
an ambiguous base, a base that moved during the request, and histories that
cannot be cut cleanly to the PR range (`head ^merge_base`, at most 1000 commits,
with the `--parents --boundary` listing read through a 1 MiB size limit).
Ordinary base-branch syncs are supported: when a PR forks from an older ancestor
of the unique merge base and later merges the base branch, each fork-root PR
commit whose parent(s) are all verified boundary ancestors of the merge base is
added to `.git/shallow` alongside the merge base. Mixed-parent commits (such
as multiple base-branch syncs where an earlier merge commit has both an in-range
PR parent and an excluded older base parent that `.git/shallow` cannot drop
selectively) fail closed. The open PR, repository, base branch and head are
checked again after packing and before the pack is released, so a PR that
advances mid-request is refused. The pack always cuts at the merge base (and any
fork-root PR commits) and verifies the exact post-cut commit set before packing.
The snapshot holds only the head, every commit in `head ^merge_base`, and the
merge base commit with its trees — never older fork commits, older history, or
newer base commits. Newer base commits stay available through `checkout`. The
reply carries the head, base branch, base tip at verification, merge base, both
tree IDs, commit count, bounded shallow list and the SHA-256 and size of
`git diff --binary --full-index --no-renames MERGE_BASE HEAD`. The client
recomputes all of it from the received objects before it checks out, and refuses
on any difference. To verify the base independently, compare with GitHub:
`gh api repos/OWNER/REPO/compare/BASE...HEAD --jq .merge_base_commit.sha`.

Bounds: a pack is at most 256 MiB, a PR diff at most 256 MiB, a PR range at
most 1000 commits, and each Git process has a 240-second limit and a file-size
limit. The client rejects tree listings over 32 MiB, more than 100,000 entries
(including directories), or more than 512 MiB of blob content counted per path.
It disables checkout conversions so the files match the approved blob bytes.
Redirects, hooks, submodule fetching and non-HTTPS protocols are off.
The checkout has no remote, `core.hooksPath=/dev/null`, and the tools shell
never sees the token or a provider path. Errors are fixed strings.

Source objects are fetched into a throwaway bare repository, removed after each
request. The signing repository never receives them. A source request cannot
carry a publish field, and `publish`, `checkout` and `status` requests that name
an ID are refused. Publication still uses only the assigned repository,
branch, protected paths, owner and draft rules. The client refuses a target
directory inside any Git work tree so a snapshot cannot be staged by accident.

The provider selects the enrolled token independently for the publish
repository and each approved source. The optional `github.tokens` map holds
up to 32 lowercase resource owners. The original `github.token` is the
fallback and may be null when the map is present. Git sends the repository
path to the helper. For REST calls use `gh api repos/example-org/project`.
The relay's Nostr helper remains scoped to the relay. The policy cannot widen what the token may do, so
a token without access to a private repository simply fails the fetch.

##### Pinned read-only PR import by number (`source-pr`)

`buzz-job-git source-pr NUMBER DIR [--expected-sha SHA]` imports an existing
pull request in the job's assigned target repository as a pinned read-only
source, with no per-PR `sources` entry, image rebuild, or Terraform change.
Static `sources` entries and their checks remain unchanged.

- **Scope:** always confined to the job's granted `repository` from the signed
  scope and root-owned `job-repositories.json`. The tools side sends only the
  PR number, optional 40-character lowercase `--expected-sha`, and a new target
  directory outside any Git work tree. Forks (`head.repo.full_name != repository`
  or deleted forks with `head.repo == null`), extra repositories, arbitrary
  remotes, and unverified SHAs are refused.
- **Pinning:** on the first import of `NUMBER` in a job (run before editing),
  the provider queries GitHub's PR metadata, verifies same-repository ownership,
  and records `(repository, number, base, base_sha, head, state, draft, merged)`
  in memory for the lifetime of the job. Passing `--expected-sha` fails closed
  if the PR head differs. Subsequent calls for the same PR reuse that pin and
  refuse any movement or metadata change (head advance, base retarget, or state
  transition) rather than silently switching versions. `buzz-job-git status`
  reports pinned PRs under `source_prs` once pinned.
- **Supported PRs:** teammate PRs, non-OrderUp branches, open, draft, closed,
  and previously merged PRs in the assigned repository. When a head branch was
  deleted, the provider fetches GitHub's verified `refs/pull/<NUMBER>/head` ref
  (falling back to the verified head commit object) and fails with
  `pull request objects unavailable` if neither is accessible. For closed or
  merged PRs whose base branch was deleted or already contains the PR head, the
  provider falls back to the PR's verified `base.sha` to compute and cross-check
  the merge base and diff.
- **Isolation and bounds:** every `source-pr` call uses a fresh throwaway bare
  repository (never the signing repository), enforces the same depth ladder,
  bounded shallow-cut contract (supporting ordinary base-branch syncs while
  exporting only PR commits and the verified merge base, and failing closed on
  ambiguous or mixed-parent histories), commit/diff/pack/checkout limits, grant
  expiry checks, and non-blocking transfer bounds as static `source`, and never
  pushes to, comments on, or closes the source PR.

Example workflow (picking up `frontend-turbo #2903` onto a new branch and
opening a draft):

```sh
buzz-job-git source-pr 2903 /home/agent/pr-2903 --expected-sha c32a70ef773d0795417683718ca7bc78c4d95ec4
buzz-job-git checkout /home/agent/work
cd /home/agent/work
git -C /home/agent/pr-2903 diff --binary --full-index --no-renames refs/source/merge-base refs/source/head \
  | git apply --index --binary
# finish edits, run tests, credit the original PR in the commit/PR body, then publish a new draft
buzz-job-git publish -m 'feat: finish checkout changes from #2903' --body-file /home/agent/pr.md
```

**Controller interface note:** this path works immediately with the existing
Order Up controller because the job's target repository is already authorized
by the signed scope and `job-repositories.json`. If the controller later wants
to pre-pin source PRs at dispatch time before the agent starts (analogous to
`BUZZ_JOB_EVENT_REVISION` for `pr-revise`), it needs a reserved launch field
(for example `job_events.source_prs` -> `BUZZ_JOB_EVENT_SOURCE_PRS`) carrying
`[{"number": <int>, "expected_sha": "<40-hex>"}]` through `buzz-sandbox-reaper`
and `profile.py` into `job-git.py`.

**Parity verification, rollout, and rollback:**
1. *Offline parity:* run `test-job-git-source.py`, `test-job-git.py`, and
   `test-tool-isolation.py` against `job-git.py` (with `JOB_GIT_UNDER_TEST`)
   and confirm the checkout `#2903` diff matches the full-graph three-dot diff
   and applies cleanly onto the current base branch while leaving the original
   PR untouched.
2. *Rollout:* build and publish the updated `buzz-agent` image digest, roll it
   out to staging Sandboxes, and verify one read-only `buzz-job-git source-pr`
   import against a non-default target repository before removing any temporary
   static `sources` pins in private `job-repositories.json`. No Terraform or
   controller changes are required.
3. *Rollback:* revert the `buzz-agent` image digest pin to the previous digest.
   Existing static `sources` entries continue to work unchanged, and any draft
   PRs already opened on new branches remain isolated and unaffected.

##### Workflows

Replacement PR for Terraform #1344 from the tools shell (commands only; the
replacement is published separately on the assigned branch):

```sh
buzz-job-git status                                   # lists approved source IDs
buzz-job-git checkout work                            # assigned base, current master
buzz-job-git source terraform-pr-1344 /tmp/pr-1344    # head, merge base, verified diff
cd work
git -C /tmp/pr-1344 diff --binary --full-index --no-renames refs/source/merge-base refs/source/head \
  | git apply --index --binary
# test, review the staged diff, then publish on the existing branch
buzz-job-git publish -m 'fix: describe the change' --body-file /tmp/pr.md
```

The patch applies against the newer master, so unrelated master commits stay.
If it conflicts, resolve in the working tree like any rebase. For read-only
reference sources:

```sh
buzz-job-git source buzz /tmp/buzz
buzz-job-git source cs-scripts /tmp/cs-scripts
buzz-job-git source terraform-1344-head /tmp/terraform-head
```

##### Revocation and verification

Remove one entry to revoke one source, or the whole `sources` map to revoke all
reads. Neither changes `checkout` or `publish`. Reads end with the job grant.
Revoking publication alone is not separate yet: removing the project entry ends
both. The map is read at job start, so a running job keeps what it launched
with until it ends. To rotate, change the file and start a new job.

Fresh-sandbox check: start an enrolled job with the entries above, then run
`buzz-job-git status` (the IDs appear), the commands above, and confirm
`git -C /tmp/pr-1344 rev-parse HEAD` equals the pinned head, that
`git -C /tmp/pr-1344 rev-list --count --all` is small, and that an
unlisted ID such as `buzz-job-git source other /tmp/x` fails with `source not
approved`. Run `test-job-git-source.py` for the offline version of these checks.

##### Helm for the Terraform sandbox only

Approved scope: Helm 3.17.3 for the Terraform job's sandbox, nothing global.
`terraform-helm.sh` pins the official SHA-256 of the 3.17.3 `linux-arm64` and
`linux-amd64` tarballs (from `https://get.helm.sh/helm-v3.17.3-linux-ARCH.tar.gz.sha256sum`).
The operator supplies the official tarball as an input to that job only, and the
job runs:

```sh
sh terraform-helm.sh /path/to/helm-v3.17.3-linux-arm64.tar.gz "$HOME/.local/helm-3.17.3"
"$HOME/.local/helm-3.17.3/helm" version --short
```

The script copies the input, checks the pinned checksum on the copy, and only then
extracts the single `helm` member and runs it. A missing, symlinked, corrupt or
wrong-architecture input exits non-zero before anything is extracted or run. The
destination must be under `$HOME` with no symlink components. The installer
requires Python 3 and refuses directory, symlink and hard-linked binary targets.
Nothing is placed on the image `PATH`.
`test-terraform-helm.py` covers these cases offline. The script is not copied
into the image by this change.

##### Verified Helm input delivery (opt-in, default denied)

`buzz-job-git tooling terraform-helm DIR` delivers exactly two read-only inputs
to an isolated job, and nothing else: `terraform-helm.sh` from the public Ghost
Kitchen commit `c2c5e66165991548691c0ad142ffcbfd5d6e4123`
(SHA-256 `268d53e61328c60fe6ec0da6e2750142479c17d27189160375507e5ada0e4193`) and
`helm-v3.17.3-linux-arm64.tar.gz` from `get.helm.sh`
(SHA-256 `7944e3defd386c76fd92d9e6fec5c2d65a323f6fadc19bfb5e704e3eee10348e`).
There is no generic fetch service. The two locations, names, size limits and
checksums are constants in `job-git.py`; the tools side sends only the fixed ID.

Private policy shape. It sits in the root-owned `job-repositories.json`, inside
the project entry that already pins the developer and signed controller. This
repository holds no real owner, project or run IDs:

```json
{"<developer>":{"controller":"<64 lowercase hex>","projects":{"<terraform project>":{
  "repository":"<org>/<repo>","base":"<branch>",
  "tooling":{"terraform-helm":{"runs":["<full run UUID>","<full run UUID>"]}}}}}}
```

The provider enables delivery only when the verified controller, the named
project and the exact full lowercase run UUID from the signed scope all match.
A prefix, branch name, project alone, environment variable, tools request or
source access authorizes nothing. A missing `tooling` key, a missing entry or an
unlisted run is denied, and `buzz-job-git status` then shows no `tooling` field.
A malformed entry (short or uppercase ID, wildcard, empty list, extra key,
unknown name) stops the job's Git provider instead of widening access. This
fails closed for every launch of that named project, not only the run the entry
meant: all of them lose Git provider access (checkout, publish, status) until
the policy is fixed, so a typo is an outage for that project. Safe recovery:
correct or remove the `tooling` entry in the private policy (removing it only
denies tooling and never widens anything), then start new jobs; running jobs
keep their already-issued grant and are not repaired by the edit.

Provider path: it reuses the job's signed grant expiry. The fetch deadline
(120 seconds) and the grant are enforced below HTTP parsing: the provider opens
its own connection and every receive, including each one made while reading the
status line, the headers and chunk framing, is first checked against both and
limited to the smaller of the 15 second per-read limit, the remaining fetch
budget and the remaining grant. A slow drip of header bytes or of a chunk
extension, or a drip followed by a stall, is therefore cut at the deadline and
not at the end of the drip. Expiry is also rechecked after name resolution and
before connecting, before each fetch, before release and on every block sent.
It uses anonymous HTTPS with no token or cookie, refuses redirects, any non-200
reply, oversize bodies (64 KiB for the installer, 32 MiB for the archive, also
without `Content-Length`), a short body, a 15 second per-read and a 120 second
total timeout. Limitation: the system resolver cannot be interrupted, so name
resolution can be held past the deadline; the deadlines are rechecked once the
lookup returns, nothing connects or is released late. Connect and the TLS
handshake are bounded as a whole by a watchdog at the smaller of the per-read
limit and the remaining deadline. It checks each SHA-256 once after download and again from the stored
bytes before sending. It never runs the downloaded files.

Client path: files go only into a new directory under `$HOME/.local` (excluded
from checkpoints), never inside a Git work tree, through no symlink, with
`O_EXCL`/`O_NOFOLLOW`, mode 0444 and a 0555 directory. The client checks both
SHA-256 values against its own pins (not the provider's claims) while writing
and again after, and removes everything on any failure. Neither file is in the
image, a Git artifact, or on `PATH`.

Tooling probe, then safe invocation (the installer's own HOME-only, checksum
first logic from #184 is unchanged and still checks the archive):

```sh
buzz-job-git status        # lists "tooling": ["terraform-helm"] only when approved
mkdir -p "$HOME/.local"
D="$HOME/.local/terraform-helm-inputs"
buzz-job-git tooling terraform-helm "$D"
echo "268d53e61328c60fe6ec0da6e2750142479c17d27189160375507e5ada0e4193  $D/terraform-helm.sh" | sha256sum -c -
sh "$D/terraform-helm.sh" "$D/helm-v3.17.3-linux-arm64.tar.gz" "$HOME/.local/helm-3.17.3"
"$HOME/.local/helm-3.17.3/helm" version --short
```

Revocation: remove the run ID (or the `tooling` key) from the private policy and
start a new job; a running job's grant ends at its signed expiry and a policy
edit does not affect a job already started. Staging verification: in a job whose
run is listed, run the commands above; in a job with an unlisted run (including
one that shares the first eight characters) `status` has no `tooling` field and
`buzz-job-git tooling terraform-helm /tmp/x` fails with `tooling not approved`.
Offline coverage is `test-job-git-tooling.py` (provider, real socket client,
synthetic upstream) and the policy case in `test-tool-isolation.py`.

Terraform integrator: `profile.py` SHA-256 for this change is
`6007fbfe016e723b9fddc7d5119efddb5416d91a37b213feca24346c023186b9`. Activation is a later private change that adds the `tooling` entry for
the verified owner and Terraform project with only the exact full run UUIDs
for the #1344 reissue and #1347 integration run; nothing is enabled here.

##### Remaining before this is usable

- Operator: add the `sources` entries to the private image's
  `job-repositories.json` for the Terraform developer, and confirm the
  enrolled token can read the three private repositories. Nothing is enabled by
  this change.
- Release: build and roll out a new `buzz-agent` image. `job-git.py` is already
  packaged as `buzz-job-git`; no Dockerfile change is needed.
- Helm: add the private `tooling` entry described above. No image path is needed.
- Terraform PRs stay untouched; the replacement for #1344 is a separate publish.

#### Scoped owner-authorized workflow drafts and two-phase proposals (disabled by default)

Ordinary isolated jobs always refuse edits to `.github/workflows/` and
`.gitmodules`. This stack reconciles `#281` (Sandbox manager verification,
durable replay protection, and journal pinning) and `#282` (provider-only
launcher wiring) on top of `#278`, and adds the Ghost Kitchen side of
two-phase isolated workflow proposals and external trusted draft publication.
Live activation remains **disabled by default** until distinct operator opt-in
and separate scoped publisher credentials are configured.

- **Single-owner human manual merge semantics:** Human manual merge is the only
  human review step this class of PR requires (`merge_mode: "human_manual"`).
  The same owner who authorizes the task can press Merge. There is no second
  human reviewer, no new GitHub `APPROVED` review requirement, and no separate
  approval ceremony. Existing branch protections, required checks, automated
  review, and repository rules stay intact; auto-merge, automatic landing, bot
  merge, and admin bypass remain disallowed.
- **Owner-signed kind `24212` authorization contract (`crates/buzz-sdk/src/workflow_draft.rs`):**
  - Kind `24212` is reserved for direct-job HTTP transport (`POST /v1/jobs/start`
    `job_events.workflow_draft`) and is never accepted by or stored on the relay.
  - **v1 (`purpose: "buzz:workflow-draft:v1"`, `version: 1`):** Preserved intact
    from `#278` / `#281`. Binds enrolled `owner`, `developer`, `agent`,
    `channel_id`, `thread_root`, `scope` (`kitchen`/`run`/`session`/`attempt`/`project`),
    `repository`, `base_ref`, `base`, single `path`, `content_sha256`, optional
    `template_path`, `branch`, `expires`, and `merge_mode: "human_manual"`.
  - **v2 (`purpose: "buzz:workflow-draft:v2"`, `version: 2`):** Two-phase
    proposal authorization signed by the enrolled owner **after** inspecting
    the retained proposal metadata, independent of worker text. Keeps the exact
    same outer binding and scope as v1, and replaces `path`/`content_sha256`/`template_path`
    with:
    - `paths`: sorted, unique, case-collision-free exact ASCII repo-relative paths
    - `candidate_tree`: 40-char lowercase hex Git tree OID
    - `patch_sha256`: 64-char lowercase hex SHA-256 of the exact retained patch bytes
    - `draft_only`: `true`
  - Both versions reject unknown fields (`deny_unknown_fields`), replay
    (unique signed event ID consumed durably once via immutable namespaced
    `wf-draft-*` Secrets in `buzz-sandbox-reaper` and atomic `O_EXCL` replay
    markers in `workflow_publisher.py`), expiry, clock skew, and drift.
  - **Golden JSON fixture:** `crates/buzz-sdk/tests/fixtures/workflow_draft_v2.golden.json`
    provides a deterministic, cryptographically verified v2 fixture validated by
    both Rust (`crates/buzz-sdk/tests/workflow_draft_golden.rs`) and Python
    (`voltage/images/buzz-agent/test-workflow-proposals.py`).
- **Two-phase isolated workflow proposals (`job-git.py` + `workflow_publisher.py`):**
  1. **Phase 1 (worker -> provider, no credentials, no signing/push):** When
     explicitly enabled by root-owned per-project operator opt-in
     (`workflow_proposal: {"enabled": true, "approved_workflows": [...], "approved_ci_tests": [...]}`),
     the worker may submit a bounded staged patch via `buzz-job-git propose-workflow`.
     The provider verifies the patch against the pinned `base` commit without
     GitHub or AWS credentials, enforces approved existing workflows plus named
     CI tests (failing closed on unapproved paths, mixed paths, renames,
     deletions, mode changes, symlinks/special files, and case collisions),
     runs the 8-dimension static workflow safety review (permissions, triggers,
     runner, external actions, reusable workflows, OIDC, environments, PR/push
     safety), retains the exact patch bytes privately (`0700`/`0600`), and
     returns only metadata and `proposal_id` for review. Ordinary `publish` and
     protected path restrictions stay completely intact. When
     `workflow_proposal.handoff: {"enabled": true, "staging_dir": "..."}` is
     explicitly opted in (disabled by default), `profile.py` and `job-git.py`
     fail closed unless the dedicated `0700` per-assignment provider-private
     staging mount is present and `scope.attempt` is a canonical decimal
     integer, atomically staging the exact retained `.patch`/`.json` pair under
     `<staging_dir>/<run>/<attempt>/` before teardown. A separate trusted
     offline collector (`workflow_publisher.py collect-proposal --enabled`)
     validates staged pairs against the trusted assignment (rejecting links,
     non-private modes, conflicts, incomplete pairs, and cross-attempt
     substitution) and atomically copies complete pairs into Order Up `#402`'s
     `private_artifact_dir/<run>/<attempt>/<proposal_id>.{json,patch}` layout
     without conferring approval or publish access.
  2. **Phase 2 (external trusted publisher outside worker, `workflow_publisher.py`):**
     Runs outside the worker with distinct operator opt-in and a **separate
     scoped GitHub authority** (refuses missing tokens and strictly refuses to
     fall back to ordinary worker tokens). Independently re-verifies the v2
     owner authorization (signed after proposal), consumes `event_id` durably
     once, re-verifies the exact retained patch bytes, full base-to-candidate
     tree, and 8-dimension workflow safety review before signing, pushes ONLY
     to a new managed draft branch (`order-up/...`), opens a draft PR
     (`draft=True`), records typed failure categories in a sanitized audit log
     (never exposing bearer material), and safely reconciles uncertain push or
     PR creation outcomes via `PublicationJournal` + `reconcile()`.
- **Remaining integration work:**
  1. **Controller (`tee8z/order-up`):** Surface Phase 1 proposal metadata to
     the enrolled owner, collect an authentic post-proposal kind `24212` v2
     signature independent of worker text, and invoke the external trusted
     publisher service outside the worker.
  2. **External publisher deployment & credentials:** Provision the separate
     scoped GitHub App/token outside worker Sandboxes and opt in specific
     projects via root-owned `job-repositories.json` (kept off by default).
- **Rollback:** Remove `workflow_draft` / `workflow_proposal` opt-in from
  root-owned `job-repositories.json` (or disable scope issuance in the
  controller) and start new jobs. Any consumed `event_id` cannot be replayed
  and any in-flight scope expires at `expires`.
- **Offline tests:** `test-job-git-workflow.py`, `test-workflow-proposals.py`,
  `test-tool-isolation.py`, `crates/buzz-sdk/tests/workflow_draft_golden.rs`,
  `crates/buzz-backend-kubernetes/src/job_journal_tests.rs`, and
  `crates/buzz-sandbox-reaper/src/direct_jobs.rs`.

#### Pinned parent PRs for draft-only stacked child branches (opt-in, disabled by default)

Isolated jobs can optionally target a controller-pinned parent pull request in
the assigned repository (`parent_pr`), opening or revising only a **draft**
child PR on a distinct job-owned `order-up/*` branch targeting the verified
parent branch. Support is opt-in and disabled by default until both the
matching Order Up controller and per-project operator opt-in
(`"allow_parent_pr": true` in root-owned `/etc/buzz-agent/job-repositories.json`)
are enabled. Ordinary jobs without `parent_pr` are unaffected.

- **Enqueue and authenticated job metadata (`parent_pr`):**
  - `POST /v1/jobs/start` (`job_events.parent_pr`) and `Op::JobBind`
    (`parent_pr`, paired with `repository`) accept an optional object with
    strictly two fields (`deny_unknown_fields`):
    - `number`: positive integer (`1..10_000_000_000`)
    - `expected_sha`: full lowercase 40-hex commit SHA (`[0-9a-f]{40}`)
  - Caller-supplied refs/branches are rejected. `parent_pr` requires
    `isolated: true`, a non-empty `repository`, and cannot be combined with
    `allow_open_revision: true` or `revision`. The manager injects
    `BUZZ_JOB_EVENT_PARENT_PR` (and never `BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION`)
    only into manager-owned launch env; `buzz-backend-kubernetes` confines all
    `BUZZ_JOB_EVENT_*` keys to manager-only and `buzz-acp` strips them from
    child processes.
- **Wire example (`POST /v1/jobs/start`):**

```json
{
  "developer": "alice",
  "agent_pubkey": "<64 lowercase hex>",
  "channel_id": "11111111-2222-4333-8444-555555555555",
  "thread_root": "<64 lowercase hex>",
  "job_events": {
    "scope": {
      "kitchen": "kitchen-1",
      "run": "7ef97d08-d2d5-4106-a84a-1441aa47e98a",
      "session": "session-1",
      "attempt": "attempt-1",
      "project": "ghost-kitchen"
    },
    "repository": "voltagecloud/ghost-kitchen",
    "ingest_url": "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events",
    "ingest_token": "<scoped observer token>",
    "parent_pr": {
      "number": 280,
      "expected_sha": "30893d94982e8efefd0947705425c5f3b0d9c21b"
    }
  }
}
```

- **Provider launch and isolated Git enforcement (`profile.py`, `job-git.py`):**
  - `profile.py` fails closed when `BUZZ_JOB_EVENT_PARENT_PR` is present unless
    the project entry in root-owned `job-repositories.json` explicitly sets
    `"allow_parent_pr": true`, `BUZZ_JOB_EVENT_REPOSITORY` matches the enrolled
    `repository`, and a valid controller-supplied `ORDER_UP_PUBLISH_POLICY`
    (trusted default `base` OID and nonempty validated `protected_paths`) is
    present. `job-git.py` enforces the same `publish_policy` requirement in
    `Forge.__init__` before initializing any Git state. Worker environment
    variables (e.g. `ORDER_UP_PARENT_PR`), tool request overrides, and
    `ORDER_UP_PUBLISH_POLICY.parent_pr` are ignored or refused; there is no
    fallback, invented policy, or silent default-branch fallback.
  - `job-git.py` resolves the parent branch live from GitHub, requiring an
    open, unmerged, same-repository nonfork PR whose `base.ref` equals the
    enrolled default (`self.base`), whose `head.sha` equals `expected_sha`, and
    whose `head.ref` is distinct from both `self.base` and the child
    `order-up/*` branch.
  - Full ancestry checks verify a single provable merge-base between the parent
    branch and the trusted default branch (cross-checked via GitHub's compare
    API with bounded depth) and, for child revisions, that the child draft
    descends from `expected_sha`. Manifest, workflow (`.github/workflows/`,
    `.gitmodules`), and `publish_policy` protected paths remain enforced
    against the trusted default base.
  - Only a draft child PR (`draft=True`) on the job-owned `order-up/*` branch
    targeting the verified parent branch (`target_base`) is permissible.
    `--pr <parent_number>`, non-draft PRs, closed/retargeted PRs, mid-flight
    head/base movement, stale grants, and unsupported socket peers fail closed
    before pushing. `buzz-job-git status` reports `base` (enrolled default),
    `target_base` (resolved parent branch), and `parent_pr`.
  - No promotion, automatic or manual merge, or merge-queue path is provided
    for stacked work.
- **Remaining dependencies before end-to-end activation:**
  1. **Order Up controller (`tee8z/order-up`):** emit `job_events.parent_pr`
     (and `repository`) at enqueue/bind for stacked tasks, keep stacked child
     PRs draft-only and excluded from promotion/auto-merge/queue paths, and
     handle stacked verification/re-pinning when the parent PR advances.
  2. **Operator opt-in & image rollout:** build and roll out the updated
     `buzz-sandbox-reaper` and `buzz-agent` images, then add
     `"allow_parent_pr": true` per opted-in project in private
     `/etc/buzz-agent/job-repositories.json`.
- **Offline tests:** `test-job-git-parent-pr.py` (with `JOB_GIT_UNDER_TEST`),
  `test_parent_pr_opt_in_and_fail_closed` in `test-tool-isolation.py`, plus
  Rust unit tests in `buzz-sandbox-reaper` (`direct_jobs`, `job_binding`),
  `buzz-backend-kubernetes` (`provider`), and `buzz-acp` (`job_events`).

### Depot build cache

Every developer's agents share one Depot organization token, kept in the development vault.
The via profile names it with a `depot` service; at startup the bootstrap reads both values with the profile's 1Password service account token:

```toml
[services.depot]
description = "Depot build cache"
provider = "onepassword"
secrets.organization = "op://Example Agents/Depot/organization"
secrets.token = "op://Example Agents/Depot/credential"
```

Without the service, or when the vault read fails, the session starts without the remote cache and logs `Depot cache unavailable`.
The harness and its tools inherit the cache configuration.
The image pins Depot CLI and sccache; each repository selects its Turborepo version.
Rust uses sccache's WebDAV backend, Turborepo uses `TURBO_API`, and Go 1.24+ uses `depot gocache`.
Credentials stay in private runtime files and are excluded from workspace checkpoints.
[Depot cache authentication](https://depot.dev/docs/cache/authentication) requires a user or organization token; project tokens do not work.

For acceptance, build the same revision twice from separate empty build directories or fresh Sandboxes.
Record elapsed time and remote hits/misses for Rust, Turborepo, and Go. Match compiler versions, build flags, and paths.
Verify that a revoked token cannot read or write the cache. A successful local build alone does not prove remote reuse.

To test the Rust cache with an existing private Depot environment file:

```bash
python3 voltage/images/buzz-agent/test-depot.py buzz-agent:local \
  --depot-env "$HOME/.config/depot/sccache.env"
```

This builds a unique fixture in two fresh containers. The first must upload; the second must report a remote hit without cache errors.
The test prints only counts and elapsed time. It does not persist credentials outside the disposable containers.

### Lific tickets

A full session can read and change Lific tickets as its owner's Lific bot.
The access is optional and operator-managed. Without it, nothing changes.
The bot's project roles set the scope. With the hosted Paseo lead role on every project, every full session of that developer can create, change, move and delete issues in all projects.
That includes sub-agent workers and Order Up job Sandboxes, whose prompts can come from tracker content. Ticket operations cannot dispatch Order Up runs.

The developer profile carries the agent gateway's client credentials in an optional `lific` object:

```json
{"lific": {"url": "https://lific.buzz-lific.svc.cluster.local:9444/mcp",
           "tls_crt": "<client certificate PEM>", "tls_key": "<client key PEM>", "ca_crt": "<server CA PEM>"}}
```

The URL must be exactly `https://<service>.svc.cluster.local:9444/mcp`. The certificate and CA each hold one to four PEM certificates, and the key is one PKCS #8, SEC 1 or PKCS #1 PEM key.
The gateway in the Lific Pod maps the verified subject `CN=paseo-<developer>` to that developer's non-admin bot key and accepts only MCP POSTs. No tracker key reaches the Sandbox.

To enable it for a developer:

1. Enroll the developer's Lific bot as for hosted Paseo: a non-admin `paseo-<developer>` bot with the agreed project roles, and its key in `buzz-lific/lific-agent-<developer>`.
2. Use that developer's client certificate from the agents CA (`CN=paseo-<developer>`). The hosted Paseo Secret `buzz-paseo/lific-agent-client-<developer>` already holds it with the server CA.
3. Add the `lific` object to the stored profile `voltage/staging/agents/<developer>/profile`. Enrollment refuses a client-supplied `lific` field and preserves the stored one. Routed profiles for the Claude and Codex account runners copy it.
4. Allow the developer's Sandbox namespace to reach the gateway on TCP 9444 in both network policies. Then start a new session.

At startup the bootstrap writes `lific-client.crt`, `lific-client.key`, `lific-ca.crt` and `lific.json` (mode `0600`) to the credential directory.
With tool isolation that is `/home/agent-provider/.config/buzz-agent`, which the tools container cannot read. The directory is excluded from checkpoints.
It sets `BUZZ_ACP_LIFIC_CONFIG`, and the harness adds a `lific` MCP server that runs `/usr/local/bin/buzz-lific-mcp --config <file>` beside the adapter.
The server answers `initialize` and `ping` itself and forwards `tools/*` and `resources/*` over mutual TLS. It never logs tracker content or credentials.
A failed or ambiguous request returns `Lific request unconfirmed`. Check the tracker before retrying a write.

A deny-only session never gets Lific access. The manager strips `lific` from the restricted profile, the image refuses a deny-only profile that carries it, and the harness adds no Lific server.
To revoke access, revoke the developer's Lific bot key, or remove the developer from `lific.agent_homes`, and remove the `lific` object from the stored profile.
Revoking the client certificate alone does not stop access: the gateway on port 9444 checks no revocation list, and the hosted Paseo daemon uses the same certificate.
Sessions that are already running keep their files until they end. Removing the profile field affects only new sessions.

## Shared ChatGPT login

A profile may select `codex_login` instead of `openai_api_key` or `codex_access_token`.
Its fields are the fixed internal broker URL, its public CA certificate, and a broker credential.
The real upstream refresh token stays with the manager.
Both interactive and worker bootstrap call the broker before starting their harness.
Revoked or unavailable credentials stop startup with a fixed refusal that contains no token values.

Bootstrap writes a private `.codex/auth.json` with short-lived tokens and a versioned broker credential,
plus `config.toml` selecting file storage. It sets `CODEX_REFRESH_TOKEN_URL_OVERRIDE` and
`CODEX_CA_CERTIFICATE` (system trust roots plus the broker CA). These files are excluded from checkpoints.
Codex 0.159.3 refreshes through that override and persists the returned broker credential.
Do not upgrade Codex without checking this contract. See the
[broker rollout and recovery guide](../buzz-sandbox-reaper/codex-login.md).

Run the local TLS bootstrap test with synthetic credentials:

```sh
python3 voltage/images/buzz-agent/test-codex-login.py buzz-agent:local
```

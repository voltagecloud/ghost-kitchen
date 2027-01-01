# Paseo personal daemon

One developer's headless Paseo daemon stays available while their laptop is closed.
The image uses Paseo 0.22.4 with Claude Code 2.1.357 and Codex CLI 0.177.4 from the shared runtime lockfile.
It also installs the Antigravity CLI (`agy` 1.6.5) through the agent image's `install-agy.sh`. Hosted Paseo keeps its `antigravity` provider disabled until it can enforce approval for agy file writes and shell commands.
On each restart the daemon rewrites the provider configuration and drops any inherited Gemini enrollment variable before launching helpers.
Re-enrollment does not enable the hosted assistant. The Gemini sign-in remains available to Ghost Kitchen workers.
Live Google sign-in, real quota exhaustion, and Gemini Team seat entitlement still need verification.
It adds the Ghost Kitchen and via CLIs, a pinned 1Password client, a configuration wrapper, read-only Git helpers, a turn recorder, and a gateway profile plugin.
Each enrolled subscription enables a provider. The [Personal Assistant profile](#native-agent-profiles) gives the owner one launch choice across those providers.

| Credential | Paseo provider |
| --- | --- |
| `CLAUDE_CODE_OAUTH_TOKEN` | Personal assistant (Claude) |
| `CODEX_ACCESS_TOKEN` or a shared ChatGPT login | Personal assistant (ChatGPT) |
| Each Claude account in `work-accounts.json` | Personal assistant (Claude · *alias*), provider `wa-…` |
| Each ChatGPT account in `work-accounts.json` | Personal assistant (ChatGPT · *alias*), provider `wa-…` |

For [shared ChatGPT sign-in](../buzz-sandbox-reaper/codex-login.md), project the
optional per-owner `codex_login` key as a read-only file at
`/etc/paseo-buzz/credentials/codex-login.json`. This path is fixed even when
`PASEO_CREDENTIALS_DIR` changes. Keep it out of environment variables. The launcher
exchanges the grant with the manager before starting Codex. Each launch
uses a private directory on the daemon’s temporary volume and links the
conversation directories from the persistent home. Only the model and
reasoning effort carry over from the owner’s Codex configuration. Changes
to those settings on clean exit are saved separately in
`~/.codex/shared-picker.toml`. Removing or replacing
the grant stops the running client on the next poll. Start a new conversation
after switching accounts. Restart the daemon when switching back to an
environment-based workspace token.

The owner adds work accounts once in Ghost Kitchen Setup → Accounts. The manager writes them to the daemon Secret key `BUZZ_PASEO_WORK_ACCOUNTS`, which is mounted as `work-accounts.json` in `PASEO_CREDENTIALS_DIR` (see [Daemon enrollment contract](#daemon-enrollment-contract)).
Each account provider has the same tools, permissions, and environment restrictions as the personal assistant for its provider, and works without a profile token.
Its command is `work-account-launch.mjs <account id> <claude|codex>`. The launcher reads the file at launch and sets only that account's token; it never uses the profile token.
`paseo-agents-watch` adds, renames, and removes account providers without a restart, about a minute after the Secret changes.
The launcher checks credentials on mount changes and every 15 seconds as a fallback. Removing an account or changing its token stops its running sessions. Start a new conversation to use the new token.
An invalid file keeps the current providers, and new sessions fail until the file is valid again. The `wa-` + 26-character ids are reserved for account providers.

Opening a saved personal Codex or Claude chat with a specific model uses
temporary command discovery when the agent is unloaded. Matching chats reuse
the last command list for up to 30 seconds per provider client. Sending a
message still starts or resumes the agent with its own tools and identity.
Paseo checks once a minute for idle sessions. Personal Codex and Claude
sessions with a saved handle become eligible after five idle minutes, subject
to the usual pending work, permission, child agent and provider checks.
Work-account providers and remote bridges retain the upstream timeout.

Manage subscriptions in **Ghost Kitchen Setup**. Use **Personal Assistant** in the [hosted chat picker](#hosted-chat-picker) for automatic selection.
Native conversation histories belong to their respective harnesses. Both assistants use the same owner-scoped relay memory and Ghost Kitchen delegation tools.
Hosted deployments retain Claude and Codex history in the persistent home; their backup policy covers both harnesses.
Both hosted assistants can search and open public web pages with their native web tools.
Both can use the scoped `buzz_read` and `buzz_write` tools for authenticated Ghost Kitchen operations.
An existing enrolled Codex workspace access token is reused. An OpenAI Platform API key does not enable this subscription provider.
To add a token, run `buzz paseo setup --update`, enter the Codex workspace access token, and leave existing credentials blank.
After a change to `CLAUDE_CODE_OAUTH_TOKEN` or `CODEX_ACCESS_TOKEN`, an operator must restart the daemon to reload its Secret. Work account changes apply without a restart.

### Delegated Ghost Kitchen work

When the assistant creates a Ghost Kitchen agent on the same daemon, its conversation shows a handoff card.
The card reads the child agent's status and recent activity. Select **Open worker chat** to follow that child in Paseo, even before it reports a thread. Pull requests still open on GitHub.
For a single worker, **Awaiting pickup** starts when the bridge signs the prompt. **Picked up** requires a worker turn triggered by that prompt. **Running** follows tool activity. **Turn completed** requires a successful remote turn. The assistant still checks the requested result. When only the local callback finishes, **Unconfirmed** leaves the outcome open until stronger evidence arrives.
After each turn of any Ghost Kitchen session, delegated or not, the daemon records the thread link, the newest reported pull requests, and a blocker the turn reported on the agent, so the card keeps them after long turns.
A session with no recorded thread gets its link while its first turn still runs, as soon as the relay accepts the root.
Expand recent activity for more detail. If a live subscription pauses, select **Refresh status**.
### Walkthrough for worker chats

1. In a paired Paseo web or desktop app, open an assistant conversation with a delegated worker. Select **Open worker chat**. Check the existing transcript and follow a new reply. Return and repeat. The same session should open without sending a prompt.
2. Ask the assistant to show an older direct handoff by task name. The assistant reads the original thread and calls `show_worker_chat`. The button alone performs no import. Tap it to open the existing session or import its history in the bound workspace through `thread.open`. Open it twice and check that the session list grows by at most one.
3. Try an inaccessible thread or disconnect the daemon. Check for an in-app error, restore access and use **Try again**. If the child is unavailable, refresh its status or ask the assistant for the existing thread by name. Never resend the task for navigation.

After `/fresh`, a saved alias can refer to a newer conversation. Archived opens use the requested root directly. If a moved session still occupies that root as its native handle, Paseo refuses the open. Refresh the card or ask for the current conversation. Opening a chat never resends the task.

Roll out the updated daemon image and reload the plugin in paired apps. Reopen assistant sessions to load the new tool and instructions.


### Selected attachments

The daemon reads the files selected for the current prompt and passes their contents to the provider.
The assistant receives the extracted content and has no read access to the daemon's upload directory.

| File types | Content sent | Limits per prompt |
| --- | --- | --- |
| Markdown, plain text, JSON/JSONL, CSV/TSV, YAML, logs, and file-picker PNGs | UTF-8 text or native image input | 1 MiB per file, 2 MiB total |
| PDF | Selectable text | 20 MiB of PDF and Excel files combined, 256 KiB of extracted document text |
| Excel (`.xlsx`, `.xlsm`, and Excel 97–2003 `.xls`) | Sheet names and cell coordinates with values or formulas | Shares the PDF limits |

Attach up to eight files across these formats.
If a PDF has no selectable text, attach an OCR copy or upload its pages as images.
The document reader runs without access to the daemon home or network.
It reads modern Excel formulas as text and uses stored cell results in legacy Excel files.
Formulas and macros are inert.
Symlinks, inconsistent file sizes, unreadable documents, and files above the limits fail the prompt.
Other binary file types retain their existing path-reference behavior.

For remote Ghost Kitchen providers, the signed channel message includes the extracted text as literal attachment content.
The existing session selects the destination channel and thread. Channel membership controls who can read the message.
The typed prompt, attachment labels and formatted file contents must fit in 256 KiB together.
The complete signed message, including tags and JSON escaping, must fit in 320 KiB.
The bridge rejects oversized prompts before posting. Upgrade the Sandbox manager before the daemon so larger mentions can launch a worker.
The bridge resolves notifying mentions from the typed prompt alone.
Recovery can reuse text attachments in their original channel. If `/fresh` routes to a different channel, attach the files again.
Image uploads retain the existing native image path.

### Codex sandbox prerequisite

Codex runs with read-only filesystem access and disabled command networking.
The managed ChatGPT assistant approves tools from the bundled Ghost Kitchen MCP server and MCP servers supplied by Paseo by default.
Explicit workflow tool grants still limit the tools exposed to a workflow.
Shell escalation and permission expansion are disabled.
For **Full Access** and implementation work, hand off to a Codex agent in an isolated Ghost Kitchen sandbox.
Image-owned requirements prevent full-access mode and deny reads of credential files and process environments.
Codex shell processes receive no gateway, Git, model, or pairing credentials.
Its scoped `buzz_read` tool provides authenticated reads and code fetches through the existing CLIs.
The `buzz_write` tool submits messages, workflow changes, and relay-memory writes with the exact text supplied inline.

Codex uses bubblewrap, which needs unprivileged user namespaces. The default container syscall filter blocks those operations.
The image supplies a capability-free OCI seccomp profile derived from [Moby's pinned default](https://github.com/moby/profiles/blob/f862455628f78f84c937e967e4a03902fb1dee11/seccomp/default.json).
The build verifies its checksum, evaluates capability and architecture conditions, and adds only bubblewrap's namespace operations.
The container must remain non-root, with all capabilities dropped and privilege escalation disabled.
Mount operations remain unavailable in the host user namespace.

Before starting hosted daemons, install `/etc/paseo-buzz/seccomp.json` as kubelet's `paseo-codex.json` Localhost profile on each daemon node.
Use an operator-controlled node installer for new autoscaler nodes; never grant the assistant a host filesystem mount.
Keep the namespace's restricted Pod policy. Select the Localhost profile only for the daemon container; backup and restore helpers retain RuntimeDefault.
The bundled profile requires Linux 4.8 or newer and supports the image's amd64 and arm64 architectures.

```mermaid
flowchart LR
  Client[Paseo client] <-->|WSS encrypted frames| Relay[Paseo relay /ws]
  Relay <--> Daemon[Personal daemon: Claude or ChatGPT and code reads]
  GitHub[Token-permitted GitHub repositories] -->|read-only partial clone and fetch| Daemon
  Daemon <-->|WSS signed messages| Ghost Kitchen[Ghost Kitchen relay]
  Ghost Kitchen <--> Sandbox[Sandbox: writes, builds, tests and pushes]
```

The daemon reads code, reviews changes, and sends briefs or suggested diffs as ordinary Ghost Kitchen messages.
The sandbox decides which suggestions to apply and pushes a branch for review.
User-visible changes should include a sandbox-produced walkthrough video in the thread.
The daemon does not run the site or expose a sandbox development server.

See [workspace records](workspace-records.md) for owner-managed Paseo workspace commands and the shared reader contract.

## Identity and access

The manager stores pairing credentials and the distinct gateway key in `paseo-daemon-<developer>` in namespace `buzz-paseo`.
The owner's private key never enters the pod.
The pod has no IAM role, automatically mounted Kubernetes token, or sandbox credentials.
The owner runs `buzz paseo setup` to enroll, create the daemon, and grant the gateway.
Grant and membership are separate: admit the gateway to the workspace and each required channel, including its recording channel.
A gateway grant conveys no delegated access to the owner's DMs, profile, or administrative privileges.

The `buzz-profile` plugin gives the gateway key its own Ghost Kitchen profile name, so its posts show a name instead of a pubkey prefix.
At startup it reads the display name of `BUZZ_PASEO_OWNER` and publishes `<owner name> (Paseo)`, for example `Taylor (Paseo)`.
The profile carries `["buzz-gateway", <owner>]` (`buzz users set-profile --gateway-for`), the gateway's half of the two-sided binding; the owner's live kind `30181` head is the other half. The about line also names the owner's pubkey, for people; no reader binds by it. The profile claims no owner authority on its own.
If the gateway already has that name, the plugin writes nothing; a renamed owner renames the gateway at the next start.
Until the gateway is a relay member, or while the owner has no name, it retries with exponential backoff (1 minute up to 1 hour) for 24 hours.
Without `BUZZ_PASEO_OWNER`, the plugin is disabled.

See [the enrollment runbook](../../remote-agents.md) for the existing commands and pairing password retrieval.

For code reads, supply a fine-grained GitHub token with `contents: read` and `pull_requests: read`, with no write permissions.
It must cover the same repository set the Ghost Kitchen agents can read.
Provision a separate token; never reuse the agents' existing write-capable token.
Secret data `github_read_token` maps explicitly to `GITHUB_READ_TOKEN` through Terraform's `secretKeyRef`.
The manager preserves this field; it never copies the sandbox profile's broader GitHub credential.
A single token remains the default. When explicit owners are configured,
the same projection carries a compact JSON object keyed by lowercase owner.
The optional empty key holds the default. Git selects by repository path.
Only the default is exported as `GH_TOKEN` for ownerless discovery.
The controller's separate projected App credential retains precedence.
Repository search still requires the upstream GitHub CLI; the managed image does not install it.
Paseo uses `gh repo list` and `gh search repos` for repository discovery.
The Git credential helper still requires a repository path.
Configure `GITHUB_READ_TOKEN_REPOSITORIES` separately as a JSON array of repository names, such as `["your-org/private-repo"]`.
This nonsecret list is a startup prefetch manifest: these repos get cloned and registered as projects.
Everything else the token permits is still readable on demand; the manifest is not an access gate.
It permits at most 64 unique `owner/repository` entries and 16,384 encoded bytes.
Names match case-insensitively; URLs, traversal, and extra path segments are refused.
The credential helper requires HTTPS `github.com` and a canonical `owner/repository` path; Git passes paths through `credential.useHttpPath=true`.
A missing or empty manifest does not restrict credential delivery.
Without a token, an empty manifest permits anonymous public clone/fetch; a non-empty manifest refuses startup.
Private repositories still require a valid token with matching GitHub permissions.
The wrapper refuses broad `gho_` or classic `ghp_` tokens.
Token syntax cannot prove its permissions: the developer must verify the repository and read-only scopes in GitHub.
If the token permits writes, the daemon can push with that token; the runtime does not override its GitHub authority.

**The GitHub token's scope is the security boundary.**
Provider tool restrictions reduce mistakes; they are not a security boundary once a provider has a shell.
The container uses a read-only root filesystem, an unprivileged UID, dropped capabilities, and a one-CPU limit.
It carries no package managers, compilers, build/test tools, or scanners.
Node remains necessary for the upstream daemon and plugin runtime.
Analysis tools include jq, Python 3, sqlite3, xxd, file, tree, unzip, zstd, less, fd, column, and hexdump.
`fd` links to Debian's `fdfind`. Debian's [yq package](https://packages.debian.org/bookworm/yq) uses jq filters through Python; it is not mikefarah/yq.
Python supports standard-library analysis; the image adds no pip or user-installed Python packages.
Never install packages or execute repository scripts here.

## via client and enrollment prerequisite

The image packages via 0.6.1 for Linux amd64 and arm64, built statically with musl from SHA-256-pinned source at `87d1301158d9c1ac585110869f8bb993b15270da`.
It was the latest published release when checked on 2026-11-14.
The published Linux binaries require glibc 2.39, which the daemon runtime does not provide.
The source download and locked build run in a separate Alpine builder; no installer or package manager is added to the runtime.

1Password CLI 2.34.0 is checksum-pinned per architecture at `/opt/agent-tools/op`.
Only the via wrapper adds that directory to PATH; no Sandbox op wrapper is included.

`via` selects `$HOME/.config/paseo/via.toml`, separate from the Sandbox's enrolled profile.
`via version` and `via --help` work before enrollment.
`via capabilities` fails when that daemon profile is absent; it never falls back to the Sandbox profile or via's default configuration.
The wrapper clears any inherited `OP_SERVICE_ACCOUNT_TOKEN` and loads only `$HOME/.config/paseo/op-token`.
It never reads `~/.config/buzz-agent/*`.
The wrapper selects credentials; provider permissions enforce access.

### Daemon enrollment contract

Create a dedicated **Paseo Daemons** vault and a service account with read access only to that vault.
The daemon has a shell and can read every item in this vault.

| Item | Field | Provider permission |
| --- | --- | --- |
| Grafana Staging Viewer | credential | Grafana Viewer service-account token |
| Kubernetes Staging View | credential | Kubernetes ServiceAccount token bound to `view`, without Secrets access; store its PEM CA in the same item as `ca` |
| Argo CD Staging Read Only | credential | Argo CD read-only role token |

Never reuse the Sandbox vault, service-account token, or profile.
Linear is excluded because it is being decommissioned.
API responses and logs may contain sensitive data; provider read permission does not guarantee credential-free responses.

Enrollment accepts `paseo.via_profile` as TOML text and `paseo.op_token` as the dedicated service-account token.
Both values go only into the daemon Secret, separately from the worker profile.
Apply the daemon file mounts before rolling out the reaper with via enrollment enabled.
Omit both to preserve them, send both strings to replace them, or send both as null to clear them.
A partial pair is rejected before any write.
`buzz paseo setup --update` reads the TOML from a supplied file path and prompts for the token; enter `CLEAR` for both prompts to remove it.
GPUI offers separate Paseo fields; leave both blank to preserve the pair or enter `CLEAR` in both to remove it.

The infrastructure configuration change mounts these Secret keys as one optional, read-only directory, readable by UID 1000, and sets `PASEO_CREDENTIALS_DIR` to it:

| Secret key | File in `PASEO_CREDENTIALS_DIR` |
| --- | --- |
| `via_profile` | `via.toml` |
| `op_token` | `op-token` |
| `codex_login` | `codex-login.json` |
| `BUZZ_PASEO_WORK_ACCOUNTS` | `work-accounts.json` |

Do not mount the worker Secret or use `envFrom` for these credentials.
Do not use `subPath` mounts into the home volume: for an absent optional key, kubelet creates a root-owned directory at the target path, which persists on the volume and blocks the later file mount.
A directory mount shows absent keys as absent files and refreshes rotated or cleared values without a Pod restart.
Without `PASEO_CREDENTIALS_DIR`, the wrapper reads the same file names from `$HOME/.config/paseo`.
Work accounts and shared ChatGPT sign-in default to files under `/etc/paseo-buzz/credentials`, never the home volume. The entrypoint unsets `BUZZ_PASEO_WORK_ACCOUNTS` if it arrives as an environment variable.
After mounting the pair, exercise one read per service and verify provider-denied writes using isolated fixtures.

Sample daemon profile (replace all three endpoint placeholders with approved reachable staging HTTPS endpoints):

```toml
version = 1

[providers.onepassword]
type = "1password"
account = "teamvoltage.1password.com"

[services.grafana-staging]
description = "Read-only staging Grafana"
provider = "onepassword"
[services.grafana-staging.secrets]
token = "op://Paseo Daemons/Grafana Staging Viewer/credential"
[services.grafana-staging.commands.api]
mode = "rest"
base_url = "https://REPLACE_WITH_STAGING_GRAFANA_ENDPOINT"
method_default = "GET"
[services.grafana-staging.commands.api.auth]
type = "bearer"
secret = "token"

[services.kubernetes-staging]
description = "Read-only staging Kubernetes"
provider = "onepassword"
[services.kubernetes-staging.secrets]
token = "op://Paseo Daemons/Kubernetes Staging View/credential"
[services.kubernetes-staging.commands.api]
mode = "rest"
base_url = "https://REPLACE_WITH_STAGING_API_ENDPOINT"
method_default = "GET"
[services.kubernetes-staging.commands.api.auth]
type = "bearer"
secret = "token"

[services.argocd-staging]
description = "Read-only staging Argo CD"
provider = "onepassword"
[services.argocd-staging.secrets]
token = "op://Paseo Daemons/Argo CD Staging Read Only/credential"
[services.argocd-staging.commands.api]
mode = "rest"
base_url = "https://REPLACE_WITH_STAGING_ARGOCD_ENDPOINT"
method_default = "GET"
[services.argocd-staging.commands.api.auth]
type = "bearer"
secret = "token"
```

The HTTP method default is a convenience, not a restriction.
Each provider must deny writes even when the caller explicitly supplies another HTTP method.
Export the Kubernetes item’s `ca` field as a PEM certificate in a separate deployment ConfigMap.
Provide it as `kube-ca.crt` in `PASEO_CREDENTIALS_DIR` (or `$HOME/.config/paseo`), readable by UID 1000.
When present, the wrapper combines this CA with the system roots.
It writes the result atomically to `$HOME/.cache/paseo/ca-bundle.pem`.
It serializes cache preparation with a file lock and compares both root sources against the cached contents before each call.
Changed contents replace the cache atomically, including when a ConfigMap rotation preserves timestamps.
It releases the lock before setting `SSL_CERT_FILE` for via and its children.
The final `exec` preserves stdin, terminal and signals.
The cache contains public certificate roots and remains available between calls.
Without the optional CA file, trust behavior is unchanged. Never disable certificate verification.
Use GET requests for Kubernetes reads; the ServiceAccount’s RBAC `view` binding is the authorization limit.
Rotate expiring Kubernetes tokens before expiry and enroll the replacement pair.
Assistant shell calls retain the existing Paseo approval behavior.

## Read-only code workflow

```bash
paseo-code clone voltagecloud/ghost-kitchen
paseo-code fetch voltagecloud/ghost-kitchen review/branch
paseo-code diff voltagecloud/ghost-kitchen origin/main HEAD
paseo-code show voltagecloud/ghost-kitchen origin/review/branch
paseo-code view voltagecloud/ghost-kitchen review/branch
```

Clone and fetch always request `--filter=blob:none` and disable tag fetching.
Clone materializes the initial checkout; Git fetches file contents on demand.
Checkouts live under `$HOME/code/<owner>/<repository>` and disappear with the pod.
Open this directory in Paseo's file and diff views.

`paseo-workspaces` reads `buzz paseo workspace list --owner <BUZZ_PASEO_OWNER>` every 60 seconds.
The CLI validates owner signatures, workspace markers, channel policy, directory names, ordering, and caps.
The daemon does not parse relay events.
Each accepted workspace becomes a non-Git project at `$HOME/workspaces/<directory>`.
Literal slug directories and hashed names come directly from the shared Rust implementation.
Rootless workspaces need no repository.

The daemon registers `~/buzz` and every workspace root before manifest cloning.
Paseo labels the local fallback project **Restored threads** and the daemon working directory `~/assistant` **Assistant sessions**. The latter includes Order Up worker sessions. The daemon leaves custom project names, checkout labels, relay channels and session paths alone.
Workspace directories stay empty; their `cwd` selects the session's posting channel.
`buzz-source` entries are prompt context, not source views or prefetch requests.
The assistant clones a needed repository with `paseo-code clone owner/repository` and reads under `~/code/<owner>/<repository>`.
The existing one-time manifest prefetch and `paseo-code scope` behavior remain in place.
Repositories outside this startup prefetch manifest remain readable on demand when the token permits them.
Existing checkouts are not fetched or reset automatically.

Upstream `resolveScopedPath` restricts the file explorer UI, not the daemon's direct Read, Glob, Grep, diff, or show operations.
External directory links fail that UI boundary, and Grep does not follow source symlinks by default.
Workspace worktrees would add checkouts solely for a file-tree affordance; the daemon's standing instructions forbid repository writes and commits.
The owner therefore removed source materialization from design section 4.4.
Two empty workspace roots still register as separate non-Git projects.
Upstream displays a non-Git root's last path segment literally: `payments-review` stays `payments-review`.

### Shared channels

`paseo-workspaces` calls `workspace list --owner <owner> --with-shared`.
Each `shared` entry becomes a non-Git project at `$HOME/workspaces/@<uuid>` (mode 0700), labelled with the relay channel name by the same label logic as owned workspaces.
The daemon accepts a directory only as `@` plus a canonical lowercase UUID, and at most 32 shared entries; anything else fails the whole read, which changes nothing.
Owned workspaces win on conflict.
A shared channel missing from a successful list leaves the active set, and its folder stays.
The folder is removed only when empty, by the same retired-directory cleanup as owned workspaces; user files are never deleted.
A failed list changes nothing.
If the CLI rejects `--with-shared` (older CLI), the daemon reads the owned-only array and leaves shared state untouched.
On-demand clones under `$HOME/code` are unchanged.

Each sync also sets a workspace project's Paseo label from the workspace record's `name`, with `paseo project rename` (Paseo's own project display name; no Paseo files are edited).
The label is the name without control or invisible format characters, cut to 64 characters and trimmed, as `speakers::name` cleans profile names.
A record without a name (the CLI reports its slug), or whose name leaves nothing visible or equals the directory, keeps Paseo's default, the directory name.
A Paseo name that already equals the label is in sync, whoever set it.
Otherwise the daemon expects the directory name until it applies a label, and afterwards the last label it applied.
Any other name was set by hand in Paseo, including a cleared name: the daemon logs it once, marks that workspace manual, and does not relabel it while its name differs.
Renaming the workspace to the label Paseo shows hands the label back to the daemon.
A workspace created before this behaviour existed therefore gets its label on the first sync only if Paseo still shows its directory name, or already shows that label.
A project that Paseo re-creates under a new id starts again from the directory name.
The daemon saves a label as pending before it writes it, so a write that lands after a crash or a lost reply is not mistaken for a hand edit.
A failed write is logged and retried after 1 minute, doubling up to 1 hour; the remaining writes wait for the next tick.
Label updates follow the directory and state writes. The daemon skips label updates when there are no workspaces.
Retired workspaces keep their label. Entries live in `labels` in `$PASEO_HOME/buzz-workspaces.json`; a lost entry can only release a label, never overwrite one.
Paseo stores the label in its project registry, and it survives daemon restarts.
Paseo broadcasts the registry change to every connected app, so open apps show the new label without a reload.

A failed workspace or manifest read changes nothing.
Overlapping sync ticks are skipped; failed operations retry on the next tick.
Removed or invalid workspaces retain their project registration and directory.
The daemon retains at most 32 unused retired directories, plus directories used by live agents.
Cleanup only removes empty retired roots and rereads live agent records before each removal.
Unreadable or incomplete agent records disable cleanup.
The daemon never removes shared clones under `$HOME/code`, including on-demand clones; they remain as long as the home does.
Retirement timestamps, active directory names, and label entries are stored under `$PASEO_HOME/buzz-workspaces.json`.
All of this lives in the daemon's home; on a new, empty home it is rebuilt from the relay.

Fetch with a branch updates `origin/<branch>` and detaches the checkout at that fetched branch.
It refuses to overwrite local changes and creates no worktrees.
The developer compares the current branch against `origin/main` in Paseo's diff view.
Fetch without a branch refreshes remote refs without changing the checkout.
View fetches one branch and puts it in a detached worktree at `$HOME/code/<owner>/<repository>@<branch>`, beside the checkout.
It clones the repository first when needed and never moves the main checkout.
A later view of the same branch moves the existing worktree to the fetched head and discards changes to tracked files there.
View accepts repositories outside the startup prefetch manifest and refuses a branch whose view would nest inside another view.
The PA runs clone, fetch, diff, and show without approval.
`view` is not on the PA's allowlist, so the PA must get the developer's approval for each `paseo-code view`; the bridge, a provider process, is its intended caller.
The bridge passes `--inherit-process-group` so Git stays inside its bounded process group.
Deploy this helper before the file-view bridge; older helpers reject that flag before starting Git.
Claude's Read, Glob, and Grep tools remain available; Write and Edit tools are disabled.
The helper has only clone, fetch, diff, show, and view operations.
The credential helper sends credentials only to canonical HTTPS `github.com` repository paths, outside argv, URLs, and repository config.
Git hooks, submodule recursion, automatic maintenance, and non-HTTPS transports are disabled by generated configuration.
Git operations have a three-minute process-group deadline.

The default assistant prompt asks sandbox agents to apply changes, build, test, scan, and push.
Native terminals and workspace script tools are disabled.

## Providers and configuration

`BUZZ_PASEO_AGENTS` adds at most 64 ACP providers:

```json
[{"id":"brokkr","label":"Brokkr","agent":"<64 hex characters>","channel":"<UUID>"}]
```

Each provider runs `buzz acp-bridge --agent <key> --owner <owner key>`, with an optional legacy `--channel <UUID>`.
A session’s workspace selects its posting channel.

With `BUZZ_PASEO_OWNER` set, the daemon adds one more provider, `buzz-threads` (**Ghost Kitchen threads**).
It runs `buzz acp-bridge --threads --owner <owner key>` and needs no entry in `BUZZ_PASEO_AGENTS`.
By default `config.json` holds the whole bridge entry, and a session shows the thread as labelled text. The `buzz-channels` plugin also registers `buzz-threads` with `registerProvider(runAcpProvider(…))` (`runAcpProvider` comes from `@getpaseo/plugin/server/acp`), but the daemon ignores that registration while the `config.json` entry has `extends`.
Set `BUZZ_PASEO_PLUGIN_PROVIDERS=1` to let the plugin own the provider: `config.json` then holds only an override without `extends`, and the plugin's transformer shows the [thread view](#thread-view). The image leaves the flag unset until its contract test covers that path. Both the override and the plugin's command blank the secrets the bridge does not use.
An agent entry cannot use the id `buzz-threads`.

| Action in Paseo | Result in Ghost Kitchen |
| --- | --- |
| **Import session → Show all**, provider **Ghost Kitchen threads** | Lists every thread of your workspace channels. Opening one replays it with each author labelled. |
| Explicit **Ghost Kitchen threads** launch in a workspace | Its first message starts a thread in that workspace's channel. No agent is mentioned. |
| A message without `@Name` | In a thread you or your gateway started with one of your agents, follow-ups keep addressing that agent after it replies. If anyone else has joined the conversation or been addressed, mention the agent explicitly. A plain post then ends with a reminder. |
| A message with `@Name` of an agent | Wakes that agent, including a teammate's shared agent. The turn stays open until it replies. |
| A message with a name that matches no member, or several | Fails. Nothing is posted. |

The teammate's sharing grant and your gateway delegation still decide whether a mentioned agent accepts the task.
You see a teammate's agent's thread replies, never its tool calls: its telemetry is encrypted to its owner.
Startup restore skips this provider. The [thread watcher](#thread-watcher) imports recent threads once the app subscribes.
Its running bridges share the 40-process budget in [Conversation restore](#conversation-restore).
The personal assistant can use this provider too. Ask it to start a thread in a workspace channel and guide your agents, or a teammate's shared agent, there.
Its prompt tells it to name each agent with `@Name` and to read the labelled replies before the next instruction.
The assistant starts new threads through this provider without per-message approval.
To reply in an existing thread, it can use the scoped `buzz_write` tool with `--reply-to`.
The assistant reads worker profiles and workspaces on demand. For repository sources, it uses the owner-scoped workspace listing. Delegation passes the selected `workspaceId` to `create_agent`.

When you open or resume a foreground assistant in an owner workspace, the channels plugin checks posting membership and adds the current worker labels to that session only. A 2.5 second deadline on the CLI keeps a stalled relay from holding up startup. When verification fails, the assistant sees an explicit unknown status and can retry the lookup. The plugin skips shared channels, background sessions, history and worker opens.

For a named worker in your workspace, the assistant uses `buzz_read` with operation `workspace_workers` and arguments such as `["sales", "Casey"]`. The first argument is the exact directory returned by `workspaces`. The second is an optional case-insensitive part of the name, label or provider ID. The CLI checks the active workspace, signed channel roster, posting roles, owner attestations and archive state. The tool matches these workers to the mounted roster by public key and checks each provider against the applied bridge command, owner, label and channel binding. A stale mapping leaves the whole lookup unverified. It returns only launch labels, names, providers and the model. A legacy provider bound to a different channel is excluded.

Multiple matches need clarification. A failed lookup leaves membership unverified. A successful lookup describes posting membership and leaves team rules and launch permissions in place. It sends no messages and changes no memberships.

Hosted Codex defaults to automatic compaction at 131,072 tokens. For a separate objective the assistant starts a fresh worker thread. Both native providers can pass an exact title, project display name, or directory slug as `name` to `list_workspaces`. Multiple matches still require disambiguation.

`create_agent` subscribes the assistant to each worker it starts. Before it prompts another worker, the assistant calls `subscribe_agent`. It then returns the thread location. Paseo delivers completion, error, and permission notifications. A direct Ghost Kitchen message has no Paseo completion callback.

#### Delegated worker watch

Paseo calls the assistant back only when a prompted turn of the worker ends. Two things escape that callback:

- A question the worker posts after its turn ended: in a later turn, or after the bridge ended its turn on the grace or silence timeout. A plain reply mentions no one, so **Ghost Kitchen mentions** does not carry it either.
- A turn that vanishes: the bridge or the daemon restarts while it runs, so it never ends and nothing reports it.

A failed turn reaches the callback, but only as an error: it does not say whether the worker came back or really ended.

The `buzz-channels` plugin closes these gaps (`channels/server/delegated-watch.mjs`). It tracks each delegated child of an owned single-agent bridge provider from Paseo's hooks: its parent, the worker's key, its thread, and its current turn and outcome. It keeps them in `$PASEO_HOME/buzz-delegated-watch.json`. Every 60 seconds, from plugin start and without waiting for a hook or an app, it reconciles each child with evidence:

- Paseo's view of the child through the `paseo` CLI (`agent inspect`, `agent logs`).
- The thread through the gateway's `buzz messages thread`: worker posts, and the Sandbox manager's notices. The manager signs them with the agent key and replies to the prompt they answer.
- Turn transcripts through `buzz agents turn`.

It queues each notice into the parent as a message from the child (`paseo agent send --behavior queue` with `PASEO_AGENT_ID` set to the child). That wakes an idle parent and waits for a running turn to end. A notice names the worker, the task, where to open the worker chat, what was observed, and the action:

| Notice | When | Ends with |
| --- | --- | --- |
| **Waiting on an answer** | The worker's newest post after its last prompt asks something: a line ending in `?` outside code and quotes, `Question`, `Blocked`, `Decision needed` or `Needs your …`, a mention of the owner, or a `waiting`, `needs-you` or `blocked` progress summary. The worker has been quiet for 60 seconds, nobody else has posted since, and the turn's timeline did not already show the post. | Anyone else posts, the worker is prompted again, or it posts something that is not a question. |
| **Lost contact (unconfirmed)** | A turn failed (for example the bridge's 120-second silence error). Or a turn vanished: seen running, then idle with no end after 2 minutes, and no transcript of that prompt's turn. Or the manager replied to the prompt "Agent startup could not be confirmed". | **Contact restored** on a matching successful transcript, even during the bridge’s silence gap. **Ended (confirmed)** on a manager notice replying to the prompt. A new prompt clears the alert. |
| **Ended (confirmed)** | A manager notice replying to the current prompt: the session ended, or the worker did not start. A delayed reply to an earlier prompt does not change the current card. A verified abandonment still alerts the original parent once and offers the original chat. When the completed turn already showed a session-ended notice, the card records it but the parent is not told twice. | A new prompt. |

Before submission the single-agent bridge emits a reserved `Buzz prompt signed` timeline item with the channel, thread and prompt IDs. This identifies the request across restarts without claiming the relay accepted it. The watcher requires the bridge prompt ID in the transcript’s triggering events and a successful stop reason. When prompt timing is available, the turn must start no more than 10 seconds before the prompt and end after it. If the ID is missing, the watcher retries the timeline lookup and keeps the alert and its escalation active. Worker posts alone cannot confirm recovery.

If another thread held the subscription on every attempt and the manager recorded no launch, it reports the reservation. After that refusal or a confirmed abandonment before startup, the assistant checks for a later pickup or replacement. It may reassign unclaimed work once within the developer's original authorization. Uncertain startup, a permission failure or lost contact never triggers this fallback.

A completed or canceled turn, a running turn however quiet, and a reconnect inside the bridge's own window raise nothing. The watch has no view of the worker's heartbeats (they reach only the bridge), so it never calls a running turn lost; the bridge's own silence error covers a turn whose heartbeats stop. Archiving the worker ends its watch; Paseo also closes a session whose prompt failed, so closing does not.

The handoff card shows the open state (**Waiting on an answer**, **Lost contact**, **Ended**) once Paseo has handed the plugin its API (any hook or app subscription).

The owner gets one Paseo notification with the state and a native session target when:
- the worker posts a `needs-you` summary
- the parent is archived or gone
- a notice fails five deliveries
- a question stays open for 15 minutes
- lost contact stays unresolved for 20 minutes

A mention of the owner is left to the mentions inbox. A rejected or rate-limited notification is retried up to five times.

Each notice has a key, and the state file keeps the handled keys, so replays, reconnects and daemon restarts repeat nothing. A notice is marked attempted, and saved, before it is sent. After a crash, an attempted notice is looked up by its marker in every parent timeline item since the attempt (`paseo agent logs --since`). It is sent again only if it is missing there and the parent has been idle for a minute, because a queued message joins the timeline only when the parent's turn ends.

A new prompt to the worker, or an answer, withdraws a notice not sent yet. A notice that may already have been sent is only looked up, never sent again. Each pass works on a draft of the child's record. It keeps the draft only if no hook (a new turn, a turn's end, an archive) changed the record meanwhile, and checks again before every send, notification and card write. A relay read that fails does not hold back a notice that Paseo's own evidence supports. An unreadable state file stops delivery until it is fixed or removed.

A child delegated before this feature is tracked from its next turn. `test-delegated-watch-daemon.mjs` runs the plugin in a real local Paseo daemon with `PASEO_TEST_PREFIX`.

New native assistant sessions default to medium reasoning effort. Explicit session or profile settings can select higher effort.
The hosted Codex configuration omits the Pages, Sites, Visualize, and Work Pets skills from its catalog.
The agent watcher requests refreshes without a restart; the daemon serializes configuration writes with native profile edits.
Each provider declares one preselected model, so the model picker does not ask for a choice; the bridge offers no ACP model selection.

New or changed agents need no daemon restart when Terraform mounts the daemon Secret's `BUZZ_PASEO_AGENTS` key at `/etc/paseo-buzz/agents/agents.json`.
`paseo-agents-watch` watches the parent directory for file changes and Kubernetes Secret rotations. It also reconciles every 30 seconds to recover from missed events.
Each check validates the list with the startup builder (`providers.mjs`).
Only changed configuration, managed-profile drift, or a pending failed reload requests `paseo reload`.
The daemon reconciles providers and native profiles inside its configuration queue.
Kubernetes refreshes the mounted file about a minute after the manager updates the Secret, so a new agent appears within about two minutes.
An invalid list is logged and the current providers stay; a failed reload is retried on the next check.
Without the mount, reconciliation uses the current configured owned providers.
The bridge receives the gateway key and relay URL, without model, pairing, or GitHub credentials.
The bridge in #149 supplies relay-backed session list/load; #154 supplies gateway authority.
The final image must include current #149, #154, and manager #150 through the adopted core stack.
No parked feature is required.

| Variable | Contract |
| --- | --- |
| `PASEO_PASSWORD` | Required, at least 16 characters. |
| `PASEO_SERVER_ID` | Required stable `srv_` identifier. |
| `PASEO_DAEMON_KEYPAIR` | Required matching Curve25519 `{v:2,publicKeyB64,secretKeyB64}`. Written mode 0600, then removed from the environment. |
| `BUZZ_PRIVATE_KEY` | Required gateway signing key. Never the owner or sandbox key. |
| `BUZZ_PASEO_OWNER` | Owner public key; required with remote providers. Missing disables relay memory. |
| `BUZZ_PASEO_AGENTS` | Optional JSON array above. Missing or `[]` enables no remote providers. |
| `CLAUDE_CODE_OAUTH_TOKEN` | Optional Claude subscription credential. Enables the Claude personal assistant. |
| `CODEX_ACCESS_TOKEN` | Optional ChatGPT workspace Codex access token. Enables the ChatGPT personal assistant. |
| `GITHUB_READ_TOKEN` | Optional fine-grained `github_pat_...` credential. Missing permits anonymous public clone/fetch with an empty manifest; a non-empty manifest fails startup. |
| `GITHUB_READ_TOKEN_REPOSITORIES` | Nonsecret startup prefetch manifest of `owner/repository` paths cloned and registered as projects; default `[]`, at most 64 entries and 16,384 bytes. Other token-permitted repos remain readable on demand. |
| `BUZZ_RELAY_URL` | Default `wss://relay.example.invalid`; WSS only. |
| `PASEO_RELAY_ENDPOINT` | Default `relay.example.invalid:443`, without a scheme or path. |
| `PASEO_RELAY_PUBLIC_ENDPOINT` | Defaults to the relay endpoint and appears in pairing offers. |
| `PASEO_RELAY_ENABLED` | Must be `true`. |
| `PASEO_RELAY_USE_TLS`, `PASEO_RELAY_PUBLIC_USE_TLS` | Both must be `true`. |
| `BUZZ_PASEO_RECORD_CHANNEL` | Optional channel UUID. Missing disables recording with a startup diagnostic. |
| `BUZZ_MANAGER_PUBKEY`, `BUZZ_MANAGER_CHANNEL` | Optional manager identity and channel; set both or neither. |
| `PASEO_LISTEN` | Default `127.0.0.1:6767` for in-container tools and health checks. |
| `HOME`, `PASEO_HOME` | Defaults `/home/paseo` and `$HOME/.paseo`. |
| `PASEO_WEB_UI_ENABLED`, `PASEO_DICTATION_ENABLED` | Disabled; generated configuration also disables voice. |
| `DISABLE_AUTOUPDATER`, `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` | Defaults `1`. |

Malformed present values refuse startup with exit code 64, without printing secrets.
Without either model token, the daemon still offers its enrolled Ghost Kitchen remote providers.
The obsolete host-tools switch has no effect; terminals stay disabled.
Pairing links use `https://app.paseo.sh` even when the daemon's local web UI is disabled.
Desktop, mobile, and web clients use the relay endpoint embedded in the offer.

### Codex models

The native Codex picker has no model list of its own. Paseo asks the pinned
Codex app-server for `model/list`. For a ChatGPT account, including the
`CODEX_ACCESS_TOKEN` account, Codex lists only what the account's provider
catalog returns. Codex sends its own version with that request, and the
provider leaves out models that need a newer Codex. A new model therefore
appears without an image change when the account can use it and the pinned
Codex is new enough. A model in Codex's built-in catalog that the provider
does not offer the account stays out of the picker.
For example, `gpt-6.3-astra` needs Codex 0.177.0 or later.

When a model needs a newer Codex, update `@openai/codex` in
[`../buzz-agent/package.json`](../buzz-agent/package.json); its `overrides`
entry gives the Sandbox's codex-acp the same Codex. The Sandbox image and this
image share that lockfile. Keep `@agentclientprotocol/codex-acp` at 2.1.1:
releases from 2.3.0 select the draft ACP v2 protocol when buzz-acp requests
version 2, and buzz-acp speaks v1 messages. The developer's saved model and
reasoning effort live in the daemon home and survive the update. Codex
discards a model catalog cached by another Codex version.
`test-codex-models.mjs` checks discovery against a synthetic account and
catalog. With two Codex binaries, it also checks an in-place upgrade:

```sh
node voltage/images/paseo-daemon/test-codex-models.mjs \
  /tmp/paseo-usage-fixture/node_modules/@getpaseo/server /path/to/new/codex /path/to/old/codex
```

## Conversation restore

A daemon that starts on a new, empty home has no Paseo agents, but every remote-agent conversation is still a Ghost Kitchen thread.
In staging the home is a retained volume, so restore normally finds existing records and imports nothing.
`paseo-agents-watch` restores each configured Ghost Kitchen provider at startup, and each provider that a later reload adds.
It starts when the daemon answers `paseo project ls` with `~/buzz` registered, and does not wait for repository clones.
For each provider, `restore.mjs` does these steps:

1. It restores the provider only when `$PASEO_HOME/agents` has no record of it, active or archived. It checks before and after the listing.
2. It starts the provider's own bridge command with the provider's environment and sends ACP `initialize` and `session/list`.
3. It keeps the 20 newest sessions updated in the last 14 days, reading at most 10 pages. When a later page fails, it keeps the earlier pages.
4. It runs `paseo import --provider <id> --cwd <dir> -- <session>`, newest first, with the provider's environment.

Restore applies only to a fresh home for that provider.
A conversation started in Paseo stores the bridge's own session id, not the thread id that `session/list` reports.
So a provider with any record (a kept home after a container restart, or a conversation started in Paseo) is left alone, and restore never imports a duplicate.
A provider whose entry changes in a reload is not restored again.

The directory is the listed `cwd` when it is an existing directory under `$HOME`, outside hidden directories and reached without symlinks.
An empty workspace directory is sufficient; restore never requires its source repositories.
Otherwise it is `~/buzz`, a project registered at startup.
A conversation whose repository is not cloned yet also goes to `~/buzz`.

| Bound | Value |
| --- | --- |
| ACP request | 30 seconds |
| One provider's bridge, spawn to kill | 60 seconds |
| One `paseo import` | 60 seconds |
| Whole run | 5 minutes |
| Bridges or imports at once | 2 |
| Starting and running Ghost Kitchen bridges per host home | 40 across providers, including restore and discovery |
| Bridge stdout | 4 MiB, at most 1 MiB per line |
| Daemon readiness wait | 60 polls, 2 seconds apart |
| Attempts per provider | 3: at startup, after 5 minutes, after 10 more minutes |

Each bridge and import runs in its own process group, which is killed at completion or at its deadline.
Each live Paseo agent can keep its own idle bridge process (about 7 MiB RSS each, measured without a relay connection).
The managed image limits starting and running bridges to 40 per daemon home (about 280 MiB at that idle size).
Every `buzz acp-bridge` must obtain a kernel file lock before opening the relay connection.
This includes worker and thread providers, plugin providers, discovery, imports and reopens.
An idle process holds its slot. Closed history without a process holds none.
At capacity the CLI refuses a new launch. Retry a manual open when a bridge exits.
The OS releases the slot on normal exit, startup failure or crash. A daemon restart counts any surviving holders.
Keep the files under `$HOME/.buzz-bridge-slots` in place. They carry no session history and removing a locked file would split the pool.
The local `buzz bridge-capacity` probe reports a free count and a contention marker. The probe cannot reserve a slot.
The CLI waits at most one second for the admission gate. An unavailable gate prevents launch.
Restore, the thread watcher and fallback inbox delivery serialize their final scans and automatic imports with a separate nonblocking SQLite writer lock in `$PASEO_HOME/buzz-import-lock.sqlite`.
Workspace discovery and relay reads run outside the lock. Restore waits for every import lane before unlocking, even if a sibling fails.
Before dispatch, these importers persist a hash of the provider and session ID in `$PASEO_HOME/buzz-import-pending.sqlite`.
A confirmed import clears its reservation. After a timeout or crash the daemon may still commit, so unresolved reservations count toward the 10,000-record bound until a scan sees the matching session.
A failed request that never commits can therefore reduce available capacity. Only clear stale reservations offline after stopping the daemon and all automatic importers and verifying no requests remain in flight.
The 10,000-record duplicate scan includes native and archived records. Restore resolves working directories before probing capacity and recounts before each parallel group.
Automatic importers defer on incomplete, unreadable or over-budget history. Each final scan has a ten-second deadline.
Manual and native writers do not share the lock. Starting at 9,999 records, an automatic import can pass its final scan, then a native writer can create record 10,000 before the daemon commits the import as record 10,001.
The next automatic scan defers. Only coordination at daemon creation could enforce a global ceiling.
The separate 40-process bridge limit still applies to every updated bridge launch.
Busy importers defer to their normal retry cadence. A failed history directory read prevents restore.

**Upgrade.** Replace the entire hosted image at a cold start. It enables `BUZZ_BRIDGE_ADMISSION=1` for the watcher and restore.
On Linux and macOS use one host account, a common stable home with local file locking and the updated CLI on every provider path.
Personal Setup pairs the hosted daemon. Updating Setup alone does not upgrade independently configured providers.
Older processes do not own locks. Keep the legacy unarchived-record budget on mixed installations until all legacy bridges have exited and every launch path uses the updated CLI.
An unavailable probe in managed mode pauses automatic imports. Restore retries capacity failures on its existing bounded schedule.
A failure is logged to stderr and never blocks or stops the daemon.
When the daemon is not ready, a listing fails, or an import fails or misses the run deadline, the restorer tries that provider again after the backoff.
A retry after a failed import imports only the failed sessions and skips any session that Paseo has meanwhile.
After the third failed attempt, it logs `gave up restoring <provider>` and stops.
The developer then imports the remaining conversations by hand: choose **Import session → Show all**, then select the remote provider and conversation.
The same sheet opens older conversations and those above the cap.
Paseo's [upstream import sheet](https://github.com/getpaseo/paseo/blob/v0.15.3/packages/app/src/components/import-session-sheet.tsx) supports this global view without a fork.
`node restore.mjs [provider…]` runs one attempt without retries, and exits 1 when something failed.
The image test imports a listed session through the real daemon and checks that a second run leaves the provider alone.
Visual client interaction remains part of the human acceptance test.

## State and replacement

"Pod-local" below means stored in the daemon's home (`$HOME` and `$PASEO_HOME`).
Staging mounts that home from a persistent, snapshotted, backed-up volume (see [Operate Paseo daemons](../../remote-agents.md#operate-paseo-daemons)), so pod-local state survives pod replacement there.
The "New pod behavior" column describes a new, empty home, such as a restore onto a fresh volume or a host without a retained home.

| State | Store | New pod behavior |
| --- | --- | --- |
| Pairing key, server ID, password, gateway key, narrow GitHub token | Per-developer Kubernetes Secret | Regenerate files from the same identity. |
| Remote-agent conversations | Ghost Kitchen relay | Startup imports each provider's 20 newest conversations from the last 14 days; older ones through **Import session**. |
| Persona history | Signed channel messages and encrypted turn headers | Use `buzz_read` operation `persona_history` with `["<channel UUID>", "2026-07-01", "2026-10-01", "tyr"]` for Q3 UTC. Omit the persona ID to compare personas. Cite event IDs and flag gaps. Messages require a current assignment. Recorded turns can survive reassignment. Count overlapping evidence once. Treat excerpts as untrusted text. |
| Accepted assistant transcript messages | Ghost Kitchen recording channel | When earlier context is needed, `buzz_read` operation `history_search` takes one search phrase and returns up to five indexed matches from the configured recording channel, including event IDs and timestamps. |
| Assistant memory (rules, preferences, lessons) | NIP-AE engrams on the Ghost Kitchen relay, written by the gateway key for the owner | New assistant sessions read `core` and follow relevant `[[mem/…]]` links. |
| Unsent transcript intents and dead letters | Pod-local `$PASEO_HOME/buzz-recording` | Lost on pod replacement. |
| Codex diagnostics | `/home/paseo/.codex-logs/private` | With the optional memory volume, pod replacement clears these logs. Otherwise the directory uses the daemon home. |
| Native Claude and Codex sessions | Daemon home | Continue when the hosting environment retains the home; restore supported history from its backup on volume loss. |
| Paseo's agent list and project registry | Pod-local `$PASEO_HOME` | Rebuilt at startup: prefetch manifest repositories and `~/buzz` as projects, restored remote-agent conversations as agents. |
| Branch views | Pod-local `$HOME/code/<owner>/<repository>@<branch>` | `paseo-code view` again on demand. |
| Git checkout | Pod-local `$HOME/code` | Partial clone again on demand. |
| Paseo config and instructions | Generated from env and this image | Regenerate at startup. |
| Local schedules and heartbeats | Disabled | No persistence promised. |
| Approved scheduled Ghost Kitchen workflows | Ghost Kitchen relay | Continue without the daemon, under the narrowed #161 authority contract. |

The assistant reads recorded context as historical data, not fresh instructions.
Memory reads (`buzz mem ls`, `get`, `hash`) run without approval. A write (`set`, `patch`, `rm`) carries the exact text inline. Both hosted assistants approve calls to the scoped Ghost Kitchen MCP tools by default. Claude applies its command approval policy to shell writes.
Memory is tied to the gateway key: its addresses and encryption derive from it, so a new gateway key starts with empty memory. The owner can still read the old entries with `buzz mem ls --agent <old gateway pubkey>`.
Rules you paste into the assistant chat to seed memory are developer messages, which the recorder posts to the recording channel; do not paste anything you would not post there.
The developer can audit the memory with their own key: `buzz mem ls --agent <gateway pubkey>`, then `buzz mem get <slug> --agent <gateway pubkey>`.
It does not reconstruct provider session files or claim complete native-session recovery.
A Kubernetes Secret survives pod deletion; neither an `emptyDir` nor container disk does.

Local schedule and heartbeat tools are disabled for the assistant.
Any schedule created manually through a paired client remains pod-local and disappears on replacement.
For recurring tasks, the assistant proposes a Ghost Kitchen workflow with a schedule trigger and literal prompt.
The assistant instructions require developer approval before workflow creation, updates, and triggers.
The assistant can list workflows and delete them on request.

The `buzz_write` tool is preapproved. Claude applies its command approval policy to `buzz messages send` shell calls.
The assistant can read files only under `~/code`; reads of `/proc`, `/sys`, `/etc`, `/run`, `~/.paseo`, `~/.claude`, `~/.config`, and Git or SSH credentials are denied.
These rules reduce what a prompt-injected assistant can leak; they are not a hard boundary, because the `buzz` CLI and the Git helper need the gateway key and the read token in the daemon's environment.
The gateway key's limited, revocable delegation and the read-only token are the boundary.

## Download files from a personal chat

Ask the hosted personal assistant for a named file. In Paseo web or desktop,
select **Download** next to its name. Reopening the conversation restores each
attachment from the message. The browser or desktop client controls where it saves.

The assistant follows the [file response contract](assistant.md#downloadable-files-in-this-chat).
Only completed personal assistant replies can show download controls. It creates a local Blob on
each click and revokes the temporary URL. The daemon never writes the file.
An attachment stays in the conversation history with the same visibility as its
message. Keep private data out of prompts and generated documents.

| Extension | Contents |
| --- | --- |
| `.md`, `.txt`, `.csv`, `.json` | UTF-8 text, including its original line endings. JSON must parse. CSV rejects formula-like fields and separator directives. Use a workbook for those values. |
| `.pdf` | Simple printable ASCII text, wrapped to 84 columns with 60 lines per page and at most 20 pages. |
| `.xlsx` | A single unformatted worksheet with literal strings and numbers. No formulas, macros or external data. |

Use a filename with a stem of up to 80 ASCII letters, numbers, spaces, hyphens and underscores.
Start with a letter or digit and use one extension. Each message can contain up to
four files, with 65,536 UTF-16 code units per JSON block and 131,072 per message.
A workbook supports 256 rows, 32 columns, 2,048 cells and 4,096 characters per string.
Invalid blocks show a warning. Excess file counts, oversized messages and unfinished
fences stay as ordinary chat text. Messages with signed speaker markers keep the
existing speaker renderer.

The channels plugin requires a daemon from 0.16.2 through 0.22.x and an app
from 0.16.2. Downloads require the timeline renderer and
transformer APIs and a web or Electron client with Blob downloads. Older
hosts display the original message. Native clients without downloads direct
the reader to web or desktop. Deploy the daemon image and reload the client
plugin. No extra storage or service is required.

Run `node voltage/images/paseo-daemon/test-downloads.mjs` for the attachment
contract. In a synthetic personal chat, verify that reload creates no files,
save each format by pointer and keyboard, compare the text bytes and open
the documents in independent PDF and spreadsheet readers.

## Channel activity plugin

The `buzz-channels` plugin shows Ghost Kitchen channel activity in the Paseo apps.
It is phase 1 of [Ghost Kitchen shared channels in Paseo](../../paseo-shared-channels.md).

| Surface | Shows |
| --- | --- |
| Sidebar item **Decisions needed** | Shows only while your agents are waiting for a decision. One waiting thread opens directly. Several open a list of waiting threads with **Open thread** on each card. Ordinary mentions do not count. |
| **Recently active** sidebar view | Workspaces grouped by attention and activity. Select it under **Settings → Sidebar → Sidebar view**. Expand **Older** to find quiet workspaces after seven days of inactivity. |
| Workspace row status | The workspace's most urgent thread: its state and title, and `+N` more threads that need someone or run. When none does, its newest recent quiet thread as **Quiet**. Pressing it opens that thread in the native thread view: the workspace's session bound to it, else the thread as a session (`thread.open`). A row item has no client navigation, so the thread opens through the **Ghost Kitchen mentions** screen, which shows **Opening “title”…**, then the session, or the error with **Try again**. The rest of the row still opens the workspace |
| **Ghost Kitchen mentions** screen | The standard view combines mentions from the inbox CLI with threads where an agent of yours, the daemon owner, waits on a decision by a fresh progress summary (24 hours). Another owner's agent waits on that owner, not on you. Those threads show under **Needs your attention** as `Sam's agent Scout is waiting on a decision`, with **Needs you** and **Open thread**, which opens the thread in the native thread view. They leave once the agents report another state. A mention of such a thread is one card with both lines. Progress summaries come only from public owners, so a private workspace's agents add no card; Paseo's own session attention still shows them |
| **Mention a channel member** composer item | In a `buzz-threads` session with a recorded channel: a searchable member list. On 0.21+, matching pills appear above the agent composer as you type. See [Mention suggestions](#mention-suggestions) |

The **Board** (`buzz-board`) shows **Needs you**, **In progress** and **Done today**.
Questions, decisions, permissions, your blocked agents and unread owner mentions
stay in Needs you. Paused threads keep their pause status under Done today
when updated today. Routine updates never increase the sidebar count.
Cards carry no work-type labels, such as PR or Investigation, because the Board
has no structured source for them.

In threads you started, a stopped agent summary can mark
a **New result** at the top of Done today. Opening the thread from the Board
clears the marker after navigation succeeds; a late open of an older result
does not bring it back. Expand **Team activity** to see
updates in threads started by others without a mention, your agents or a linked
run. The count includes collapsed threads. Unknown starters and incomplete mention histories stay visible.

Threads list 16 agents, plus any waiting on a decision, but the Board judges the
whole roster: the snapshot says whether you own any agent on the thread and
whether all of them stopped, and adds the newest result and your blocked or a
working agent when the list cuts them off. While the roster is incomplete or an
agent is still being verified, or with an older daemon that sends none of this,
the Board shows no **New result** and collapses nothing.

The shipped plugin has no Order Up run feed. PRs awaiting review and waiting
Order Up runs do not appear on the Board. With verified evidence of an open,
unmerged PR awaiting your decision, **Ready to check** appears between In
progress and Done today. **Checked** applies only to that PR, action, head
and request. The daemon stores checks and seen results separately by viewer,
channel and thread in `$PASEO_HOME/buzz-catchup-state.json`.

A thread opens as a session in its workspace from Board, Ghost Kitchen mentions, or the workspace row. OrderUp continues to own engineering deep-dives (Builder, Health, Evals, Providers).

### Share an assistant chat

A personal assistant chat in a workspace shows a **Private** pill above the message box. It is visible only to its owner.
Choose **Private → Share with <workspace>** to work on it with teammates. No other provider is needed.

To share from the first message, use the **Private** choice above the message box on **New workspace** (on a phone it is in the composer's settings sheet) and pick **Shared with <workspace>**.
It shows who can read the chat and who can direct the assistant. It is offered for an assistant provider when the chosen project is a workspace with exactly one channel you can post in, and the workspace is not a new worktree.
Private is the default on every visit, and changing the project or provider returns to it. Sharing is saved before the first prompt: your first message starts the thread and the first answer joins it.
If sharing cannot be turned on, the chat is not started and nothing is sent; the workspace Paseo already made keeps your draft, where you can try again or choose Private.
The same happens when the choice was made for a different provider, or when sharing takes more than 20 seconds to turn on, for example behind a slow relay.
On a phone the New workspace screen repeats the Shared audience outside the sheet. It cannot read the provider, so it says that another provider sends nothing.
Only a chat that does not exist yet can start shared. Switching an existing chat's provider, or reopening an archived one, never shares it, including after **Make private**.
A reload of a kept draft can lose the choice. The draft then shows **Private** above the message box (on a phone, in the composer's settings sheet, so open it to check before you send). To share such a chat, use its **Private** pill after sending, which keeps the first message private.
Paseo names a new workspace from your first message in a separate private session, which can happen even when the send is refused.

| | While the chat is shared |
| --- | --- |
| Posted to one thread in the workspace channel | The owner's new messages and the assistant's answers |
| Kept private | Everything before sharing, the answer being written at that moment, tool calls and reasoning |
| Withheld | A message that looks like it holds a credential, by the recorder's rules |
| Replies from people on the allow list | Become prompts in the chat, with their name |
| Replies from anyone else, and from agents | Stay in the thread. The pill counts them |

**Make private** stops both directions. Posts already in the channel stay there. Sharing again continues the same thread.

`BUZZ_PASEO_CHAT_PEOPLE` is the allow list: `[{"name":"Sam","keys":["<hex>","<hex>"]}]`. Give each person's own key and their Paseo gateway's key, because replies from Paseo are signed by the gateway. When it is unset or invalid, only the owner directs the chat. A person on the list works with the owner's assistant and its access, so list only people you trust with both. The list does not grant approvals.

Shared posts carry a signed `paseo` tag and mention no one, so they wake no agent, and another shared chat never reads them as replies. After 30 teammate replies in an hour without a message from the owner, the chat waits for the owner.
While a chat is shared, `buzz paseo replies` streams its thread from the relay, so a reply wakes the assistant at once. The stream only announces a reply. The plugin then reads it and checks its signature, author and channel access. While the stream is down, the plugin reads the channel every 15 seconds; while it is live, it reads every 5 minutes in case a line was missed. State is in `$PASEO_HOME/buzz-shared-chats.json`. If that file cannot be read, nothing is posted.
`test-shared-chats-daemon.mjs` runs two real local Paseo daemons against a synthetic relay with `PASEO_TEST_PREFIX`.

### People panel

The **People** workspace panel lists the roster of the workspace's channel, for owned workspaces and shared ones (`@<uuid>`) alike, with each person's gateways under them. A gateway whose person is gone from the channel, or is a guest while the gateway still posts, is flagged.

An owner or admin of an unarchived channel can add a person from the community list (they join as a member), remove a person, and change a member or admin role. Everyone else, and any archived channel, sees the list read-only. A guest reads through the plain member list. Changes use `buzz paseo channel-members set` through your owner's grant, so gateways follow their person as the invite log records. A change that does not complete shows the CLI's reason in fixed wording, and each gateway that did not follow. The CLI refuses a change to yourself or to an owner's role (`own_key`, `owner_role`, `last_owner`), so the panel offers none and a direct call is refused too. A hosted daemon cannot assign guests: the panel says "Assign guests from Ghost Kitchen Setup".

The server half reads `buzz paseo workspace list --owner <owner>` and `buzz messages get` as the gateway.
It polls every 60 seconds, and only while an app is subscribed.
A failed read keeps the last good activity.
The app never receives a Ghost Kitchen key; the daemon sends only summaries.
**Open thread** and the workspace row call the RPC `thread.open`, which opens the live session of the thread or runs `paseo import` for the `buzz-threads` provider.
The daemon compiles `channels/index.client.tsx` and sends the bundle to each connected app.

Paseo 0.16 plugin rules that apply here:

- Put plugin modules in `client/`, `server/`, or `shared/`. Other directories fail the build.
- Export each entry's default as a hoisted `function` declaration. The host copies CommonJS exports before later statements run, so a `const` default export is `undefined`.
- Name Lucide icons by their PascalCase export, for example `MessagesSquare`. Kebab-case names fail in the app.

### Thread watcher

The server half also watches your channels for new threads and loads each one as a session in its sidebar workspace, so a teammate's thread appears without anyone opening it.
An import loads a session without a prompt. It sends no message, notification or worker request.
Both a conversation with a shared agent in the channel and a plain channel thread are visible to channel members.
Personal assistant chats, internal jobs and tool activity do not become channel posts through discovery or completion.

Use **Workspaces → Channel activity → Show threads** to see recent conversations and up to 32 quieter ones from the last seven days.
This list uses the bounded activity read, so busy channels can omit older conversations. Use **Import session → Show all** for deeper history.
**Open thread** verifies access again and opens the conversation. Expanding the list alone does not revive archived sessions.
When only a reply is recent, discovery waits for the root check before offering the thread.
Automatic import and channel activity skip internal worker roots even when another member started the job.

Each member needs the shared-aware CLI, a synced workspace directory and the channels plugin enabled on their paired daemon.
If the directory has not been created yet, Paseo rejects the import and the watcher retries. After membership loss the next successful listing stops reads.
Existing local history can remain on the device. See the [synthetic walkthrough](prototype/shared-threads/README.md).

- **Which channels.** Those in `buzz paseo workspace list --owner <owner> --with-shared`: your bound workspaces, and the `shared` array (`[{channel, name, directory, can_post}]`). A CLI that rejects `--with-shared` (exit 1, a `user_error` naming the argument) falls back to the owned list; any other failure stops the pass. A channel outside that list is never read, so a private channel stays private. A shared thread opens in `@<channel>`.
- **Whose threads.** Every new root in a watched channel is imported, from any member, not only yours. Each pass attempts at most 25 roots per channel, newest first, within the 40-bridge budget; the rest stay waiting for the next pass. A read keeps the newest 200 messages; when a burst is larger, the watcher keeps a continuation and reads the older range in the next passes, and logs it. Only the first read of a channel drops older threads.
- **First read.** A channel with no saved progress imports its latest 25 threads active in the last 7 days, newest first. Older threads open only on demand.
- **Progress.** `$PASEO_HOME/buzz-thread-watch.json` holds, per channel, the read cursor, the roots already handled, and one work entry per root still to import, with its retry deadline after a failure, plus the continuation of a truncated read. It is written to a temporary file, synced, and renamed. Delete it to start again; the daemon then finds existing sessions and does not duplicate them, but sessions you deleted can come back.
- **No duplicates.** Imports go through `createThreads().importNew`, which shares the open of `thread.open` per channel and root, so a manual open, a reconnect, a restart and the watcher share one import. Every open records its root handled as soon as the session exists, so a session you remove right after opening it stays removed. A restart before the session exists retries the import. It finds an existing session by the thread's session id before it imports.
- **No revival.** A session you archived or removed is a handled root: the watcher does not import it again. Only your own **Open thread** revives an archived session. Each import is saved at once. If the progress file cannot be read, or a save fails, the watcher imports nothing until it can save again, so a fresh first read never brings back a session you deleted.
- **Budget.** Native chats do not consume bridge slots. At 40 starting or running bridges the watcher queues roots and retries on the next pass. A competing reopen can win the final slot. The watcher then defers work without spending a failure attempt, even if the winner exits before the next check. Queued roots expire after seven days. The duplicate check also needs room within its 10,000-session scan, including closed, archived and native chats. There is no setting for it.
- **Cadence.** One pass at the start and every 60 seconds; the first app subscription or `thread.open` starts it. After a daemon restart the watcher stays idle until the first such request. A failed import waits for its retry deadline (1, 5, 15, then 60 minutes) before the next attempt.

`test-thread-watch.mjs` covers the bounds, restart, concurrent open, archived sessions, the budget and shared channels.

### Thread view

A `buzz-threads` session looks like a Paseo chat, not a message list ([Decision 9](../../paseo-public-workspaces.md#9-thread-view)).
The plugin's transformer asks the bridge for structured items (`_meta.buzz.threadItems`), and the bridge sends one `_buzz/thread_item` notification per verified post instead of a `[Name] text` chunk.
A host without this plugin never asks, so it keeps the text chunks.
The transformer runs only where the plugin owns the provider (`BUZZ_PASEO_PLUGIN_PROVIDERS=1`). The image leaves the flag unset, so its sessions keep the text chunks; the roster strip below the conversation still works, because it is drawn by the app from the channel snapshot.

Open **In this thread** to review a question addressed to you.
If the question lists two or three answers, choose **Review answers**.
Select a draft or choose **Write my own**. Both open the thread composer with the asker mentioned.
Edit the reply and send it when ready. The original question stays visible in the thread.

Agents can put a question like `Needs you: Rollout? A) Pilot (recommended) B) Everyone C) Wait` on their first line.
Use consecutive letters or numbers. Mark at most one recommendation. Keep the whole question under 280 characters.
Use ordinary prose for open questions. The client only displays recommendations the asker supplied.

What each feature needs:

| Feature | Daemon flag `BUZZ_PASEO_PLUGIN_PROVIDERS=1` | Paseo 0.21 app |
| --- | --- | --- |
| Opening a thread as a `buzz-threads` session, with labelled text | No | No |
| Thread view rows (person and agent bubbles, summaries, controls) | Yes | No |
| Roster strip with **Paused by <name>**, **Pause all agents** and **Resume** | No | Yes |

`test-image.sh` starts the image with the flag and checks that a `buzz-threads` session reaches the bridge through the plugin's provider (its `session/new` carries `_meta.buzz.threadItems`). It does not check that an app renders the rows; `test-thread-view-client.mjs` covers the renderers.

| Item | Shows |
| --- | --- |
| A person's message | A bubble with the name and **Person** above it, in that person's color (border and a 10% tint). A gateway takes its owner's color only when the binding is two-sided: the gateway's own kind `0` names the owner in a `["buzz-gateway", <owner>]` tag, and the owner's own live kind `30181` head names the gateway (`buzz_sdk::gateway::gateway_of`). The `about` line is never read for this. |
| Your own message | Paseo's own user message; your messages from another client are a bubble on the right, labelled **You** |
| An agent's reply | Markdown with a left border and name chip in its owner's color, and **Your agent** or **Sam's agent** |
| Your own agents' tool calls | Native, collapsible tool rows, after one chip with the agent's name per run. The bridge reads the telemetry these agents address to the gateway, and shows a call only in the session whose channel and root the turn answers. |
| A public owner's progress summary | `Loki · summary · working · Reproduced the flaky test · 2m ago`; a `working` summary older than ten minutes reads **unknown: no fresh progress** |
| A private owner's agent | **Private: activity is not shared in this channel.** before each of its replies |
| Pause and resume | `Avery paused all agents`, `You resumed the agents`. A row shows only for a control the harness honors: its signer passes the human test of Decision 5, and it shows as the human the signer counts as, so the daemon's gateway shows as its owner while its delegation is live. An agent's control, or one whose signer the bridge cannot check, shows nothing. |

Each row renders only in the session whose recorded channel and root (the `buzz-channels.thread` link) are the item's.
Markdown never renders raw HTML, and a link that is not `http`, `https` or `mailto` points nowhere.
Colors only mark people; every row also says the name and the role in words.

On apps with chat footers (Paseo 0.21), a strip below the conversation lists each person in their color with their agents and each agent's state in words, the **Meeting** and **Paused by <name>** chips, and **Pause all agents**.
**Pause all agents** asks for confirmation, then runs `buzz paseo thread-control --action stop` as the gateway; **Resume** sends `--action resume`.
The control is a kind `9` direct reply to the thread root with `["buzz-thread-control", "1", "stop" | "resume"]`, the control that harnesses honor (`buzz_sdk::thread_control::parse`).
The roster comes from the channel snapshot, which refreshes every 60 seconds.
Agent states are decided when the strip renders, and again each minute, by one rule: a `working` summary older than ten minutes reads **unknown: no fresh progress**, and in a paused thread a working agent reads **paused**.
**Paused by <name>** and **Resume** show only when the snapshot's newest human control is a stop (Decision 5); the gateway's stop counts as its owner's while its delegation is live.
Until then, a sent control shows **Pause pending** or **Resume pending**. When two newer snapshots still do not show it, the strip says so: `The thread does not show the pause. The agents may still be running; try again.`
Paseo 0.19 and 0.20 apps still load the plugin, its sidebar and the mentions screen, but they have no chat footers: they show no pause state and no **Pause all agents** or **Resume**. Harnesses still honor a control sent from a 0.21 app or the CLI.

Other features add actions to the strip through `contributeThreadView(client, useActivity, { viewer, agentAction, addAction })`, which passes them to `roster(thread, { viewer, agentAction, addAction })` in `channels/shared/thread-view.mjs`.
Both callbacks are optional and are asked only when `viewer` (the viewer's pubkey) is set.
`agentAction(agent, viewer)` returns `{ label, rpc, args }` or null: at most one primary action for that agent's row.
`addAction(thread, viewer)` returns `{ label, rpc }` or null: one **Add people or agents** entry, whose RPC gets the thread's `{ channel, root }`.
`rpc` is a `defineRpc` contract; clicking calls it, and the strip says when the call was sent or why it failed.
Each action shows only to the viewer it was returned for.
A callback that throws or returns a malformed action adds nothing, and without callbacks the strip renders exactly as before.

### Mention suggestions

When a draft ends with `@` or with `@` and the start of a name, a composer can list the channel's people and agents.
Choose one with a pointer, touch, or the keyboard.
The choice replaces only that trailing token and keeps the rest of the draft.
A member gets `@Name` when that text wakes only that member, and typing on cannot change whom it wakes.
Each other named member gets the `nostr:npub1…` reference of their key, for example `Sam` beside `sam`, or `Bob` beside `Bob Smith`.
The bridge turns a reference into a mention of exactly that key, and the posted message shows the reference, not the name.
A name with a control character or `nostr:` is never offered.
When no `@` token ends the draft, **Mention a channel member** inserts at the cursor.
The plugin cannot see the cursor, so the composer's member list always inserts a leading space when the draft has text.
That can leave a double space after a draft that ends with one, but never joins the mention to a word (`hi@Bob` is not a mention).

Stock Paseo 0.21 introduced `addComposerPillItem` and `useComposers({ agentId })`.
On a visible **Ghost Kitchen threads** agent tab, look above the composer for up to eight matches (three on compact layouts).
Type more letters to narrow the list. Agents have an **Agent** label.
Click, tap or use the host's keyboard activation on a focused pill. Focus returns to the end of the edited draft without sending.
Paseo controls keyboard traversal and file suggestions. The plugin leaves Enter and native file search alone.
There is no cursor getter, so only the final token completes. The pill API covers running agent tabs. On 0.21.6 the member row leaves room for Paseo’s file results, even when the file list is empty.
Use **More** for additional matches. **Channel** means sending the draft posts to the channel. **Private** inserts only a reference.
A dedicated worker tab needs a recorded thread and the matching daemon plugin to verify the current bridge and owner.
A first-send draft with a recorded channel can use the composer item. Paseo 0.21.6 supplies no workspace ID or directory to an unbound draft item.
It cannot safely show that workspace’s roster. Open a bound thread for channel suggestions. The plugin never uses the focused tab as a substitute.

A recorded thread or channel takes precedence over the working directory. Conflicting thread metadata suppresses suggestions.
For an unbound thread session the working directory must exactly match a workspace path in live channel activity.
Normal personal assistant chats (Codex, Claude and their work-account aliases) get the same pills in a workspace that maps to exactly one channel.
The chat's Paseo workspace must be a live workspace on the same host. Its directory, the session's working directory and exactly one live channel path must be the same, and the channel must not say you cannot post.
A chat with a recorded Ghost Kitchen channel or thread, a missing or ambiguous mapping, or another provider shows nothing.
A suggestion in a personal chat inserts the member's `nostr:npub1…` reference, never `@Name`, and only edits the draft: it posts, sends, wakes and notifies no one.
The reference becomes a mention only if you later post it to the channel yourself.
Choosing one waits for any roster read already running, then reads permission and the roster again, so a press never uses a check from before it.
It then reads the live agent and workspace through Paseo (the composer's own agent has no working directory), maps them again from the latest activity, and requires the original host, workspace and channel, the chat's provider and working directory, and the live draft.
A Gemini work account has the same provider id pattern, so it gets the same reference-only pills.
Other providers stay unchanged. Each active list checks posting permission and reads the roster on opening and every 30 seconds.
A change can take until the next refresh to appear. Selecting a pill checks permission, identity and the live draft again.
A failed read offers **Retry**. A search with no results shows **No matches**. A changed draft or tab cancels the pending edit.

**Mention a channel member** remains available for sessions with a recorded channel.
On older apps without the pill API (including 0.19.1 and 0.20), use the toolbar picker or open the features or model sheet.
A sheet can complete a token typed before opening it.
The legacy picker retains its last roster on read errors.

### Workspace row status

The workspace row shows one state of the workspace's most urgent thread, in words, with a glyph and a color:

| State | From |
| --- | --- |
| **Blocked** (red) | The session's error, a pending approval, or the last message of the agent's finished turn starting with `Blocked:` |
| **Needs you** (amber) | An unread mention of the owner in the thread (the inbox) |
| **Ready to review** (amber) | A finished turn nobody has opened |
| **Running**, **Starting** | The session's status |
| **Quiet** | An idle session, or a thread with no session in this workspace, with a Ghost Kitchen event in the last 24 hours |

A live Ghost Kitchen session claims the thread it recorded for its own workspace. When exactly one Paseo workspace uses the mapped directory, it can also claim threads whose trusted root names that workspace, and unnamed threads in its unshared channel.
When multiple Paseo workspaces use one directory, only their recorded sessions claim threads. An unread channel-wide mention remains in the Ghost Kitchen inbox, and a bound thread shows on at most one of those workspace rows.
In a shared channel, another workspace's thread and an unnamed thread belong to no row of this workspace.
For a root older than the 24-hour window, the daemon reads the root once to learn which workspace it names. Until that read succeeds, only a session of the workspace claims the thread. Roots never read go before roots whose read failed, so failing roots cannot hold the read budget.
The row shows only the state, the thread's title, and `+N` more threads that need someone or run. It orders threads by state, then by latest activity: a reply, the root, or an unread mention of the owner. These are relay event times; Paseo's session times are not used, because opening, importing, restoring, or reconnecting a session changes them.
A thread that needs action or has running work can reach the row at any age. When none does, the row shows the newest quiet thread with a Ghost Kitchen event in the last 24 hours, and never an older one.

## Recorder bounds and loss

The directory plugin records every developer prompt and assistant message in one ordinary Ghost Kitchen thread per native Claude or Codex session.
It uses before/after-turn hooks and projected timeline reads; complete assistant messages publish when the turn ends.
No tool calls, names, statuses, outputs, or reasoning enter the transcript.
Remote providers already write to Ghost Kitchen and are excluded.

Each part carries `t=paseo:developer` or `t=paseo:assistant` and a validated `paseo` correlation tag.
Both roles are signed by the gateway key; role tags describe transcript content.
The correlation records session, message, part count, and sequence.
Replies point directly to the session root, so thread depth stays constant.
Each part receives its own wall-clock second for ordinary-client chronological ordering.
Long UTF-8 text splits into parts without truncation.

The recording channel must contain no `message_posted` workflows.
Do not configure an agent to consume every message in this channel.
Copied mentions, Nostr URIs, and emoji shortcodes remain literal text.
Transcript publication emits no `p`, wake, broadcast, media, or emoji tags.
Role tags do not grant authority or trigger a special relay path.

Known environment secrets and credential-shaped values omit the whole affected field.
Public 64-hex event IDs and pubkeys remain usable; known secret-key values are still omitted.
This reduces accidental disclosure and cannot classify every possible secret.
Use a dedicated membership-gated recording channel.

The recorder persists an intent before reading the timeline.
Before publication, it freezes the text, timestamp, thread metadata, and stable message identity.
Ambiguous acknowledgement retries produce the same signed event ID.
Only explicit `accepted: true` advances the journal.
A persisted session cursor prevents before/after hooks from duplicating already recorded entries.
Session cursors are bounded to 256 sessions and remain pod-local. At the limit, the least recently used cursor of a session with no pending job is evicted; a later turn of that session starts a new recording thread.

Each flush attempts eight session heads, preserving order within each session.
Failures rotate across sessions and keep retrying, at most once a minute, for 24 hours, so relay rollouts and failovers lose nothing.
A job that still fails after that becomes `<id>.dead.json`. Dead letters do not count toward the 256-job cap; the newest 32 are kept and older ones are deleted. A recording channel the gateway cannot post to shows up as repeated failures in the daemon log.
The spool reserves seven MiB for journals and one MiB for atomic replacement, including session cursors.
Each turn job is limited to one MiB including frozen metadata; overflow fails explicitly and never truncates text.
At most 256 capture identities wait in memory.
Timeline requests have five-second deadlines and scan at most 1,000 projected entries.
Publisher process groups have 15-second deadlines and bounded output.
Unsupported old summary jobs remain as dead letters rather than being published as transcripts.

SIGTERM stops admission and starts a 1.5-second final flush budget.
Each remaining active job gets at most one shutdown attempt while that budget remains.
Upstream signals plugin shutdown after two seconds and kills it after four seconds.
The plugin budget finishes before that first force signal.
The pod uses a 60-second termination grace period.
Timeouts retain unacknowledged files, but pod deletion can lose the bounded local spool.
SIGKILL and node loss have no flush opportunity.
Messages already accepted by the relay survive.
A dead-lettered turn can leave a gap; inspect it rather than assuming a complete transcript.

## Build and validation

```bash
docker build -f voltage/images/paseo-daemon/Dockerfile -t paseo-daemon:local .
bash voltage/images/paseo-daemon/test-image.sh paseo-daemon:local
node voltage/images/paseo-daemon/test-recorder.mjs
node voltage/images/paseo-daemon/test-code.mjs
node voltage/images/paseo-daemon/test-restore.mjs
```

The image contract uses synthetic credentials, no network, a read-only root, UID 1000, and dropped capabilities.
On AppArmor-enabled Docker hosts, the test loads a temporary, container-specific policy that permits bubblewrap's namespace operations and removes it during cleanup.
This requires `apparmor_parser` and permission to load a policy on the Docker host, through passwordless `sudo` when necessary.
The host's default policy stays unchanged; the test retains seccomp and all container restrictions.
It checks identity, TLS refusal, Claude-only selection, tool policy, runtime inventory, recorder loading, and bounded retries.
Separate runtime evidence covers same-Secret replacement and real relay session list/load.
A developer must still perform the staging acceptance steps in the shared runbook.

## Hosted chat picker

On desktop and mobile, open a workspace and start a chat. Choose
**Personal Assistant** for automatic routing or select a named Buzz worker.
Paseo 0.22.4 requires a first selection on a fresh client and can remember
the last selection. Check the displayed recipient before sending. If a saved
account is unavailable, choose again from the current catalog.
Workers need verified posting access in that workspace. Duplicate names
start with a stable identifier so they remain distinct on narrow screens.
Account labels, model choices and usage belong in Setup and diagnostics.

The pinned Paseo adapter projects browser and mobile provider snapshots
through `channels/server/picker.mjs`. It suppresses underlying provider
updates on those sockets. Reopening or refreshing the picker can fetch a
new roster. The session resolves the selection again at send time against
the actual workspace, live grants and the daemon's applied bindings. If
access changed, refresh and select again. An unavailable roster omits
workers. A failed workspace check stops the launch. A subscription limit
follows the existing [assistant policy](#native-agent-profiles).

The catalog is presentation only. Explicit CLI and MCP launches, credentials,
legacy chats and the provider registry keep their existing permissions and
identities. The synthetic `buzz.chat.*` catalog ID changes when the set
of recipients changes. A stale draft must be reselected so a missing worker
cannot quietly fall back to Personal Assistant.
To roll out, update the hosted daemon image and reconnect the clients.
To roll back, restore the previous image and reopen any unsent drafts.
No new service, storage migration or relay change is required.

## Native Agent Profiles

The stock Agent Profiles screen shows **Personal Assistant** when the daemon has an enrolled owner and at least one enabled personal provider.
Its ID derives from the owner's public key. The daemon reserves that ID across restarts, account removal and re-enrollment.
The profile and inbox handoffs use the reserved `buzz-assistant` creation target. The daemon reads the owner's account roster through the gateway and resolves a native provider before Paseo applies its tool and mode defaults.
It uses the owner's [pool tiers and model policy](../../../docs/work-account-routing.md#picker), skipping unavailable or exhausted subscriptions. Profile-only installations try Claude then Codex.
The resulting conversation keeps its native account and session handle while its subscription remains eligible. Before each follow-up turn, the daemon revalidates the current owner, account, mounts, and grants. Revoked authorization, rejected credentials (`problem.kind === "rejected"`), arbitrary errors, and ambiguous disconnects fail closed or stay on the current session without failover. On a confirmed subscription limit (manager exhaustion mark, depleted window, or explicit limit-reached signal), the daemon continues the same visible chat on another authorized eligible subscription in the owner's pool (same or different provider), opening a fresh native session while preserving chat identity, history, and tool policy. Stale approvals are cleared from the outgoing session and passed only as non-approved context alongside bounded, secret-scrubbed goal, open work, references, and explicit missing context (reading existing relay records if the local timeline is unavailable). Turn admission serializes per chat. When no replacement capacity exists the chat remains recoverable with the earliest known reset.

The handoff journal marks submission as uncertain before calling the replacement session. Native acceptance or normal stream completion records acknowledgment before cleanup. An interrupted submission leaves context for the next explicit turn with instructions to verify current state. Recovery never resubmits the interrupted prompt or restores approvals.
The individual provider entries remain available for diagnostics and explicit launches.
The daemon regenerates the assistant profile without model, mode, prompt or permission overrides, including after a stale editor save.
Existing conversations, usage records and delegated worker links keep their original IDs. Credentials, tool grants, relay memory, goals and approved schedules retain their existing scopes.

Each configured owned Ghost Kitchen worker has a separate managed profile using its existing provider ID and the `buzz` model.
The `buzz-threads` bridge has no managed profile.
The selected workspace determines channel routing. Native profiles remain stored independently of the hosted chat choices.

Startup copies only native profiles and their ownership ledger from the retained home into the new hosted configuration.
It does not restore old provider overrides or tool policies.
Stable worker profile IDs derive from owner and agent public keys.
An existing user profile with the same ID keeps its ID; the managed profile receives a deterministic suffix.

The native editor discards unknown profile fields.
A separate `daemon.buzzManagedAgentProfiles` ledger therefore records which profiles this integration owns.
For workers, names, icons, notes, and other presentation/options edits survive reconciliation.
Provider and model remain bound to the configured agent.
Deleting a managed profile recreates it while that agent remains configured.
Removing an agent removes its managed profile, including edits, but leaves separately created user profiles unchanged.
Retired IDs remain recorded so a stale native editor cannot permanently resurrect removed managed profiles.
Re-enrollment reuses the previous ID. User-profile and retired-ID arrays follow upstream without an added size limit.

Each managed worker profile's note (the "When to use" column, which the `list_profiles` tool returns) is seeded once from the agent's first known nonempty relay `about`.
`paseo-agents-watch` reads the kind 0 profiles of the owned roster with one `buzz --format json users get` call, signed with the gateway key.
It accepts only a profile that the relay returns once for a requested agent key.
It makes the text one line: whitespace becomes single spaces, control, format and bidi characters are removed, and the length is capped at 500 characters.
The watcher stores the results in `$PASEO_HOME/buzz-agent-abouts.json`.
It runs the lookup in the background: when a roster agent was not in the last lookup, and otherwise every five minutes.
A failed or timed-out lookup retries with backoff.
Each enrollment has a random token in the ownership ledger. Cached lookup results carry the token read before the lookup; reconciliation consumes them only for that enrollment.
Roster removal and re-enrollment change the token, so retained cache and late results cannot seed a new enrollment, even between watcher polls.
A fresh watcher also prunes retained cache when its first roster is empty.
A successful lookup keeps only returned profiles in the cache; existing notes remain in the profile and ledger when a profile is unknown.
The next check and the reload hook read only this file, so startup, `paseo reload`, provider registration and conversation restore never wait for the relay.
An eligible first seed reaches Paseo within about 30 seconds of the lookup.

The ledger records `notesSeeded` after the first seed or when it finds an existing nonempty note.
Native edits that write a nonempty note or clear a previous nonempty note persist this marker in the same serialized configuration write. Two saves without an intervening reload therefore preserve an intentional clear.
Later about changes never replace stored notes. Developer edits and intentional clears survive reconciliation and restart.
An empty note without a seed marker can still receive a later nonempty about.
A failed lookup or an empty about does not mark the profile seeded.
The about is display text and never enters a prompt or a command line.
This one-time policy avoids guessing whether a stale stock editor snapshot represents an intentional note edit.

The watcher compares the desired configuration on input changes and during reconciliation. It skips unchanged snapshots.
Managed-profile drift triggers reload; a failed reload remains pending even when disk already matches.
A version-checked adapter reconciles providers and profiles inside Paseo's serialized configuration queue.
The watcher does not write `config.json` outside that queue.
Invalid inputs and failed reloads retain retry state.
A missing mounted roster uses current configured owned providers, never an older startup environment list.
The adapter adds only the optional ledger, including its optional `notesSeeded`, to the persisted schema and fails the image build if upstream seams change.

## Limits

The upstream ACP catalog cache holds 64 entries; a full roster of 64 agents plus `buzz-threads` can evict entries and re-probe with `session/new` on catalog reads.

## Workspace rollout

This image requires the workspace CLI and bridge routing from PRs 3 and 4 in the final image build.
Deploy this image to every daemon before PR 6’s manager lists providers without legacy channels.
After PR 6 deploys, this image is the daemon rollback floor.
Roll the manager back below PR 6 before deploying an older daemon image.
The existing GitHub credential boundary follows PR #204’s final outcome.
Workspace sources never add credentials or widen GitHub token permissions.

The image contract test registers two non-Git roots against the real daemon.
It checks that source context produces no checkout, both routing roots stay empty, and upstream displays the slug literally.
Run `bash voltage/images/paseo-daemon/test-image.sh <image>` in a Docker-capable environment.

Before rollback to an older image, preserve native profile data separately.
Older hosted startup wrappers overwrite profiles; an unpatched stock daemon rejects the ownership ledger.
Rollback to the first native-profile image (#285) keeps notes: its startup rewrites active ledger entries without `notesSeeded` before its stricter schema reads them.
Rollback loses the seed marker and enrollment token, including the history of an intentional clear. A subsequent upgrade assigns a fresh token and ignores the previous cache until a new lookup completes.
After a later upgrade, nonempty notes remain unchanged, but an empty note can be seeded again.

## Delegation pilot

Compare the same worker and provider on equivalent tasks before and after rollout.
Start a new assistant thread for each task and record its model, effort, and worker thread link.
Capture the time the worker completes and the time the assistant reports the result.
Use the native session logs to count model responses and input, cache reads, and output tokens.
For Claude, include cache writes in fresh input. Count each model response once.
Compare calls and tokens per completed delegation and the delay between worker completion and the report.
Confirm the assistant receives completion, error, and any required permission decision during the pilot.

## Hosted Usage

Generated configurations enable Paseo's existing Usage requests. The selected
host label (for example `work_agents`) identifies a host, not a provider.
The managed Codex access-token launch and the shared ChatGPT login launcher
(`shared-login.mjs` with `/etc/paseo-buzz/credentials/codex-login.json`) both
use the `buzz-hosted-usage` directory plugin. It reads `account/rateLimits/read`
through the pinned Codex 0.177.4 app-server protocol. For the shared ChatGPT
login, it fingerprints the mounted grant per plugin lifetime so a replacement
invalidates cached quota, omits `CODEX_ACCESS_TOKEN`, and stops `shared-login.mjs`
with `SIGTERM` so its ephemeral `CODEX_HOME` is removed cleanly. Reported
percentages, reset times and credit balances populate the existing dialog.
Missing values do not become zero.
Codex reports two different purchases. A credit balance (`credits`) shows as
credits, or as `None` when Codex reports `hasCredits: false`. Usage limit
resets (`rateLimitResetCredits.availableCount`) show as a count and are not
credits. When Codex gives a reason for a reached limit, the dialog shows it.

Stock collectors remain available for their existing login routes. Their
local-login discovery intentionally excludes environment-token launches.
The managed collector accepts only the unchanged native Codex launch, including
its account token and home. It never discovers Claude or Ghost Kitchen worker accounts.
The hosted Claude source uses the unchanged native Claude launch and its existing
`CLAUDE_CODE_OAUTH_TOKEN`. It requests `https://api.anthropic.com/api/oauth/usage`
with the same OAuth beta as Paseo 0.19.1's stock collector. The stock collector
suppresses local credential discovery for environment-token launches; that guard
remains unchanged. This adapter never reads the local login stores. Denied OAuth
requests remain unavailable; they do not fall back to a different account.
Claude Code reads usage only with the `user:profile` scope. A token from
`claude setup-token` has only `user:inference`, so the endpoint may answer
403; the dialog then names the scope. A 429 waits at least five minutes
(longer when required by `Retry-After`), and Refresh does not call Anthropic during the
wait. Network failures, 5xx answers, other refusals and unreadable bodies
each have a fixed message. The daemon log records the class and HTTP status,
never the body or the token.
No token-count estimate represents a subscription balance.
Both sources also discover every validated work account for their provider from
`work-accounts.json` during global host usage refreshes (even when no base
profile token is configured) as well as for individual work-account sessions:
session discovery accepts only the exact account launcher command for its
provider, shows the account's alias, and reads that account's current token from
`work-accounts.json` at each fetch. A removed account reports nothing. The
plugin is always enabled because the daemon never reloads plugin entries and
accounts can be added after startup.

The helper inherits the plugin's existing login without credential arguments or
new credential files. It creates no thread and sends no model request. It has
a 15-second deadline, bounded output, discarded stderr and fixed public errors.
Each plugin lifetime has a distinct report identity. This prevents old quota
from surviving an account replacement, but pins must be selected again after
plugin restart. Refresh uses stock Paseo report caching and retry behavior.
No live account or remaining balance is claimed by the synthetic tests.

### Recorded AI tokens

Open Usage on the personal host. The 24-hour report is a rolling snapshot,
independent of quota windows, credits and resets. Its first row counts hosted
turns recorded by the daemon. Add the ChatGPT, Claude and Gemini rows to
reconcile it. The worker row is separate and never part of that count: a worker
transcript can describe a turn the daemon also recorded, and nothing proves
the two disjoint. Account rows break down their provider subtotal. Missing measurements
display as “Not recorded”. The same report can be pinned and refreshed even
while a quota request is cooling down.

The daemon records completed native turns in an owner-specific SQLite file
under `PASEO_HOME`. The file contains numeric counts, times, provider and
account slots, and digests for deduplication. Turn rows expire on a subsequent
write after two days. Codex thread high-water marks last for the life of the
home. A replaced pod loses local coverage. There is no scan of conversations
or credentials for historical counts.

If the database refuses a write (a lock that outlasts the 2 second wait, a full
disk), the turn is not dropped and chat is not failed. The daemon appends the
measurement to an owner-specific `usage-<digest>.pending.jsonl` next to the
ledger (mode 0600; digests, provider, account slot, counts and the turn's own
time, no prompts, thread ids or credentials) and retries with a growing delay,
at the next turn and when a restarted daemon loads. Replay is in order and
idempotent, so the recovered row keeps its original time and account, a Codex
thread counter advances as it did live, and a duplicate retry adds nothing.
While anything is queued the report shows “Recovery pending” and its total is a
lower bound. If neither the write nor the queue works, the daemon logs an error.
Queued entries older than two days are discarded, as the ledger would expire them.
Unreadable queue lines (for example a torn write) move to `*.rejected.jsonl` for
inspection and are not retried. Known limits: the queue has no size cap, and if
both the database and the queue are unwritable the turn is lost and only the
daemon log says so.

- Codex counts a thread this daemon started (`thread/start`) in full on first
  observation, so every request of its first turn counts. A resumed, forked or
  rewound thread counts only the last request on first observation; its earlier
  history is never imported. Later observations add positive differences in the
  thread total.
  Repeated or lower totals contribute nothing until the high-water mark is
  exceeded. Cached input is already included. An interval crossing an account
  change goes to Unattributed.
- Claude counts result input, cache reads, cache creation and output once.
  Gemini work sessions use ACP prompt totals. Context occupancy, cost,
  formatted history and replay never contribute. Profile counts belong to
  the current daemon launch. Older profile slots and removed work accounts
  remain in their provider's unattributed subtotal. A profile is a launch
  slot, not a persistent identity across logins.
- `ghost-kitchen paseo recorded-usage --owner <owner-hex>` checks the live
  gateway grant and verified agent inventory. It reads up to 128 recent
  gateway-addressed NIP-AT parts (44201), verifies the signed encrypted
  envelope and counts each turn once by agent, thread, turn id, sequence and
  start and end time, so a reused turn id still counts as separate turns. When
  the 128-part cap is reached the CLI reports `truncated: true`, and the worker
  row reads “At least N · Possibly truncated”. Only the
  aggregate leaves the CLI. It uses the final prompt total or both input
  and output, without adding cache breakdowns. Older, missing and
  owner-only records are outside coverage. The transcript has no proven
  provider or account. Today's routing and aliases cannot supply either.
  The separate buzz-acp cumulative tracker emits owner-encrypted NIP-AM
  deltas (44200). The gateway has no owner key. Never add these or the
  bridge's replay to transcript totals.

### Synthetic walkthrough and rollout

Run the fixtures below against the patched 0.22.4 server. In the current
and compatibility responses the example reads 900 tokens (500 ChatGPT,
400 Claude) plus a separate 100 for workers. Profile and Studio each show 11% and the same reset.
Team shows 0%. All three remain separate. The Claude profile shows 429 and
both work accounts show 403. Refresh the pinned token report and verify the
same total. The daemon reads the worker CLI at most once per owner every 30
seconds and retries a busy ledger read a few times. The daemon fixture feeds a native Codex notification through
completion twice and checks that the official client sees 123 tokens once.

Build and pin the daemon image with its matching CLI, plugin and guarded
Paseo patches together. No relay migration or additional grants are needed.
Before rollout, verify a synthetic host in both desktop and mobile apps,
including wrapping long aliases, pinning, and Refresh during cooldown.
Protocol fixtures do not verify device rendering. Revert the image pin to
roll back.

Run the startup and collector regressions:

```sh
node voltage/images/paseo-daemon/test-native-profile-startup.mjs
node voltage/images/paseo-daemon/test-usage.mjs
node voltage/images/paseo-daemon/test-recorded-usage.mjs
```

For the remote protocol fixture, install the supported published server in an
isolated temporary directory, then pass its package directory:

```sh
npm install --prefix /tmp/paseo-usage-fixture --ignore-scripts --no-audit --no-fund @getpaseo/server@0.22.4
node voltage/images/paseo-daemon/patch-hosted-usage-launch.mjs \
  /tmp/paseo-usage-fixture/node_modules/@getpaseo/server/dist/server/server/plugins/index.js \
  "$PWD/voltage/images/paseo-daemon/usage/server/ledger.mjs"
node voltage/images/paseo-daemon/test-usage-remote.mjs /tmp/paseo-usage-fixture/node_modules/@getpaseo/server
node voltage/images/paseo-daemon/test-usage-daemon.mjs /tmp/paseo-usage-fixture/node_modules/@getpaseo/server
```

This fixture compiles the production plugin with Paseo's compiler. It exercises
the published registry and UsageSession over loopback WebSocket, including both
request protocols, provider isolation and empty results. The daemon fixture also
loads the production plugin in a real isolated daemon and uses the official client.
Provider responses and worker totals are synthetic. It verifies
the usage-disabled rejection and re-enabling requests. Neither fixture exercises
the desktop UI or a live authenticated provider.
The native binary's generated schema and OpenAI's
[app-server reference](https://learn.chatgpt.com/docs/app-server) describe the
supported quota request. Desktop-version validation remains required before rollout.

### Credit evidence and limits

The pinned Codex 0.177.4 `app-server generate-json-schema` output defines
`GetAccountRateLimitsResponse.rateLimits` and `rateLimitsByLimitId`.
Both snapshots can contain `credits.balance`, `hasCredits`, and `unlimited`.
The mapper combines the default snapshot with its matching bucket. Other bucket
identities remain separate. Numeric zero remains a balance. Boolean availability
appears as a detail, without an inferred amount.

`RateLimitSnapshot.individualLimit` contains `used`, `limit`, `remainingPercent`,
and `resetsAt`. `SpendControlLimitSnapshot` supplies no unit. Only its reported
percentage becomes an individual spend window. Its amounts do not become credits.
Paseo upstream commit `e9ea31ef3` reads explicit units from
`spend_control.individual_limit` on its separate web usage response. That
individual cap is not evidence of a shared workspace credit pool. This adapter
continues using the supported app-server instead of adding a web API probe.

No shared workspace balance was verified on the owner's live account. A returned
credit balance is labeled provider credits, without claiming workspace ownership.
The Sandbox's account is not used to substitute for the hosted daemon's account.
No additional enrolled provider-billing capability was listed by `via capabilities`.
A workspace pool amount requires a provider response that identifies that pool;
the current pinned response schema does not identify one.

The follow-up does not restart or modify any running environment. A UI recording
requires a paired Paseo client. This Sandbox has the daemon package and official
client fixture, but no installed graphical Paseo client or Chromium. `ffmpeg` is
available. No synthetic fixture is presented as live UI or live account evidence.

## OrderUp sibling container (optional)

With OrderUp source supplied at build time, the image packages a statically linked `/usr/local/bin/order-up-server` binary and the bundled OrderUp Paseo plugin (`/opt/paseo-buzz/order-up`) so a developer's hosted daemon can optionally run OrderUp as a sibling container in the same Pod.

- **Opt-in only:** when `ORDER_UP_SERVER_API` is unset, neither the OrderUp Paseo plugin nor the `order_up_read` / `order_up_write` MCP tools are enabled, and `paseo-daemon` behaves identically to before.
- **Security boundary:** `paseo-daemon` keeps `automountServiceAccountToken: false` and never receives a Kubernetes token. The sibling `order-up` container mounts a projected ServiceAccount token scoped solely to that developer's agent namespace (`sandboxes`, `sandboxclaims`, `pods`, `resourcequotas`). Its rotating GitHub App grant (`GITHUB_READ_TOKEN_FILE`) supplies read-only Git and API access to the commissioned repositories.
- See [order-up.md](order-up.md) for the minimal namespace-scoped `Role`, sibling container spec, and configuration template.

### Lific pilot intake

Lific intake is off by default. The fixture rejects Kubernetes and non-loopback origins.
Keep hosted use disabled until every enabled
assistant is isolated from the credential, the tracker enforces private project
and anchor preconditions on writes, and signed issue coordinates identify
the exact instance and project. Use only disposable fixtures for now.

For a disposable personal Paseo test host, set
`BUZZ_LIFIC_FIXTURE=1`, `BUZZ_LIFIC_INTAKE=1`, `BUZZ_LIFIC_URL` to the Lific origin, `BUZZ_LIFIC_CHANNEL`
to the private Buzz stream UUID, and `BUZZ_LIFIC_PROJECT_ID` to the numeric
private Lific project ID. Set `BUZZ_LIFIC_KEY_FILE` to `/etc/paseo-buzz/credentials/lific/key`. Mount a bearer key there for
the enrolled user's non-admin Lific account. Give that account a role on the
pilot project only. Both sides should have the same intended audience. Review
what will be shared when linking or posting an update. Use HTTPS except for
disposable loopback tests.

Pin the repository and base branch on a single-target test host with
`BUZZ_LIFIC_REPOSITORY` and `BUZZ_LIFIC_BRANCH`. Unknown targets stay
unconfirmed. The thread cannot override these settings.

Open **+ New task** or ask the assistant for a draft from this conversation.
Review the title, scope and acceptance criteria. Existing issue references
are suggestions until the server resolves them in the selected project.
**Save to backlog** never starts work. **Queue for implementation** stays
disabled. **More options** contains plans, linking and manual updates.
Maintainers can create
a backlog issue or a plan with acceptance criteria. Posting members with a
Lific viewer role can link an existing issue, link a plan through its
same-project anchor issue, or mirror a decision, progress note, or PR link
onto a linked issue and the thread. The assistant can do these same intake and
update operations through `lific_intake` after the developer confirms what
to share. An update records the supplied evidence as a comment. Order Up
owns issue claims and lifecycle changes. The internal delivery callback
checks authorization before sharing a decision, progress update or PR.
It is disconnected until the host provides verified per-run events.
A chat tool cannot assert a delivery or request a signature.

### Reservation and recovery

Reservations require a relay upgrade. The default relay rejects them.
A daemon image pin alone cannot enable the following protocol. A private reservation requires a signed `order-up.enqueue.lific.v1` task.
The first line of its instructions is
`Lific issue: https://tracker.example.test 7 123 42`. These fields are
the canonical HTTPS origin, numeric project ID, immutable issue ID and
exact issue revision. Put the complete approved work on the following
lines. A link, a tracker comment or a successful intake action grants no
execution authority. The owner still signs the dispatch reservation for
the exact task and controller. Older clients must reject this operation.

Use one shared instance in one Buzz community. At take, the relay stores
the exact approval digest under the numeric issue ID in the same transaction
as the handoff receipt. The digest commits to the signed event and enrolled
scope. Different origins with the same numeric issue ID deliberately collide
inside that community. No coordination exists between communities. Moving
projects, renaming an issue or changing controllers never releases it.

After a lost response use authorized original receipt lookup and compare
the exact signed handoff and destination with Order Up's durable state.
If any evidence is missing, stop. Never take again, clear a watermark or
treat expiry as a release. Polling skips competing approvals after a successful take.
Owners can withdraw unused approvals. There is no automatic transfer or second run.
Hosted writes and issue dispatch remain disabled by default. A read-only snapshot can be reconciled manually without
granting another approval or changing Lific.

Lific 3.0.5 caches idempotent creation and comment results for at least
24 hours. The daemon stores a digest of the resolved target and payload in the user's
private persistent home under `.paseo/lific-receipts`. An anchor change
requires manual reconciliation. Preserve this directory across restarts.
For up to 12 hours the local fixture can reuse the request ID. The relay
accepts new receipts for only 15 minutes from their original timestamp. After a timeout, the same client restores
an uncertain request when access returns for the same viewer, thread and target.
If the request expires or the client restarts, check Lific and the thread for
the issue, plan, or comment first. Clearing an expired request after that check
resets the form without sending anything.
Rotate the credential for the same Lific account so its replay records
continue to apply. Unset `BUZZ_LIFIC_INTAKE` and restart to disable the local fixture. Previously shared links and comments are retained by their systems.

A verified handoff binding records a relay receipt only. Posting a tracker
comment at binding time would change the signed revision. For controller
updates, the daemon records a digest after Lific confirms the comment.
A matching retry can then resend the receipt under fresh authorization
without another comment. If the revision changed before the confirmation
was recorded, stop and reconcile the original comment manually.

#### Rehearse a lost backlog receipt

Run `node --test test-lific-intake.mjs` here. The fixture uses synthetic
tracker, relay and controller responses. Save “Document backlog retries”
with the criterion “Explain how to recover a lost save receipt without
starting work.” Retry the unchanged request. Check for one backlog issue
and zero controller reads. If the original request is unavailable, look
up the issue and thread receipt before attempting another save.

The host-only `prepareQueue` preview requires a linked backlog issue and
a pinned controller owner. Compare its exact title, work, revision and
thread before signing through the existing owner reservation flow.
Only Order Up can admit, execute, review and verify the work.
For `returnRun`, inject an authenticated Order Up lookup by signed handoff.
Keep the original receipt time and nonce per update across retries.
Progress goes to the original thread without changing the tracker revision.
Only the local fixture also records the URL and published head on the issue.
The fixture has no controller lookup or signing path.

#### Hosted prerequisites

Keep all switches absent during commissioning. Terraform owns the service
connections. This is an operator contract for a dedicated controller.
No developer setup form or background forwarding job is required.

* Deploy a compatible relay before enrolling any host. Its optional
  `BUZZ_LIFIC_RESERVATION` JSON contains `scope` (the exact controller
  DispatchScope), `origin` (canonical HTTPS origin) and `project` (numeric
  private BUZZ project ID). Reserve, take and readback require the matching
  scope. Keep the relay enrollment stable across replicas.
* Retarget the controller, GitHub reader installation and verifier together.
  Use `ghost-kitchen`, `voltagecloud/ghost-kitchen`, `main` and `BUZZ`.
  Match `ORDER_UP_DISPATCH_SCOPE`, `ORDER_UP_LIFIC_PROJECT_ID`, tracker
  origin and scoped key. Require strict isolation, separate limited identities,
  trusted TLS, signed owner approval and controller result-read permission.
* Hosted MCP intake requires `BUZZ_LIFIC_HOSTED=1`, a private HTTPS
  `.svc.cluster.local` origin, the channel, project, repository, branch and
  `BUZZ_LIFIC_CONTROLLER_OWNER`. Use a dedicated MCP container running
  tools.mjs as UID 65532 with a private persistent home and read-only
  `/var/run/ghost-kitchen-lific/key`. Keep the key, status token, process
  namespace and home isolated from assistant containers. Connect only
  through trusted stdio. Leave both fixture switches unset. Unset
  `BUZZ_LIFIC_HOSTED` and stop this container to disable hosted access.
  Hosted intake supports drafts only. Tracker writes remain blocked until
  project privacy and destination can be enforced at write time.
  The separate
  `lific_queue_preview` produces only the exact unsigned task. The owner
  signs that event and the private Reserve command using the current grant.
  The gateway cannot sign for the owner. Order Up alone polls for a take.
* For explicit `lific_return` readback, require the sibling API at
  `http://127.0.0.1:8741` and a matching protected API token of at least
  32 characters. Supply the original channel, root, issue reference, handoff
  ID and a stable `sync/unix-seconds/uuid` per update. The controller checks
  the original receipt and current grants. Only its verified stage, run ID
  and published PR evidence can be returned to the original thread. No
  tracker comments, automatic import or dispatch. Retry within 12 minutes.
  After expiry, check the original thread before requesting a fresh update.

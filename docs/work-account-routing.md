# Work account routing

Ghost Kitchen Setup can add named subscription logins to a personal Paseo host. Each route selects a native CLI profile when a new session starts. The profile belongs to the workstation user. The plugin sends only its directory and display label to Paseo configuration.

A hosted Buzz worker selects from all of its owner's ready subscriptions, of any provider, once the owner connects one ([Automatic routing](#automatic-routing)). The worker is not bound to one subscription: its harness follows the provider of the selected account. An owner can instead assign a custom account list, or keep the developer's model profile for a worker. The owner's hosted Paseo assistant offers the same hosted accounts in its provider picker ([Hosted Paseo assistant](#hosted-paseo-assistant)). This document specifies the hosted routing work.

## Personal Paseo hosts

Open **Settings → Work accounts** on the personal Paseo host. Choose Codex or Claude Code and give the account a short name. Prepare the sign-in and run the copied command on that host. Complete the provider's own sign-in with any work or personal subscription. Select **Check and add**, then choose the named provider in a new Paseo session.

Registration checks each account by itself. The plugin accepts any subscription login the owner connects. It refuses API key logins, so no route bills an API key:

- Codex: the profile's `auth.json` must hold a ChatGPT login (`auth_mode: chatgpt`). Its ID token, access token, and `account_id` must name the same workspace. The plugin then pins that workspace in the profile's `config.toml` (`forced_chatgpt_workspace_id`), so a later login cannot move the profile to another workspace.
- Claude Code: the plugin runs the unmodified `claude auth status` with the account's `CLAUDE_CONFIG_DIR`. Only a `claude.ai` login passes. Any subscription type passes.

The plugin records the organization or workspace that the provider reports, if any, in the account's profile directory (`buzz-work-account.json`) and shows it next to the account. The org is display information only. It never limits which account an owner can use. A machine-wide Claude login policy requires separate managed settings.

## Hosted Paseo assistant

The owner connects each subscription once, in Ghost Kitchen Setup → **Accounts**. Hosted Buzz workers route across the account ([Hosted account contract](#hosted-account-contract)). The owner's hosted Paseo daemon offers it as a personal assistant.

Before this change, the hosted daemon used only the developer profile's `models.claude_oauth_token` and `models.codex_access_token`. That gave one Claude assistant and one ChatGPT assistant. Those two providers stay unchanged.

### Subscription token

A Claude account's runner login cannot reach the daemon. The volume is `ReadWriteOncePod` in the developer namespace, and its runner is the only process that refreshes the login ([Runner](#runner)). So a Claude or Codex account can also hold one **subscription token** for the same subscription:

| Provider | Token | How the owner gets it |
| --- | --- | --- |
| Claude | `sk-ant-oat01-…`, inference only, does not refresh | `claude setup-token` on a trusted computer |
| Codex | `at-…` ChatGPT workspace access token | The ChatGPT workspace's access token settings |

- The owner pastes the token on the account in **Accounts** (**Use in Paseo**). Setup sends it on stdin to the owner-signed `workaccounts` action `set_token {revision, account, token}`. The owner key and the owner's enrolled hosted gateway may send it. `token: null` clears it (**Remove from Paseo**).
- The manager checks the provider's token prefix and stores the token in the owner's account store, next to the account (`token`). It is one store write. A store with a token is refused by managers older than this change (`work_accounts_unavailable`), so a rollback fails closed.
- Revoking the account clears its token in the same write.
- `list` reports `token: true` for an account that has one. No reply carries the token. A buzz CLI or Ghost Kitchen Setup older than this change refuses that field, as it refuses `cleanup_pending`. Once an owner stores a token, update the Ghost Kitchen Setup bundle on each of their personal Paseo hosts too. The hosted daemon image ships the CLI and Setup together.
- Rollback: an older manager cannot read the store, so it also cannot clear a token. Before a rollback, the owner selects **Remove from Paseo** on each account. If the newer manager is already gone, an operator removes the `token` field from every account in the owner's store: the Secret labelled `buzz.voltage.cloud/work-accounts` in the developer namespace, key `accounts.json`. Edit with `kubectl --context agent-cluster`, keeping the `resourceVersion` so a concurrent write fails instead of being overwritten.
- Gemini accounts have no token. Hosted Paseo keeps its `antigravity` provider disabled.

This moves a credential, which the runner design avoids. A setup token never refreshes, so a copy cannot break the runner's login. The developer profile's token already reaches the daemon the same way.

### Delivery

After each store write that can change it (`set_token`, `rename`, `revoke`, and a finished Claude sign-in, which can rename the account), the manager rewrites one key of the owner's daemon Secret, `BUZZ_PASEO_WORK_ACCOUNTS`: `{"version":1,"accounts":[{"id","provider","alias","token"}]}`. It lists every account that has a token and is not `revoked` or `on_hold`, in connection order. With none, the key is absent. The write is skipped when nothing changed, and when the developer has no daemon Secret.

If the store write succeeds and the daemon write fails or takes over 10 seconds, the action fails with the retryable `work_account_delivery_failed`. A revoke reports it only after its cleanup, so a failing daemon Secret never blocks the cleanup. A retry with the same revision finds the stored value equal to the request, succeeds, and repeats the daemon write. Any store edit at a stale revision whose result equals the stored value succeeds the same way. The store is the record: the manager also rewrites the key for every developer at startup and every 60 seconds, so a failed delivery converges without a client retry. The pass runs whatever the routing switch says: stored tokens are delivered, and cleared ones removed, while worker routing is off. A sign-in keeps its result when its delivery fails; the periodic pass delivers the new alias. Enrollment (`buzz paseo setup`) recomputes the key from the store.

Terraform mounts the key as `work-accounts.json` in the daemon's credentials directory (`PASEO_CREDENTIALS_DIR`), never as an environment variable. The kubelet refreshes the file without a restart, usually within a minute.

### Picker

- For routing and authorized diagnostics the daemon registers an internal provider for each account: id `wa-<account key>`, label **Personal assistant (Claude · alias)** or **Personal assistant (ChatGPT · alias)**. Each provider has the same tool, permission, and sandbox restrictions as the profile-token assistant of its provider. It exists also when the developer profile has no token.
- The hosted new-chat picker shows **Personal Assistant** and named workers with verified workspace access. Account details stay in Setup. Explicit provider launches remain available for diagnostics. The [managed profile](../voltage/images/paseo-daemon/README.md#native-agent-profiles) and inbox handoffs resolve a native provider at launch. The profile ID stays with the owner when that choice changes.
- The daemon reads `buzz paseo work-accounts roster` with its enrolled gateway key. The manager supplies the owner's pool, status, usage marks and model policy. If the roster or marks cannot be verified, the managed launch stops. Only accounts with matching mounted credentials and enabled launchers qualify.
- A configured pool restricts selection to its tiers. With no tiers the daemon uses ready work accounts as one tier. With no accounts, tiers or work credentials it tries the enabled profile subscriptions in order, Claude then Codex. An exhausted work pool never falls through to a profile or API key.
- A hash of the new chat ID spreads launches within a tier. A pending launch reserves its account in this daemon until creation finishes or fails. Another launch can try the other accounts and tiers. The selected provider gets the model and effort from the owner's default level where configured.
- Each admission checks the manager's marks and asks the existing Claude or Codex usage source for current windows. Gemini uses manager marks. A full subscription window or explicit limit blocks the account regardless of paid credits. As with [worker routing](../perf/ACCOUNT_RESERVE.md#what-the-fixture-measures), unavailable measurements alone do not establish exhaustion, and rejected authentication (`problem.kind === "rejected"`) is distinguished from quota depletion rather than treated as a limit. The daemon does not purchase resets or turn on overages.
- A routed session stores an owner and provider binding in its labels. Follow-up turns revalidate the current owner, account, roster, mounts, and grants before submitting. Revoked authorization, rejected credentials, owner mismatch, arbitrary errors, and ambiguous disconnects never trigger failover.
- On a confirmed subscription limit, the daemon continues the same visible chat on another authorized eligible subscription in the owner's pool (same or different provider), creating a fresh native session while preserving chat identity, visible history, and tool policy. It strips provider-specific mode, model, feature, and environment overrides, clears stale pending approvals from the outgoing session, and delivers a bounded, secret-scrubbed structured continuation context on the first turn (goal, open work, references, pending approvals as context only, and explicit missing context; falling back to existing recorded relay threads if the local timeline is unavailable). The daemon serializes turn admission per chat. If submission was interrupted before acknowledgment, the next explicit turn receives recovered context with an uncertainty warning. It must check current state before acting. The daemon never resubmits the interrupted prompt or reuses previous approvals. Without replacement capacity, the chat stays recoverable with the earliest known reset. Existing native sessions and explicit provider launches keep their own behavior.
- The agent watcher reloads the providers when an account is added, renamed, or removed. A token change alone needs no reload.
- The provider's launcher reads the token from the file when the session starts. It sets only `CLAUDE_CODE_OAUTH_TOKEN` or `CODEX_ACCESS_TOKEN` and clears the other model variables. A missing account fails the launch. It never falls back to the developer profile.
- While the session runs, the launcher checks the file every 15 seconds. When the account is removed or its token changes, the launcher stops the session and every process it started (its process group). The CLI runs in its own process group, so the launcher forwards Paseo's stop signals to that group and empties it whenever the CLI exits. If the launcher itself is killed with SIGKILL, that group is not cleaned up; Node has no parent-death signal.

Removing an account from Paseo, revoking it, or putting it on hold ends its daemon sessions within about two minutes: the kubelet refresh plus one check. The token stays valid at the provider until the owner revokes it there (claude.ai settings, or the ChatGPT workspace).

### Phases

1. This change: per-account tokens and the picker.
2. Automatic switch: when a conversation reaches its account's usage limit, continue it on the next ready account, as worker [continuation](#usage-limit-continuation) does.
3. Owners can authorize saved Codex tokens for workers (`enable_codex`), and Claude accounts with a saved subscription setup token (`set_token`) automatically deliver that token across concurrent worker Pods without a volume lock. Legacy volume-backed Claude accounts remain supported as a single-pod fallback.

## Hosted account contract

The Buzz owner connects the accounts they are authorized to use and chooses an ordered account list for each worker. An owner can connect several accounts for each provider and can mix providers in one list.

### Accounts

- The manager keeps one account store for each owner. The store is a manager-only Kubernetes Secret in the owner's developer namespace. Each account has:
  - `id`: an immutable, random internal ID. The ID is the only account reference. It is scoped to `(owner_pubkey, provider)`.
  - `provider`: a validated provider name (`codex`, `claude`, or `gemini`). The stored value is a string, so a new provider (for example Gemini) needs no schema migration.
  - `alias`: a display name only. An alias can repeat or change. It never selects an account, so reusing an alias cannot redirect a thread pin.
  - `org`: the organization or workspace that the provider reported at enrollment, if any. It is display information only and never gates a launch.
  - `status`: `pending`, `ready`, `revoked`, or `on_hold`.
- The store is one object, so each change is one atomic write. Its Kubernetes `resourceVersion` is the revision that every edit must name.
- An account is `ready` only after an owner-authenticated, encrypted credential enrollment of a subscription login. Codex and Claude accept the subscriber's connected work or personal login. Hosted Gemini enrollment requires `voltage.cloud`.

### Pool

The owner's store also holds a pool: up to 4 priority tiers of account IDs, highest priority first. Each tier has at least one account. An account is in the pool at most once. Providers can mix in a tier.

- Selection skips revoked, on-hold, and not-enrolled pool accounts, accounts that a usage-limit mark covers, and accounts of a provider the launch cannot start. It spreads new threads across the remaining accounts of a tier: a hash of the thread picks one, so the same thread gets the same account. It moves to the next tier only when no matching account of the tier has capacity: each is exhausted or a busy Claude runner. A busy tier is passed as a busy list entry is passed. Selection refuses as busy, and the launch retries, only when no later tier or fallback has a free account.
- Only a direct owner-signed `pool` request sets the tiers. It names the store revision. Every pooled account must be the owner's and not revoked.
- Revoking an account leaves it in the pool. Selection skips it. The pool never adds the developer's default profile or API billing.
- The `pool` field is absent while the pool is empty, so a store without a pool is unchanged on disk. A manager older than this schema refuses a store with a pool (`work_accounts_unavailable`), so it fails closed.

### Worker list

- A routed worker registration is `version: 2`. It adds `routes`, an ordered list of 1 to 8 entries, and `policy`. It uses the existing `(owner_pubkey, agent_pubkey, relay)` registration binding.
- Each entry is one of:
  - An account: `{provider, account, model?}`. The account ID is the only reference.
  - A selector over the owner's pool: `{"select": {provider?, model?}}`. Each set field narrows the pool. A model needs a provider. The provider is a string, so a new provider needs no schema change.
- Each account and each selector is in a list at most once.
- `policy` has two fields. The default is `{"fallback": "none", "review_independence": "off"}`, and the default is not stored.
  - `fallback`: `none` refuses a launch when every entry is exhausted and shows the earliest reset. `pool` then selects from the owner's pool. There is no fallback to the developer's default profile or API billing, and the schema has no value for one.
  - `review_independence`: `off` has no preference. `soft` prefers a provider other than the delegating author's for a delegated review. If no such account has quota, the review runs on the same provider and the thread gets one notice. `strict` requires another provider or refuses. Use `strict` for a security reviewer role.
- An `assign` without `policy` keeps the stored policy, so an editor that does not know policies cannot reset one. Clearing the list clears the policy. A policy without a list is refused.
- A launch whose walk reaches a selector selects from the pool ([Pool](#pool)). A selector with a model sets that model on the selected account. When no ready pool account matches the selector or the fallback, and no other entry is left, the launch fails with `work_accounts_pool_unavailable`. After an exhausted list, `fallback: pool` selects from the whole pool. A revoked, on-hold, or not-enrolled account entry still fails the launch before any fallback.
- `review_independence` is stored and checked, but not applied yet: a launch does not carry the delegating author's provider. A worker with `soft` or `strict` launches as with `off`.
- A worker without a list stays `version: 1`. It routes automatically or keeps the developer's existing model profile ([Automatic routing](#automatic-routing)).
- A `version: 2` registration is stored under the label `buzz.voltage.cloud/mobile-launch: v2`. A `version: 1` registration keeps `v1`. Managers older than routing list, start, and save only `v1` registrations, so they cannot start a routed worker with the default profile or overwrite its list. Current managers read both labels and require the label to match the stored version. Clearing a worker's list writes `version: 1` and the `v1` label again.
- An older manager's agent-signed thread deploy does not read the registration. Before you roll the manager back past routing, clear every worker's list.
- An agent-signed thread deploy checks every `v2` registration of its owner and agent in the namespace, whatever relay spelling the request uses. A routed registration on another relay spelling refuses the deploy (`work_account_relay_mismatch`). An unreadable `v2` registration refuses it too (`work_account_store_failed`).
- An agent-signed redeploy keeps the owner's list. Only the direct owner can change it.

### Automatic routing

Routing is on by default for each owner (decision by Taylor, 2026-12-14). A worker without a custom list selects from its owner's ready accounts, of any provider, once its owner has connected one. The owner takes no enable step. The manager computes the list at each launch from the owner's account store, so the list follows accounts as they become ready, are added, go on hold, are revoked, or are exhausted. No UI needs to be open and no background job runs.

The automatic list is one selector over the owner's pool ([Pool](#pool)). An owner without a pool has an implicit pool of one tier: every ready account in connection order. So new threads spread across all ready accounts, and an exhausted account is skipped until its mark ends. An owner who prefers some accounts sets a pool. The harness follows the selected account's provider: a Claude account runs `claude-agent-acp`, a Codex account `codex-acp`, and a Gemini account `agy`. A worker set to Claude Code can run on Codex, and the reverse. A worker's harness must be one of these three; any other harness keeps the developer profile (row 5).

This replaced automatic routing over the worker's own provider only (2026-12-19). That change let a Codex worker of an owner who connected only Claude accounts keep the developer profile, and it never rerouted a worker whose developer profile workspace was out of credits.

#### Requests that name a connector

Set `BUZZ_CONNECTOR_ROUTING_NAMESPACES` to `"*"` on the Sandbox manager to enable connector routing for all configured owners and all their workspaces. The manager resolves the set at startup, including newly provisioned owners on the next config reload and restart. An explicit comma-separated list restricts rollout to those configured namespaces. An empty setting disables it. This requires the work account broker and the manager image with the worker's pinned Codex CLI.

Start a new thread with a named agent on automatic routing. Ask it to **use** a connector by name, for example “Use Gmail and HubSpot to check the contact” or “Check Google Drive for the proposal.” Gmail, Google Drive, Slack, HubSpot, DocuSign and Grain are supported. Matching is a heuristic for explicit actions close to a service name. A general question about plugins or a request that just mentions email keeps ordinary routing. An owner or a live delegated gateway can make the request. A verified swarm brief can do the same for its own worker. Custom lists, shared requests, scheduled workflows and direct jobs keep their existing rules.

The manager checks eligible Codex work accounts in the owner's pool in tier order. It calls `app/installed` with `forceRefresh: true` on the pinned Codex app server. One account must report every requested app as enabled and callable. The manager recognizes the six official app IDs from the Codex plugin manifests and accepts exact runtime names for other IDs. A directory listing alone cannot qualify an account. Normal quota and spread rules still apply. Legacy token-only accounts cannot prove access. The check uses a private memory-backed home, a short-lived broker login without refresh authority, a single subprocess slot and a 55-second total deadline. It starts no model turn and calls no app tools. App availability does not establish permission to perform a particular action. Connection and approval policies still apply.

The probe reads the installed tool snapshot with limits of 2 MiB per frame and 16 MiB overall. A cold lookup can take around 30 seconds. Each app server gets up to 48 seconds within the total deadline. Allow memory for one Codex process alongside the manager. Use at least 512 MiB for the staging pilot and check memory while exercising the lookup. Operators can run the read-only smoke test with a locally signed-in CLI using `cargo test -p buzz-sandbox-reaper local_codex_installed_tools_refresh -- --ignored`.

A failed check stops the launch. The thread notice and worker status identify requested apps that were absent from the runtime snapshot, disabled, or enabled without callable tools. They distinguish apps available only on separate accounts from an empty pool or a failed check. An absent app does not establish that the user disconnected it. Compare the account and workspace in Codex with the automatic pool in Setup before reconnecting anything. For diagnostics, search manager logs for `connector routing refused launch` and the developer namespace. The `check` field omits credentials, raw provider text, account identifiers and unrelated apps. Search for `connector routing found a matching account` to confirm a match or `connector access check finished` for a discovery request. Both include elapsed time and any probe error. Discovery logs omit the inventory.

Only the requested app identifiers are added to the thread pin. A quota move must satisfy those same requirements. A manager predating this change will refuse pins with the new field. Removing a namespace stops new connector routing and prevents new checks on its connector pins. Keep a compatible manager for those threads.

A running thread keeps its account. Newly launched parents with delegation tools get instructions to use one same-persona worker for a channel-safe follow-up if the local connector is missing. The worker has its own thread in the same channel. The parent reads its reply and reports back. This handoff depends on the agent following its instructions. Existing Pods need a fresh thread to receive them. No access is granted to other personas.

For a read-only pilot, start a new conversation and ask “Use Gmail to check whether you have a Gmail search tool. Do not open messages.” Verify the account selection and the agent's tool report separately. Confirm a general task still routes normally and a missing app produces a visible refusal.

#### Questions about tools

Ask “What plugins can you use?” or “Do you have access to HubSpot or DocuSign?” in an owner-started channel thread. The agent should inspect its local tools and call `buzz-swarm`'s `connector_access` tool for a fresh report, including when it is running on Claude. A question such as “Check whether you have a HubSpot contact search tool” also starts the worker for discovery, even if no eligible account has HubSpot. Ask for the verified groups separately from the tools in this session. Asking about access does not require both apps on the same account. An action such as “Search HubSpot and send a DocuSign envelope” still needs both together.

The tool checks the supported apps on this persona's ready, unexpired Codex accounts in the automatic pool, excluding quota holds. Each group in `verified_groups` contains apps verified together. Groups omit account names and identifiers. A complete check can find no apps. A partial check confirms the listed apps only. If no account is eligible or the check fails, report that limitation. Never infer that the owner has no connections from a local tool list. The check does not open records, start a worker, change a pin or verify permission to take an action.

Deploy both the manager and agent images. The same namespace opt-in applies. Only a newly launched interactive parent with a live session grant can request the report. A follow-up on that parent can check again. Old running Pods keep their original tools. The manager declines inventory for custom lists and developer profiles. Scheduled workflows, jobs, shared requesters and delegated workers cannot query it. A quota continuation keeps the original profile but does not inherit an interactive grant. Use a new owner thread to check again. Tell the agent to recheck if it repeats a past answer.

#### Settings

- **Bound setting.** A worker that may route automatically stores its setting in its registration body: `"automatic": "auto"` or `"automatic": "default"` (follow the owner's default), with `"cross_provider": true`, as `version: 2` under the `v2` label. The manager binds a worker with `default` at its first automatic launch, and when the owner chooses `auto` or `default`. A binding that a manager with own-provider routing wrote has no `cross_provider`; the next automatic launch rewrites it with the marker before it pins. Older managers, including the deployed `446c61c5` and every manager with own-provider routing, refuse unknown body fields and refuse any agent-signed deploy while a `v2` registration in the namespace is unreadable. So after a rollback they refuse a bound worker instead of launching it on the developer profile. They also cannot assign or clear its list, so an older clear can never leave a stale setting behind.
- **`off`.** The annotation `buzz.voltage.cloud/work-routing: off` on a `version: 1` registration. `off` means what an older manager's clear means: the developer profile. So older managers may read and keep it.
- **No setting.** A worker never configured. It follows the owner's default, and only such a worker is checked for an older clear (row 10).
- **Owner default.** The manager-only Secret `buzz-work-routing-<hash>` (label `buzz.voltage.cloud/work-routing-default: v1`) holds `auto` or `off`. Without it, the default is `auto`. It is a separate Secret, so no older manager rewrites or drops it.
- **Custom list.** A `version: 2` list always wins. Its pins, models, and policy are unchanged. Assigning a list drops a bound setting.

#### Effective route

The manager decides each launch in this order. The first match wins.

| # | Condition | The launch uses |
| --- | --- | --- |
| 1 | The worker has a custom list. | The custom list |
| 2 | The worker's setting is `off`. | The developer profile |
| 3 | The operator set `work_account_routing: false`, and the worker is not bound. | The developer profile. A bound worker continues to rows 4–11: it keeps the developer profile where a later row says so (for example row 9, an owner who never connected an account), and is otherwise refused with `work_account_routing_disabled`. |
| 4 | The worker is an operator-enrolled pilot worker. | The developer profile |
| 5 | The harness is outside the supported set of `claude-agent-acp`, `codex-acp`, `codex` and `agy`. | The developer profile |
| 6 | The worker may answer someone other than its owner: `respond_to` or `BUZZ_ACP_RESPOND_TO` is `allowlist`, `anyone`, or an unknown value, or the worker has an allowlist. | The developer profile |
| 7 | Another relay spelling of the worker has the setting `off`. A registration's name binds its relay spelling, so a worker can have one per spelling. | The developer profile |
| 8 | The worker's setting is not `auto`, and the owner's default is `off`. | The developer profile |
| 9 | The worker's setting is not `auto`, no account of any provider is `ready` or `on_hold`, and neither an account of the worker's own harness provider nor (for a worker already bound with `cross_provider`) an account of any provider is `revoked`. A pending account never signed in. A revoked Codex row counts only after worker enrollment. A revoked account of another provider leaves an unbound worker that never routed on the developer profile, as before cross-provider routing. | The developer profile |
| 10 | The worker has no setting at all, and it has a thread pin without the `buzz.voltage.cloud/work-pin-source: auto` label. An older manager routed it with a custom list and then cleared the list. | The developer profile, flagged for review |
| 11 | Otherwise | A selector over the owner's pool, or over one tier of every `ready` account in connection order, of any provider. The list is empty when no account is ready. While the operator switch is off, the launch is refused with `work_account_routing_disabled`. |

An automatic list behaves like a custom list from there on: pins, busy runners, usage-limit marks, continuation, and the owner-only rule work the same way.

Every routed launch picks its model the same way: the entry's or selector's model, then the worker's own model when the selected account's provider runs the worker's own harness, else the provider's default. A worker that moves to another provider's harness loses its model settings (`BUZZ_ACP_MODEL`, `ANTHROPIC_MODEL`, `BUZZ_AGENT_MODEL`) and its harness arguments, so a model name of one provider never reaches another. A Claude delivery from a Codex harness also drops the `CODEX_` and `OPENAI_` variables from the launch, policy, deploy, and manager environments, the same four the Codex delivery scrubs.

| Worker harness | Selected account | Command | Model |
| --- | --- | --- | --- |
| `codex-acp` | Codex | `codex-acp` | Entry model, else the worker's |
| `codex-acp` | Claude | `claude-agent-acp` | Entry model, else Claude's default |
| `claude-agent-acp` | Codex | `codex-acp` | Entry model, else Codex's default |
| `claude-agent-acp` | Claude | `claude-agent-acp` | Entry model, else the worker's |
| any of the three | Gemini | `agy` | Entry model, else the worker's for `agy`, else Gemini's default |

Once an owner has connected an account, billing never changes silently:

- When the list is empty, a new thread fails with `work_accounts_auto_unavailable`. This happens when every connected account is on hold, when the owner revoked every account and either one of them is of the worker's own harness provider or the worker is already bound for cross-provider routing, when the owner's pool holds no ready account, or when a worker set to `auto` has no ready account. When every account is at its usage limit, it fails with `work_accounts_exhausted` and the earliest reset. None of these falls back to the developer profile or API billing.
- The operator kill switch refuses every bound worker, as it refuses custom lists. A worker that never routed keeps the developer profile.
- An owner who never connected an account keeps the developer profile, as does a worker or default the owner set to `off`.

Other rules:

- A pin created from an automatic list carries the label `buzz.voltage.cloud/work-pin-source: auto`. A pinned thread keeps its account. If that account is revoked or on hold, the thread fails with that reason, as it does with a custom list. This includes after the owner revokes their last account.
- A shared requester never uses an automatic list. In a thread without a pin, the launch keeps the developer profile, as before. In a thread pinned to a Claude, Codex or Gemini account, the launch is refused with `work_account_owner_only`.
- An agent-signed deploy follows the same rules. It reads a bound setting from the `v2` registration on the request's relay spelling, or `off` from the `v1` one, and row 7 applies. It checks the harness and audience from the deploy itself. A first deploy has no registration yet and follows the owner's default. If it routes automatically, the manager saves a bound registration from the deploy before its Sandbox starts, so there is no unbound moment. If the deploy then fails, that registration stays, and the next deploy replaces its snapshot.
- The binding write checks that the registration still has the setting the launch was planned with. If the owner changed it in between, the launch is refused with the retryable `work_account_store_failed`, and the retry follows the new setting.
- The deploy check and row 7 read every page of the namespace's registrations, up to 16 pages of 256. A failed read, or more pages than that, refuses the launch with the retryable `work_account_store_failed`. The deploy check never skips: it is what stops a custom list on another relay spelling from launching on the developer profile.
- Automatic routing covers channel threads. A direct-message session of a worker whose setting is not `auto` keeps the developer profile, as before, and reads no routing state. A worker set to `auto` refuses it with `work_account_needs_thread`, as a custom list does.
- A live session keeps its route until it ends, so its redeploy is never refused for a changed launch. A live session is a Sandbox that has not ended, which exists before its Pod. Its route is the account label in the Sandbox's Pod template, or none for the developer profile.
  - A thread live on the developer profile keeps it, even with an old pin. Its next session routes automatically.
  - When the owner sets a worker or the default to the developer profile (rows 2, 7, and 8), a thread live on its pinned account keeps the pin until that session ends, with the same refusals. This holds for a custom list's pin as well as an automatic one. While the operator switch is off, that launch is refused instead. The thread's next session uses the developer profile.
- Clearing a custom list with `assign` and no entries stores `off`, so a clear from an older Setup keeps its old meaning.

#### Recovery

| Refusal | What the owner does |
| --- | --- |
| `work_accounts_auto_unavailable` | Connect or reconnect an account in Ghost Kitchen Setup, add a ready account to the pool, or set the agent to **Developer profile**. |
| `work_accounts_pool_unavailable` | Add a ready account that matches the selector to the pool, or change the agent's list. |
| `work_account_revoked`, `work_account_on_hold` on a pinned thread | Reconnect the account, or start a new thread after setting the agent to **Developer profile**. |
| `work_account_routing_disabled` | Ask the operator to turn routing back on, or set the agent to **Developer profile**. While the switch is off, the manager still allows `routing` and `set_mode` with `off`, so Setup can do this. |
| A failed first deploy left a bound registration | The deploy's snapshot stays registered and listed. Deploy again to replace it, set the agent to **Developer profile**, or remove the agent. |

#### Owner actions

These `workaccounts` actions are open to the owner key and the owner's enrolled hosted gateway. A manager without automatic routing refuses them as unknown actions.

- `routing {relay}` returns the owner's `default` and `default_revision`, and one row for each worker on the relay: `setting` (`default`, `auto`, `off`, or `custom`), `uses` (`auto`, `custom`, or `developer`), the `accounts` the launch can use in pool order, `reason` (a fixed code from the table above, or `no_ready_account`), `review`, and the registration `revision`. An automatic row names no `provider`, because its launches select across providers; a manager with own-provider routing named the worker's provider there. It is the preview of every agent; nothing changes.
- `set_default {revision, default}` sets the owner's default. The empty revision creates it.
- `set_mode {agent, relay, revision, mode}` sets one worker to `auto`, `off`, or `default`, in one resourceVersion-checked write. Each value clears a custom list. `auto` and `default` bind the worker; `off` releases it. The write reads nothing but the registration, so a failed store read never blocks it. The reply carries the worker's row. If the write succeeded but the row cannot be read, the row has `uses: unknown` and `reason: preview_unavailable`.
- While the operator switch is off, only `routing` and `set_mode` with `off` are allowed. Rows of routed or bound workers then carry `reason: routing_disabled`.

Each write names the revision it read. A stale revision fails with `work_accounts_conflict`, unless the stored value already equals the request, which makes a lost reply safe to retry. The CLI exposes these actions as `buzz paseo work-accounts routing`, `set-default`, and `set-mode`.

#### Mixed versions

| Combination | Behavior |
| --- | --- |
| Older manager (`446c61c5` or earlier routing release), bound worker | The manager cannot read the `v2` body. A launch or `start` of the worker is refused, and while the registration is in the namespace, every agent-signed deploy there is refused (`work_account_store_failed`). It never launches the worker on the developer profile. |
| Manager with own-provider automatic routing, worker bound with `cross_provider` | The same as the row above: the manager refuses the unknown field. Workers that this manager bound before the upgrade and that never launched since keep no marker; that manager reads them and routes them on their own provider again. |
| Manager with own-provider automatic routing, thread pinned to another provider than the worker's harness | A pinned thread cannot start the saved command, so its launch fails with `work_account_provider_mismatch`. |
| Older manager, custom list with a selector, `fallback: pool`, or an entry of another provider | Refused at launch (`work_account_selector_unsupported`, `work_accounts_exhausted`, or `work_account_provider_mismatch`). |
| Older manager, worker set to `off` or never configured | The manager reads the `v1` body, ignores and keeps the annotation, and launches with the developer profile, as these workers do on the newer manager. |
| Older manager, newer Setup | The manager refuses `routing`. Setup shows that this manager cannot route agents automatically. |
| Newer manager, older Setup | The `list`, `read`, and `assign` replies keep their shape. A clear from an older Setup stores `off`. Older Setup does not show automatic routes. |
| Newer manager, older buzz CLI on the hosted daemon | The CLI has no `routing` action. Setup reports the failure, and launches are unaffected. |

Managers older than work account routing (before `v2`) never read `v2` registrations. They refuse an owner `start` of a bound worker as unregistered, but an agent-signed deploy would launch it on the developer profile and overwrite the registration. No such manager serves a developer namespace on staging. Do not roll back past `446c61c5`.

**Rollback.** A rollback to `446c61c5`, or to a manager with own-provider automatic routing, changes no billing silently. Bound workers fail clearly, and agent-signed deploys in their namespaces fail until every bound worker is released. Before a rollback, either:

1. Accept the refusals until the newer manager returns. Nothing needs to change, and roll-forward restores every worker.
2. Or, for each worker that should keep working on the older manager, have its owner choose **Developer profile** (`set_mode off`). That releases the worker to a `v1` body, an intentional billing change. Run `buzz paseo work-accounts routing` per owner to find bound workers: every row whose `setting` is `auto` or `default`, and whose `uses` is not `custom`.

### Operations

Only direct owner-signed `workaccounts` requests enable Codex workers, revoke an account or set the pool. The owner key, or the owner's enrolled hosted gateway, may list, read, connect, rename, assign, and run the sign-in actions (see **Hosted gateway operations** in [Relay transport](remote-agents.md#relay-transport)). An agent key, any other gateway, or a shared requester cannot. Each write names the revision that it read and fails on a conflict. A requester can start an authorized worker. No start, mention, or launch field selects an account.

A `list` that names the owner's `relay` also returns what an agent roster shows. Each account has `exhausted_until` (Unix seconds) while a usage-limit mark covers it. `workers` lists every registered worker of the owner on that relay by key and display name, with the account IDs its list names, in order. It carries no instructions or other agent settings. A `list` without `relay` returns only the accounts, so older clients that refuse unknown fields keep working. An unreadable marks store sets `marks_unavailable`. Selection still fails closed on it.

Credentials enter only through an owner-authenticated, encrypted enrollment operation with replay protection. They never appear in prompts, relay fields, logs, client state, checkpoints, or quarantine.

### Thread pins and launches

```mermaid
flowchart LR
    Setup[Ghost Kitchen Setup] -->|Owner-signed account and list edits| Manager[Sandbox manager]
    Manager -->|Account ID| Vault[Manager-only work account store]
    Vault -->|Selected Codex workspace token| Manager
    Manager -->|One generation-bound launch credential| Codex[Codex Sandbox]
    Manager -->|Authorized worker and account ID| Runner[Private Claude account runner]
    User[Subscription owner] -->|Native Claude Code sign-in| Runner
    Runner -->|Buzz thread events| Relay[Buzz relay]
    Codex -->|Buzz thread events| Relay
```

One resolution path runs before every dispatch that can reach a provider: an owner start, a delegated or scheduled start, a shared requester's mention, checkpoint recovery, and an agent-signed thread deploy.

1. Read the registration. A `version: 1` registration routes automatically or launches as before ([Automatic routing](#automatic-routing)).
2. If routing is disabled on the manager, fail the launch.
3. If the thread has a pin, use the pinned account, even when the list changed later. Check the account again.
4. Otherwise select an account ([Usage-aware selection](#usage-aware-selection)) and create the pin. The pin write is create-only. When two launches race, the loser uses the winner's pin. The pin exists before any launch Secret.
5. Deliver the account's credential through the launch Secret of the approved Sandbox generation. Bind it to that generation and Pod UID.
6. At credential admission, after the generation's Sandbox exists and before its launch Secret is written, read the owner's account store again. If the pinned account is no longer ready, or a Gemini or Codex account no longer holds the delivered sign-in, refuse the launch. Every fresh, resumed, or recovered generation of a routed launch passes this check.

Only a usage-limit continuation changes a pin. It applies to every requester the pinned provider serves, and moves only within the owner's own list. A revoked or on-hold account, a provider mismatch, or a missing enrollment fails the launch with a sanitized reason. The routing selector treats the account’s org as display information. Gemini checks the cached email at enrollment and again before its harness starts. The manager never falls back to the developer's default profile or to API billing.

#### Revocation and new generations

A revoke writes the account store first. Then it ends every session on the account. It lists the Sandboxes and the Pods that carry the account label, and deletes each one with its own UID as a precondition. A Pod is deleted with a 1-second grace. A Sandbox is deleted with foreground propagation. The revoke repeats this until neither list has an entry, and only then reports success. No session is exempt by launch phase: a running session ends too, as it does for a Claude account.

- The work is rebuilt from the cluster on every attempt. A retry, or a new manager after a restart, finishes what an earlier attempt started. A Pod whose Sandbox is already gone, a Pod that started during an earlier cleanup, and a Sandbox whose Pod does not exist yet are all found by their label.
- A same-name replacement without the account label is another session, and the UID preconditions leave it alone. A replacement with the label is a generation on the revoked account. Admission refuses it, and the revoke ends it.
- A launch that creates its Sandbox after the revoke's last list reads the revoked store at credential admission and is refused.
- DELETE only starts a deletion. The API server removes a gracefully deleted Pod only after the kubelet reports its containers stopped. So after a revoke succeeds, no session on the account runs, and no new generation starts on it. The revoke never force-deletes. A force deletion by someone else can remove a Pod object before its processes stop.
- If the lists are not empty within 60 seconds, the revoke fails with the retryable `work_account_revoke_incomplete`. The account stays revoked, and revoking again repeats the wait. While a Sandbox or Pod with the account's label remains (or, for Claude, its volume), the account list marks it `cleanup_pending`, also after a reload or a manager restart, and Setup offers **Finish revoking**.

### Gemini subscription

Hosted Gemini uses the unmodified, pinned Antigravity CLI. Connect a named Gemini account in **Hosted work accounts**. On Linux, use the owner CLI to finish native Google sign-in.

1. Run `buzz paseo work-accounts list` to get the account ID and store revision.
2. Run `buzz paseo work-accounts enroll-gemini --account <id> --revision <revision>`.
3. Complete the Google sign-in with the Voltage Workspace account. In Ghost Kitchen Setup, refresh the account list and assign the ready account to the worker.
4. To replace a sign-in, repeat enrollment with the current revision and the same account ID.

Enrollment saves agy's sign-in and the ready status in one revision of the manager-owned Kubernetes account Secret. The AWS developer profile contains no Gemini auth. The manager delivers the selected sign-in only in the authorized launch generation's Pod-owned Secret. The bootstrap clears the launch variable before starting any helpers and prepares the sign-in for `agy acp`. Unrouted workers and standalone subagent claims have no Gemini credential delivery.

The cached email helps the trusted subscriber catch accidental account selection. It provides no independent identity verification. Sandbox tools share agy's UID and can change its auth state after startup. Revocation clears the stored sign-in, refuses later launches, and ends every session on the account, running ones included ([Revocation and new generations](#revocation-and-new-generations)). A running session's uncheckpointed work ends with the revoke.

Routed Gemini serves the subscriber's requests. A shared requester skips Gemini and Claude entries, and a shared request cannot join a thread pinned to either subscription. Structured adapter limits can move a thread to the next eligible account. An Antigravity warning in assistant text stops the current session and leaves shared quota state intact.

Live Google sign-in, real quota exhaustion, and Gemini Team seat entitlement still need verification. Before rolling the manager back to a version without hosted Gemini, clear Gemini routes and revoke their enrollments.

### Codex subscription

The owner saves a ChatGPT workspace token for Paseo. That choice alone leaves workers unchanged.
On the personal host, **Use _name_ for workers** sends `enable_codex` with the account ID and store revision.
The CLI action is `buzz paseo work-accounts enable-codex`. It reads those two fields as JSON on stdin.
Only the direct owner can authorize worker use. A gateway can change the assistant token independently.

The manager records the current token in `codex_worker` and sets `ready` in one conditional write.
Both copies use the existing manager-only Kubernetes account Secret from #476.
A later assistant update cannot change the worker token. A replacement worker token needs a new account ID.
Revocation clears both credentials. A credential-free marker records the previous enrollment and prevents fallback after the last revocation.
The manager checks token format. The provider checks token validity when the adapter starts.

An eligible worker selects from the owner's ready accounts ([Automatic routing](#automatic-routing)), or uses its custom list.
The worker list response includes `compatible_providers` so Setup can filter choices by the saved launch command. A `codex-acp`, `claude-agent-acp`, or `agy` worker can use Codex, Claude, and Gemini accounts; any other command only Gemini.
The manager checks the actual command before it creates a first pin. If an older client saved an incompatible order, correcting the order allows a retry in that thread.
The manager uses the existing runner service account and model-free routed profile. It mounts no Claude volume.
That role cannot read the developer profile or the account store.
The manager supplies the selected token through the generation-bound launch Secret. It checks the token again at credential admission.
The image consumes the launch value before running bootstrap helpers and sets `CODEX_ACCESS_TOKEN` for the harness.
Each workspace token grants access to its issuing workspace. There is no API key or saved ChatGPT login in the routed profile.
These workers use the packaged Codex adapter and serve the owner.
Owner-started threads can [delegate to Buzz workers](swarm-routing.md#delegation-from-a-coder).
Each worker gets its own account selection. Headless Kubernetes claims stay disabled.
A recognized usage limit can continue a pinned thread on another eligible account.

**Rollout.** First deploy the agent image with the Codex runner check. Then deploy the manager, CLI and matching Setup bundles.
The runner needs the existing `claude_runner` configuration, service account and routed profile grant.
An older agent image refuses the routed profile. An older manager refuses a store with `codex_worker`, even after revocation.
Keep a compatible manager during rollback. To stop worker charges, revoke the account and verify cleanup before changing worker settings.
Do not remove the marker to restore compatibility. That could silently change billing.

### Claude Code subscription

The route is on whenever the manager has its `claude_runner` settings, which a normal Terraform apply creates. It runs on Voltage's Claude Team subscriptions. Setting `claude_subscription_routing: false` disables the shared runner configuration. It stops new Claude subscription launches and disables Codex worker enrollment and launches. Hosted personal assistants keep their own tokens.

#### Shared setup-token Claude workers

When a Claude account holds a long-lived, non-refreshing `claude setup-token` (`sk-ant-oat01-…`, saved via `set_token` or the direct-jobs `POST /v1/work-accounts/{developer}/token` endpoint):

- Saving the token on a `pending` Claude account promotes it directly to `ready`; saving it on an existing `ready` account switches future launches to token-shared delivery without revoking or recreating it.
- Each launch delivers `BUZZ_CLAUDE_SUBSCRIPTION_RUNNER=1` and `BUZZ_ROUTED_CLAUDE_TOKEN` via the generation-bound launch Secret, rechecks the token at credential admission (`Admission::admit`), runs as the existing `claude-runner` ServiceAccount with the model-free routed profile, carries `buzz.voltage.cloud/claude-account=<key>` for revocation and usage-limit continuation, and mounts **no account PVC**.
- Because the setup token never refreshes and no `ReadWriteOncePod` PVC is mounted, token-shared Claude accounts bypass `runner_busy` and `busy_accounts` and run unlimited concurrent threads/agents per subscription. Live token-shared Pods also do not count as holding the account volume in `held_key()`, so they never block `claude_signin`.
- `profile.py` pops `BUZZ_ROUTED_CLAUDE_TOKEN` before running any bootstrap helper, validates its prefix and the routed profile, and sets `CLAUDE_CODE_OAUTH_TOKEN` only on the final harness `execvpe`.

#### Legacy volume-backed runner

A Claude account without a saved setup token continues to use the legacy `ReadWriteOncePod` EBS volume path as a single-pod fallback:

```mermaid
flowchart LR
    Setup[Ghost Kitchen Setup] -->|Owner-signed signin| Manager[Sandbox manager]
    Manager -->|Creates| Volume[(Account volume, ReadWriteOncePod)]
    Manager -->|Creates| SignIn[Sign-in runner]
    Owner[Owner's browser] -->|Anthropic's own sign-in, then one pasted code via Setup| SignIn
    SignIn -->|Unmodified claude auth login| Volume
    Manager -->|Thread pinned to the account| Work[Work runner: the thread's Sandbox]
    Work -->|CLAUDE_CONFIG_DIR| Volume
```

#### Runner

- Each Claude account has one EBS volume, the PVC `claude-account-<key>` in the owner's namespace, where `<key>` is the account ID without `wa_`. Its StorageClass is encrypted with a dedicated KMS key and is in no snapshot or backup policy.
- The volume's access mode is `ReadWriteOncePod`, so one Pod at a time mounts it. That Pod is the account's runner, and the unmodified `claude` binary in it is the one process that refreshes the account's token.
- A sign-in runner (`claude-signin-<key>`) runs the agent image's `buzz-claude-signin serve`. It has no agent key, no profile, no Secret, no AWS role, and no ServiceAccount token. Its only programs are `claude auth login` and `claude auth status`. It reports only `{logged_in, auth_method, subscription_type}` as its termination message. Only a `claude.ai` login makes the account `ready`; any other result leaves it needing sign-in.
- A work runner is the Sandbox of a thread pinned to the account. It mounts the volume at `CLAUDE_CONFIG_DIR=/var/lib/buzz/claude-account`, outside the checkpointed workspace. It runs as the `claude-runner` ServiceAccount and reads the routed profile, which has no model credentials. It has no headless Kubernetes claim token or sharing manager. An owner-started thread can [delegate to Buzz workers](swarm-routing.md#delegation-from-a-coder) through the manager. Each worker needs an available account or an eligible fallback route. The manager removes the request's model, billing, and sharing variables. Before the harness starts, `profile.py` requires Claude Code as the harness, an empty `models` block, no Bedrock, Vertex, or base URL override, and a `claude.ai` login from `claude auth status`. Any failure stops the session before a model request.
- The agent's own tools run as the same user as the binary, so they could read the login files. The agent image's Claude Code managed settings deny `Read` and `Edit` of `.credentials.json` and `.claude.json` on the volume, which the agent cannot lift. `buzz-acp` redacts `sk-ant-oat` and `sk-ant-ort` tokens by prefix in the NIP-AT transcript and the observer feed, and `buzz messages send` redacts them from posted content. A deliberately obfuscated shell read could still get past the deny rules; the remaining risk matches Claude Code on a laptop.
- One account runs one thread at a time. A new thread skips a Claude entry whose runner serves another thread and pins the next ready entry, so a worker with two Claude accounts runs two threads at once. When every remaining entry is busy, the launch fails with the retryable `work_account_busy` and pins nothing. A thread already pinned to a busy account keeps its pin and gets `work_account_busy`. A later launch in the runner's own thread is not busy. A busy runner never hides a revoked, on-hold, or not-enrolled entry: the walk stops there.
- A restart keeps the volume, so the account stays signed in and threads keep their pins. Claude Code's own session files stay on the volume.

#### Sign-in

Ghost Kitchen Setup → **Accounts** signs an account in through the browser. The terminal sign-in below stays available as **Use a terminal instead** until the browser handoff is proven on a hosted runner.

1. **Add account** with Claude Code selected stores the account (the name is optional) and starts the owner-signed `signin {flow: "browser"}`. **Sign in** or **Reconnect** starts it for an existing account. The manager creates the volume and the sign-in runner in browser mode, with a control token it derives from its own key, the Pod name and a nonce. The Pod keeps only the token's hash. The reply names the `attempt`, the runner's Pod UID, which is not secret.
2. The runner runs `claude auth login` unattended and reports the authorize URL on its control port (TCP 7682, reachable only from the manager). Setup polls `signin_status` every 3 seconds and shows **Open Claude Code sign-in** once the reply carries the URL. The manager and the CLI pass only an HTTPS URL on an Anthropic sign-in host. PKCE keeps the URL safe to show: the verifier stays in the runner's `claude` process.
3. The owner approves in their browser. A hosted runner cannot receive a localhost callback, so Claude shows a code. Setup shows one **Paste code** field. **Submit code** sends it through the owner-signed `signin_code` action, which names the attempt, to that runner's `claude` process, once. A code for an earlier attempt is refused before any runner sees it. Setup clears the field before the request. The plugin server passes the code to the CLI on stdin, and neither the CLI nor the manager logs or stores it.
4. The runner logs in to a scratch volume, off the account volume. It runs `claude auth status` there, with its output bounded, and copies only the login's two files (`.claude.json`, then `.credentials.json`) onto the account volume when the status is a `claude.ai` subscription. Both are copied beside their targets before either is renamed over the old one, the credential last. Only that result makes the account `ready`; the reply names the plan, and an account without a name takes the email Claude reports. A login that is not a subscription, or a status check that produced nothing, is `failed`; a runner that reaches its 15-minute deadline is `expired`. Neither changes the account, so a reconnect that fails leaves the current login working. Both offer **Try again**. **Cancel sign-in** is available while the runner works; it names the attempt, so a cancel from a stale Setup window leaves a newer sign-in open. A cancel without an attempt, from the terminal sign-in, closes only a terminal runner. Cancel never discards a login that may already be on the account volume. For a finished runner, `signin_cancel` records its result as `signin_status` does and replies with it. For a running one, it first asks the runner on its control port (`POST /cancel`); the runner takes the same lock as the step that copies the login onto the volume, so it either cancels before anything is copied or answers that it already copied it. Only a runner that confirms is deleted. A cancel whose attempt is already gone (a status read finished it, or another window cancelled it) replies with the account as stored, never a bare `cancelled`, so a saved login is never reported as cancelled; for a cancelled reconnect that is the previous login. One that already copied the login keeps running to its result, and Setup shows that result instead of "closed". An unreachable running runner is not deleted; the cancel is retryable. The runner also treats SIGTERM (Pod deletion, deadline or eviction, with a 5-second grace) as a cancel: it stops the login, writes no result and copies nothing, except in the sub-millisecond gap between its last cancel check and the renames, which a signal handler cannot lock. A sign-in on the owner's own computer never marks a hosted account ready.

Status reads of a finished runner are fenced by its UID: a read records the result only while the runner it read still exists, and it removes the runner with a UID precondition, so it never removes or overrules a replacement.

If Setup reloads during a sign-in, **Sign in** finds the open runner (`work_account_signin_running`) and resumes it.

The terminal sign-in:

1. In Ghost Kitchen Setup, the owner selects **Sign in** (or **Reconnect**) on the account. The owner-signed `signin` action creates the volume and the sign-in runner. It returns a one-time connect token. The token opens only that runner's terminal; the runner keeps only its SHA-256.
2. **Check sign-in** (`signin_status`) shows the runner's cluster address while it waits.
3. In a terminal on their hosted Paseo host, the owner runs `buzz-claude-signin connect <address>`, enters the token, and completes Claude's own sign-in there. The OAuth URL and code pass only between the owner's terminal and the `claude` process. They never pass through Buzz messages, Ghost Kitchen Setup, or the manager.
4. The next **Check sign-in** reads the result, marks the account `ready` or needs sign-in, and removes the runner. **Cancel** (`signin_cancel`) removes it without changing the account. An unused runner ends after 15 minutes.

Setup always offers **Check sign-in** and **Cancel** for a Claude account that is not ready, and treats `work_account_signin_running` as an open sign-in, so a sign-in survives a Setup reload or the runner's deadline. A runner that ends without a completed status check, because it was abandoned until its deadline, cancelled, or refused every token, changes nothing: a ready account stays ready. The sign-in runner takes a session slot under the namespace quota. When every slot is in use, sign-in fails with `work_account_signin_quota`. Its scratch storage is limited to 256Mi.

The terminal stream between the daemon and the sign-in runner is plain TCP inside the cluster. It carries the OAuth URL and code, and PKCE binds that code to the runner's `claude` process. This is acceptable for staging; a node-level observer could read the stream.

NetworkPolicy lets only the owner's own Paseo daemon reach the runner's port. A second rule (the infrastructure configuration `claude_signin`) lets only the Sandbox manager reach the browser control port, 7682. This is the daemon's one route to a Pod in its developer namespace (VISION principle 8). The runner is not a Sandbox, so principle 3 still holds: no Sandbox has a terminal.

#### Owner-only

A Claude account serves only its subscriber's own requests, until a runner proves credential isolation.

**Credential isolation gate.** A tool the agent runs can read the provider login today: tools run as the same user (UID 10001), the credentials reach MCP environments through `BUZZ_ACP_MCP_FORWARD_ENV`, and the Claude account volume is readable. The runner capability `credential_isolation` (`routing::Policy`, reported by the manager's start profile) says tools cannot read the login. It is `false` everywhere, and nothing sets it. While it is `false`, a shared requester never reaches the owner's Claude or Codex entries. When a runner proves it (tools as a separate user in a separate process and mount namespace, or a credential broker; see [Paseo shared workspaces](../voltage/paseo-shared-workspaces.md#8-teammates-steer-shared-agents-on-the-owners-accounts)), an authorized member may use the owner's own Claude and Codex entries. Gemini stays owner-only whatever the runner reports. A requester field never selects an account, and the quota stays the owner's.

| Request | Claude entries |
| --- | --- |
| The owner's mention or `start` | Used |
| The owner's live delegated gateway | Used |
| The owner's own scheduled workflow | Used |
| An agent-signed thread deploy by the owner's agent | Used |
| A shared task whose verified human is the owner | Used |
| A shared requester, or another user's request | Without `credential_isolation`: Claude, Codex, and Gemini entries are skipped. A later entry may serve it. Otherwise the launch fails with `work_account_owner_only`. With it: Claude and Codex entries serve it from the owner's own list, and Gemini entries are still skipped. |

Agent-signed thread deploys by the owner's own agents count as the owner's requests. An owner's agent acts for its owner, and a work runner admits only the owner's turns, so its agent's deploys are the owner's.

Without `credential_isolation`, a shared requester's launch in a thread pinned to a Claude or Codex account fails with `work_account_owner_only`, and so does any launch in a thread pinned to Gemini. A shared turn in such a thread is refused before its budget is spent, and a work runner has no sharing manager. With it, a shared turn joins the pin and goes through `admit_shared` like any shared turn: membership with a posting role, the grant, and revocation are checked at admission and before a queued turn starts, and the shared-task budget is charged. The work runner keeps its sharing manager only then. The manager checks the pin only when the Claude route is configured. A failed pin read returns the retryable `shared_task_retry`.

Known gap: an agent-signed deploy from a thread that another user started on a non-Claude entry counts as the owner's agent. Closing it needs a thread-origin record.

#### Revoke

Revoking a Claude account deletes its volume, which destroys the login. It also ends every work runner's Sandbox and Pod and every sign-in Pod with the account's label, including a Sandbox whose Pod the controller has not created yet. Each is deleted by its own UID ([Revocation and new generations](#revocation-and-new-generations)). A work runner's uncheckpointed work ends with the revoke. A failed cleanup is reported. While the volume or a labelled session of a revoked account exists, the account list marks it `cleanup_pending` and Setup offers **Finish revoking**, which repeats the cleanup. Launches pinned to the account fail with `work_account_revoked`.

#### Usage limit continuation

A runner launch sets `BUZZ_ACP_ACCOUNT_CONTINUATION`. When its turn fails with `usage_limit` or `out_of_credits`, `buzz-acp` posts no notice. It writes a stop record to its termination message, with or without the checkpoint receipt: `{"version":1,"checkpoint":"…","account_limit":{"limit":"usage_limit","resets_at":<unix>|null,"floor":<unix>}}`. `resets_at` is the provider's reset text read as UTC ("3pm", "7:30pm (UTC)", "Dec 14, 3pm (UTC)"); any other zone or shape is `null`. `floor` is the oldest event of the failed batch. `account_on_hold` keeps the harness's own notice and does not continue.

The manager looks for stopped runner Pods every 15 seconds and, for each:

1. Marks the account exhausted for every worker of the owner, until `resets_at`, capped at 8 days, or for 15 minutes without one. The same write records the Pod's UID, so one stop continues at most once. The marks live in the manager-owned Secret `buzz-work-marks-<hash>` in the owner's namespace. An unreadable marks Secret fails the launch with `work_account_store_failed`.
2. Resolves the thread again. Its pinned account is marked, so the manager checks that the next eligible entry can start the saved provider command before moving the pin with reason `usage_limit`. If the entry cannot start that command, the pin stays on the previous account. The same move happens when the owner mentions a thread whose pinned subscription is marked.
3. Posts one notice in the thread as the agent, for example: "Claude (Voltage A) is at its usage limit until 15:40 UTC. Continuing on Claude (Voltage B)."
4. Waits until the stopped session itself has ended, then recovers it on the new account from its checkpoint, or fresh when it has none. The replay starts at `floor`, so the new session replays the failed request, and its prompt is rebuilt from the thread's events on the relay, the notice included. `floor` is bounded to the last 24 hours, and the launch sets `BUZZ_ACP_REPLAY_FLOOR_MAX_AGE` to that same 24 hours, because the harness measures its window from its own start, which can come minutes after the continuation began. The previous account's Claude Code session files stay on its volume.

Recovery requires the same registration revision and selected account. Clearing or changing the list while recovery waits stops automatic continuation. The same applies if the pin changes. The recovery is bound to the stopped session: the Sandbox whose initial Pod is the stopped runner Pod, and no session that ended after it. If the owner's next mention restarts the thread first, the continuation ends without a launch and without a second notice, and it never recovers that later session after it ends.

If no entry is eligible, the notice shows the earliest reset ("Every work account in this worker's list is at its usage limit. The earliest reset is Dec 14 03:00 UTC.") and nothing launches. A new mention then fails with `work_accounts_exhausted` and the same reset. A revoked, on-hold, or not-enrolled next entry stops the continuation with its reason.

The stop record comes from the runner, so it is not trusted beyond the owner's own accounts: it can mark only the account of the runner that wrote it, for at most 8 days. This phase does not confirm the limit with a usage report.

Known gap: if the manager restarts after the mark and before the recovery, the thread stays pinned to the new account and continues on the owner's next mention.

#### Configuration

Routing needs no flag. Work account routing is on unless the configuration sets `"work_account_routing": false`, and the Claude route is on when `claude_runner` is present unless it sets `"claude_subscription_routing": false`. Both keys are emergency kill switches for an operator, not settings for an owner. An explicit `"claude_subscription_routing": true` still requires `claude_runner` and work account routing.

```json
{
  "claude_runner": {"service_account": "claude-runner", "signin_service_account": "claude-signin",
    "storage_class": "claude-account", "storage_size": "1Gi"},
  "developers": {"<id>": {"routed_profile_secret_arn": "arn:aws:secretsmanager:...:secret:voltage/staging/agents/<id>/routed-profile-xxxxxx"}}
}
```

The Claude route needs `work_account_routing`, a complete `claude_runner`, and the owner's `routed_profile_secret_arn`; otherwise a Claude launch fails with `work_account_claude_disabled`. Before each runner launch, the manager writes the routed profile from the developer profile with an empty `models` block and no `codex_login`, only when it differs. A missing developer profile fails the launch with `work_account_not_enrolled`.

#### Deferred

These follow in later pull requests:

- Usage reports for Claude accounts, so selection can skip an account before its limit (phase 3).
- More than one concurrent thread per account, and a Lease for two launches of different threads at the same moment. Until then, two first launches at the same moment can pin the same account; the second gets `work_account_busy` and keeps its pin.
- Marking an account as needing sign-in when a work runner finds its login expired. Today that session fails at startup.
- `claude auth logout` before a revoke deletes the volume.
- A thread-origin record, so an agent-signed deploy from a thread another user started is not counted as the owner's.

### Rollout

Build in separate pull requests:

1. This design, the account store, worker lists, manager resolution, and Ghost Kitchen Setup editors, behind the disabled `work_account_routing` flag.
2. [Codex enrollment and delivery](#codex-subscription), the routed `profile.py` launch and the existing runner IAM permissions.
3. Usage-aware selection, pool selectors and tiers, `fallback: pool`, `review_independence`, and usage-limit continuation. Delivered: continuation, pool selectors and tiers, `fallback: pool`, and cross-provider automatic routing. Not yet: usage reports before selection, and `review_independence`.
4. The hosted Claude Code runner, behind `claude_subscription_routing`. Codex reuses its routed profile and service account.

Review routing defaults with the operator before enabling account selection.
Check that the manager accepts the new configuration before rolling out workers.

## Usage-aware selection

See the [offline reserve replay](../perf/ACCOUNT_RESERVE.md) for the hosted Codex baseline and synthetic burst results.

A worker continues when one subscription reaches its usage limit. The manager selects the account for each thread from the worker's ordered list. The owner does not tell the worker to change provider.

### Account list

- Allow 1 to 8 entries. Each entry is an account ID with its provider and an optional model, or a selector over the owner's [pool](#pool). A list with one entry keeps the single-account behavior.
- Permit only `ready` accounts of the owner. Any org, or none, is permitted.
- A selector picks from the pool by tier: it spreads across the matching accounts of the first tier with headroom, and moves to the next tier only when every matching account of the tier is exhausted.
- After the last entry, `fallback: pool` selects from the whole pool in the same way. `fallback: none` refuses the launch.
- For a delegated review, `review_independence` first removes the delegating author's provider from each entry and the fallback. With `soft`, if nothing is left with headroom, selection runs again without the restriction and posts one notice. With `strict`, it refuses the launch.
- Permit more than one account for each provider. Permit a mix of Codex and Claude Code accounts.
- Never add the developer's default model profile or API billing to a list, explicitly or automatically. An [automatic list](#automatic-routing) holds only the owner's own ready subscriptions.

### Usage signal

The account's usage source reports usage windows before a model request. Each window has `usedPct`, `remainingPct`, `resetsAt`, and `runsOutAt`. Any of these fields can be null. Codex also reports a credit balance separately from its windows. [Paseo usage report types](https://github.com/voltagecloud/paseo/blob/95f2c7d/packages/plugin/src/server/usage.ts)

- Claude Code: the native sign-in writes the credentials file under the runner's `CLAUDE_CONFIG_DIR`. The usage source runs on the isolated runner and reads that file there. The developer's Paseo daemon never reads runner credentials.
- Codex: the manager reads usage with the stored workspace token. It sends no token to a Sandbox for this check.
- Cache each report for 5 minutes. Refresh the report before selection when a cached `remainingPct` is within 5 percentage points of the threshold.

### Headroom

An account has headroom when all of these are true:

- Each window with a `remainingPct` value has more than 10 percent remaining.
- Each window with a `runsOutAt` value runs out more than 30 minutes from now.

A null field does not count against headroom. The Codex credit balance does not decide headroom, because a workspace that does not buy credits also reports a balance of 0. The balance only clears an out-of-credits mark ([Account limit errors](#account-limit-errors)). An unavailable report does not stop selection. The provider limit error is the backstop.

### Selection before a launch

The manager selects an account before it starts a new thread. It does the same before it resumes a thread whose pinned account is marked exhausted, so the resumed session does not fail at once.

```mermaid
flowchart TD
    Start[New thread, or resume on an exhausted account] --> Next{Next entry in the list?}
    Next -->|No entry is left| Reject[Reject before a model request. Show the earliest reset.]
    Next -->|Entry| Route{Route valid?}
    Route -->|Revoked, on hold, not enrolled, or provider mismatch| Fail[Fail the launch with the reason]
    Route -->|Valid| Mark{Marked exhausted?}
    Mark -->|Yes| Next
    Mark -->|No| Usage{Usage report}
    Usage -->|Unavailable or error| Pin[Pin the account to the thread]
    Usage -->|Headroom| Pin
    Usage -->|No headroom| Next
```

Only quota moves selection to the next entry. A revoked, on-hold, or not enrolled account, or a provider mismatch, fails the launch. This keeps the credential checks of the [hosted account contract](#hosted-account-contract). Concurrent launches can pin the same account. The usage check of the next launch sees the combined use.

### Account limit errors

`buzz-acp` classifies provider errors and stops the session. It writes `harness_stopped` with `reason: "account_limit"` and a `limit` value. The manager acts on that stop record and must not treat the exit as an ordinary completed session. The `limit` value decides the effect:

| `limit` | Provider errors | Effect | Mark ends |
| --- | --- | --- | --- |
| `usage_limit` | Codex `usageLimitExceeded`. A Claude or Codex error with the text "You've hit your … limit". Claude subscription caps arrive as `rate_limit` with this text. | Selection moves to the next entry. | At the `resetsAt` of the window without headroom. If no reset time is known, when a fresh usage report shows headroom. |
| `out_of_credits` | Codex "Your workspace is out of credits. Add credits to continue.", in `data.message` with or without `codexErrorInfo`, or after the `Internal error: ` prefix. Claude `billing_error`, and its spend-cap and extra-usage texts. | Selection moves to the next entry. | When a fresh usage report shows headroom and, for Codex, a credit balance above 0. Today: the 15-minute default mark. |
| `account_on_hold` | Claude `account_on_hold` | No mark. The route fails like a revoked account until the owner reconnects it. Selection does not move. | Not applicable. |

Other errors are transient, including a Claude `rate_limit` without the limit text and overloads. `buzz-acp` retries them in the same session. If a cap is retried this way, the usage check of the next selection skips the account.

During selection, the manager re-fetches the usage report of a marked account without a known reset time at most once every 5 minutes. A report that meets the "Mark ends" condition clears the mark. A Claude `billing_error` can show headroom while the account still cannot bill. Each retry then costs at most one failed session every 5 minutes.

A stop record from a Sandbox is not trusted alone. Before the manager marks the account for all of the owner's workers, it confirms the limit with a fresh usage report. A window without headroom confirms `usage_limit`. A window without headroom or a Codex credit balance of 0 confirms `out_of_credits`. If the report does not confirm the limit, the mark lasts at most 15 minutes.

### Usage limit during a thread

For how this differs from a mention recovery, with a diagram, see [recovery and worker delegation](recovery-and-worker-delegation.md#usage-limit-continuation).

A session cannot move between accounts or providers. When a session stops with `limit: "usage_limit"` or `limit: "out_of_credits"`, the manager does these steps. A stop with `limit: "account_on_hold"` fails the thread with the reason and does not continue.

1. Mark the account exhausted as described above. The mark applies to all of the owner's workers.
2. Select the next account with the rules above.
3. Start a continuation session in the same thread. The stopped session cannot write a summary, so the manager builds the handoff prompt from the thread's events on the relay: thread summary, open task, workspace, and branch.
4. Change the thread's pinned account to the new account. Record the change for the owner. Recovery then uses the new account.
5. Post one notice in the thread. Example: "Claude (Voltage A) is at its usage limit until 15:40. Continuing on Codex (Voltage)."

If no account is eligible, post the notice with the earliest known reset time. Do not start a session that fails immediately.

## Subscription sign-in for many consumers

Status: implemented in #102, #103, and #104 (on top of cross-provider routing #93 and the availability cache #99). Replaces the pasted [subscription token](#subscription-token), the stored Codex `at-` token (`codex_worker`), CLI-only Gemini enrollment, and the one-Pod lock of the [legacy volume-backed runner](#legacy-volume-backed-runner); legacy cleanup (Phase 4) follows after staging accounts renew.

### Guiding principles and requirements

1. **One sign-in, every consumer.** The owner signs in once per subscription in Ghost Kitchen Setup on the hosted daemon, through the provider's own sign-in page — zero CLI commands, zero pasted tokens, and zero per-consumer toggles. Every `ready` account across **Claude**, **Codex**, and **Gemini** is immediately available to:
   - every remote Buzz agent persona, through cross-provider routing (#93) and the availability cache (#99), across unlimited concurrent Sandbox Pods;
   - the owner's hosted Paseo personal assistant (`paseo-daemon-<dev>` in `buzz-paseo`), listed automatically in its provider picker.
2. **Zero new infrastructure (KISS).**
   - **Zero DynamoDB:** Codex single-use refresh tokens are serialized with native Kubernetes Secret `resourceVersion` CAS (`buzz-codex-broker-<key>` in etcd).
   - **Zero PVCs:** No new subscription or sign-in allocates an EBS volume or takes a single-Pod `runner_busy` lock.
   - **Zero Terraform changes:** All three providers reuse the existing volume-less `claude-signin` Pod identity and NetworkPolicy (control port `7682`, all 5 admission CEL rules already admit it), and Codex refreshes reuse the existing `codex-refresh:8443` TLS Service and NetworkPolicy.
   - **One sign-in runner:** `claude-signin.py` (staying at `/usr/local/bin/buzz-claude-signin`) is parameterized by `BUZZ_SIGNIN_PROVIDER` (`claude` | `codex` | `gemini`) instead of running separate runner stacks.
   - **Reuse proven runtimes:** Agent Pods reuse `profile.py`'s existing `configure_codex_login`, `configure_gemini`, and token-shared Claude paths. Hosted Paseo reuses `shared-login.mjs`'s broker bootstrap and `work-account-launch.mjs`.
3. **Model and effort policy.** The router sets `BUZZ_ACP_MODEL` and `BUZZ_ACP_EFFORT_LEVEL` for each launch from an owner policy and the persona's level.

| Provider | Sign-in (one runner, zero PVCs) | Storage (K8s Secrets only) | Agent Pods (`profile.py`) | Paseo assistant (`work-account-launch.mjs`) | Usage / cache |
| --- | --- | --- | --- | --- | --- |
| **Claude** | `claude setup-token` → authorize URL + 1 code | `token` + `token_expires_at` (1 yr) in account store | `BUZZ_ROUTED_CLAUDE_TOKEN` → `CLAUDE_CODE_OAUTH_TOKEN` | `CLAUDE_CODE_OAUTH_TOKEN` | Agent stop records |
| **Codex** | `codex login --device-auth` → device URL + short code (zero paste) | `buzz-codex-broker-<key>` K8s Secret (`resourceVersion` CAS) | `BUZZ_ROUTED_CODEX_GRANT` → existing `configure_codex_login` | Existing `shared-login.mjs` `bootstrap()` + temp `CODEX_HOME` | Broker `wham/usage` + stop records |
| **Gemini** | `agy login --no-browser` → Google OAuth URL + 1 code (`@voltage.cloud`) | `gemini_login` in account store | `BUZZ_ROUTED_GEMINI_LOGIN` → existing `configure_gemini` | Private temp `HOME` + `agy` (`extends: "acp"`, `auto_accept: false`, `clientCapabilities` disabled) | Agent stop records |

```mermaid
flowchart LR
    Setup["Ghost Kitchen Setup\nAdd: Claude · ChatGPT · Gemini"] -->|Gateway-signed| Mgr["buzz-sandbox-manager"]
    Mgr -->|1 shared volume-less Pod\nport 7682| Runner["Unified Sign-In Runner\nclaude setup-token\ncodex login --device-auth\nagy login --no-browser"]
    Runner -->|"POST /result (once, in-memory)"| Mgr

    Mgr -->|"K8s Secret (etcd CAS)\nZero DynamoDB"| Store[("buzz-work-accounts-&lt;hash&gt;\n+ buzz-codex-broker-&lt;key&gt;")]

    Store --> Router["Cross-Provider Router (#93)\n+ Availability Cache (#99)\n+ Model/Effort Policy"]
    Store -->|"BUZZ_PASEO_WORK_ACCOUNTS v2\n(auto for all Ready accounts)"| Paseo["Hosted Paseo Assistant\nwork-account-launch.mjs\nClaude · ChatGPT · Gemini"]

    Router -->|"Unlimited concurrent Pods"| Pods["Agent Sandbox Pods\nprofile.py\n(existing CLAUDE / CODEX / GEMINI paths)"]
    Pods <-->|"Codex refresh\n(existing :8443 TLS)"| Mgr
    Paseo <-->|"Codex refresh\n(existing :8443 TLS)"| Mgr
```

### Unified volume-less sign-in runner

All three providers share one short-lived, volume-less sign-in Pod (`buzz-claude-signin` / `claude-signin.py`, selected by `BUZZ_SIGNIN_PROVIDER=claude|codex|gemini`). It runs the unmodified provider CLI in a scratch `tempdir`, holds the resulting credential in memory only (never in logs, files, or termination messages), and exposes a one-time manager-authenticated `POST /result` on control port `7682` (manager-only by NetworkPolicy). After returning the credential JSON once, it zeroizes memory and exits.

- `claude_signin.rs` and `work_accounts.rs` allow `provider` in `{claude, codex, gemini}` on browser/device sign-in start, status, code, and cancel, and add `claim_result` (`POST /result`).
- Allowed authorize URLs: Anthropic sign-in hosts for `claude`, `https://auth.openai.com/codex/device` plus `user_code` (`needs_code: false`) for `codex`, and `https://accounts.google.com/o/oauth2/...` for `gemini`.
- No PVC is created for volume-less sign-in. The runner keeps the existing `claude-signin` Pod labels, ServiceAccount, and NetworkPolicy, so no Terraform or admission-policy change is needed.

### Claude: setup token from one sign-in

Anthropic documents `claude setup-token` for "CI pipelines, scripts, or other environments where interactive browser login isn't available" ([Generate a long-lived token](https://code.claude.com/docs/en/authentication#generate-a-long-lived-token)). The command opens the same browser authorization flow as `/login` and prints a one-year OAuth token set as `CLAUDE_CODE_OAUTH_TOKEN`. It needs a Pro, Max, Ultra, Team, or Enterprise plan. Voltage builds no pass-through for Claude, because Claude Code's [legal and compliance](https://code.claude.com/docs/en/legal-and-compliance#authentication-and-credential-use) terms forbid intermediating Claude.ai credentials.

- **Sign-in.** The unified runner executes unmodified `claude setup-token` under a PTY, reports the authorize URL, accepts the one code from Setup, verifies the `sk-ant-oat01-` prefix in memory, and hands it once to the manager via `POST /result`. The manager writes `token` and `token_expires_at` (one year from sign-in) to the owner's account store and marks the account `ready`. `claude setup-token` applies `forceLoginMethod` only (not `forceLoginOrgUUID`); the org stays display information.
- **Consumers.** Sandbox Pods use the existing token-shared delivery ([Shared setup-token Claude workers](#shared-setup-token-claude-workers)): `BUZZ_ROUTED_CLAUDE_TOKEN` in the generation-bound launch Secret, `CLAUDE_CODE_OAUTH_TOKEN` on final `execvpe`, no PVC, and no `runner_busy` lock. Hosted Paseo receives the token in `BUZZ_PASEO_WORK_ACCOUNTS`. Every `ready` Claude account is included automatically.
- **Expiry and renewal.** Setup shows **Sign-in ends** from `token_expires_at` and offers **Renew** on ready Claude accounts (including legacy volume accounts). After `token_expires_at`, selection skips the account (`now >= token_expires_at`) and Setup shows **Needs sign-in**. On **Renew** of a legacy volume-backed Claude account, the manager deletes its old `claude-account-<key>` PVC once the new setup token is saved.
- **Usage.** Reported by agents only through `buzz-acp` stop records ([Account limit errors](#account-limit-errors)); the manager sends nothing to Anthropic with the token.
- **Credential isolation.** Tools in a Sandbox run as the same UID and can read the token, so Claude accounts stay owner-only.

### Codex: K8s-Secret-CAS refresh broker

ChatGPT refresh tokens are single-use: a reused token fails with `refresh_token_reused` (openai/codex `rust-v0.177.4`, `codex-rs/login/src/auth/manager.rs:1908-1910`), and Codex's refresh lock is in-process only. Rather than running a per-account long-lived proxy Pod with an EBS volume or introducing DynamoDB, `buzz-sandbox-manager` serializes refreshes in a small K8s-Secret-CAS broker (`codex_broker_k8s.rs`) reusing the existing `codex-refresh:8443` TLS Service and NetworkPolicy.

- **Sign-in.** The unified runner runs unmodified `codex login --device-auth` in a scratch `CODEX_HOME`, reports `https://auth.openai.com/codex/device` and the short `user_code` (`needs_code: false`, zero paste), validates `auth.json` (`auth_mode == "chatgpt"` and matching `account_id`), and hands it once to the manager via `POST /result`. A workspace admin must enable device-code login (beta) on the ChatGPT workspace.
- **K8s-Secret-CAS storage (zero DynamoDB).** For each ready Codex work account, the manager stores broker state in a manager-only Kubernetes Secret `buzz-codex-broker-<key>` in the owner's developer namespace. A per-account in-process `Mutex` plus native etcd `resourceVersion` CAS transitions the Secret `Ready` → `Refreshing` → `POST https://auth.openai.com/oauth/token` (client ID `app_EMoamEEZ73f0CkXaXp7hrann`) → `Ready` with an incremented `token_version`. `codex_login/server.rs` dispatches `wa_*` refresh grants on the existing `POST /oauth/token` endpoint on port `8443` and starts without requiring `BUZZ_CODEX_JOURNAL_TABLE`. `Revoke` deletes `buzz-codex-broker-<key>` and invalidates active grants.
- **Consumers.**
  - **Agent Sandbox Pods:** `routing.rs` delivers `BUZZ_ROUTED_CODEX_GRANT` (`{url, ca_certificate, refresh_token}`) in the generation-bound launch Secret. `profile.py` pops it before any bootstrap helper and calls the existing `configure_codex_login(grant, env)`. Unlimited concurrent Pods share one ChatGPT account with zero PVCs.
  - **Hosted Paseo assistant:** The manager includes Codex entries in `BUZZ_PASEO_WORK_ACCOUNTS` (`version: 2`) with the broker grant. `work-account-launch.mjs` calls the extracted `shared-login.mjs` `bootstrap()` helper into a private temp `CODEX_HOME`, reusing the existing `:8443` refresh path.
- **Usage.** Implements the availability cache's pluggable `usage::Source` (#99), calling `GET https://chatgpt.com/backend-api/wham/usage` with the broker's fresh access token to report `rate_limit` windows and `credits`, combined with agent stop records.
- **Credential isolation.** Consumers receive a broker grant and fresh access token inside their session environment (same UID as tools), so Codex work accounts stay owner-only while `credential_isolation` is `false`.

### Gemini: browser sign-in and approval-gated Paseo assistant

Hosted Gemini moves from CLI-only enrollment to the same one-click Setup flow and gains hosted Paseo assistant support alongside routed agent Pods:

- **Sign-in.** The unified runner runs unmodified `agy login --no-browser` under a PTY in a scratch `HOME`, reports the Google OAuth authorize URL (`https://accounts.google.com/o/oauth2/...`), accepts the one code from Setup, verifies `agy login --status` belongs to `@voltage.cloud`, reads `antigravity-oauth-token` in memory, and hands it once to the manager via `POST /result`. The manager saves `gemini_login` in the owner's account store and marks the account `ready`.
- **Consumers.**
  - **Agent Sandbox Pods:** Reuses the existing `BUZZ_ROUTED_GEMINI_LOGIN` delivery and `profile.py`'s `configure_gemini`.
  - **Hosted Paseo assistant:** Delivered automatically in `BUZZ_PASEO_WORK_ACCOUNTS` (`version: 2`). `work-account-launch.mjs` stages a private `0700` temp `HOME` (`/tmp/paseo-gemini/session-*`), verifies `@voltage.cloud`, scrubs API keys, and cleans up on exit or revoke.
  - **Approval safety gate:** Base `antigravity` stays `{enabled: false}` in `paseo-daemon/entrypoint.sh`. `wa-*` Gemini work accounts run via `geminiAssistant(policy)` (`extends: "acp"`, `auto_accept: false`, `clientCapabilities: {terminal: false, fs: {readTextFile: false, writeTextFile: false}}`, `DISABLED_PASEO_TOOLS`), with `entrypoint.sh` deny rules covering `//tmp/paseo-gemini/**` and `~/.gemini/**`.
- **Usage.** Reported by agents through stop records, as today.
- **Credential isolation.** Gemini remains owner-only.

### Rolling upgrade for `BUZZ_PASEO_WORK_ACCOUNTS`

The manager auto-includes every `ready` account across Claude, Codex, and Gemini in `BUZZ_PASEO_WORK_ACCOUNTS`. While an owner has only Claude accounts, the manager writes `version: 1` so older daemons stay compatible. Once Codex or Gemini accounts are present, it writes `version: 2`. Deploy `paseo-daemon` (which reads both `version: 1` and `version: 2`) before `buzz-sandbox-manager` starts writing `version: 2` entries; an older daemon fails closed on `version: 2`.

### Model and effort policy

A persona declares an optional `level`. The owner's policy maps each provider (`claude`, `codex`, `gemini`) and level (`standard`, `deep`) to a model and effort. The router applies it at each launch.

```json
{
  "model_policy": {
    "version": 1,
    "default_level": "standard",
    "levels": {
      "standard": {
        "claude": {"model": "claude-sonnet-4-6", "effort": "medium"},
        "codex":  {"model": "gpt-5.4",           "effort": "medium"},
        "gemini": {"model": "gemini-2.5-pro",    "effort": "medium"}
      },
      "deep": {
        "claude": {"model": "claude-opus-4-6",   "effort": "high"},
        "codex":  {"model": "gpt-5.4",           "effort": "high"},
        "gemini": {"model": "gemini-2.5-pro",    "effort": "high"}
      }
    }
  }
}
```

- Stored as one field of the owner's account store, written with the store revision. The hosted gateway may set it (`set_model_policy`).
- A persona's registration body gets an optional `"level"` (`set_level`). Without it, the persona uses `default_level` (`standard`).
- Resolution, first match wins: the list entry's or selector's `model` and `effort`; the owner's policy for the selected provider and the persona's level; the provider default. A model of one provider never reaches another, as in #93.
- The manager sets `BUZZ_ACP_MODEL` and `BUZZ_ACP_EFFORT_LEVEL`. `buzz-acp` applies the effort through the adapter's `thought_level` config option (`extract_thought_level_config_id` in `crates/buzz-acp/src/acp.rs`): `effort` on `claude-agent-acp` and `reasoning_effort` on `codex-acp`. An effort that the adapter does not offer is skipped and logged.
- Allowed values and pinned image runtimes: Claude Code `2.1.357` (`low`, `medium`, `high`, `xhigh`, `max`), Codex `0.177.4` with `@agentclientprotocol/codex-acp` `2.1.1` (`low`, `medium`, `high`, `xhigh`, `max`, `ultra`, `persistent`), and Antigravity CLI `agy` `1.6.5` (`low`, `medium`, `high`, `xhigh`).

### Ghost Kitchen Setup on the hosted daemon

The owner signing key stays on the personal host. The hosted daemon signs only with its delegated gateway key.

**1. Credentials and identity**

| Row | Shows | Action on the hosted daemon |
| --- | --- | --- |
| GitHub token | Set or not set (presence status) | Replace, Clear |
| Via token (1Password service account) | Set or not set (presence status) | Replace, Clear |
| Owner identity | Owner public key, whether this daemon is delegated, what is missing | None. Shows personal-host pairing guidance and **Check again** |

- The fields are write-only. No reply carries a value.
- A gateway-allowed manager action, `set_credentials {github_read_token?, via_profile?, op_token?}`, updates **daemon-only credentials**. It travels encrypted to the manager, like enrollment. The manager checks that a GitHub token belongs to the enrolled GitHub login before saving it, so a stolen gateway key cannot swap in another identity. The worker profile (including worker GitHub/Via credentials, model keys, signer, owner, and relay) stays owner-signed.

**2. Accounts**

- One list across all three providers (**Claude**, **ChatGPT**, **Gemini**). Each row shows the provider, the name, the plan or org, and live status from the availability cache: **Ready**, **Exhausted until 15:40 UTC**, **Needs sign-in**, or **Signing in**. Claude and Gemini rows note usage as "reported by agents".
- **Add account**: pick Claude, ChatGPT, or Gemini. Claude and Gemini open the authorize link and one code field; ChatGPT shows the device link and short code and needs nothing pasted. Zero token fields and zero **Use in Paseo** toggles.
- **Renew** (ready Claude accounts, including legacy volume sign-ins), **Reconnect** (Codex and Gemini), **Rename**.
- **Discard** for an account that never became `ready` (gateway-allowed). It holds no login and cleans up abandoned pending rows.
- **Revoke** a ready account only on the personal host. The hosted row says so.

**3. Routing, defaults, and personas**

- **Pool order**: ordered tiers of accounts across providers. `pool` is gateway-allowed, matching `assign`.
- **Defaults**: one row for each provider and level (`standard`, `deep`), with model and effort (`set_model_policy`). On the hosted daemon, Setup lists Codex and Claude Code models from `paseo provider models <provider> --json` (cached 5 minutes) and offers them in a dropdown with each model's efforts. A saved model that the provider does not list stays selectable and is marked "not offered". Gemini, personal hosts, and failed listings use a free-text model field.
- **Agent accounts & personas**: hosted Setup renders **Agent accounts** (`HostedAgentAccounts`, with per-persona `level` via `set_level`, **Automatic** vs pinned account/provider, and last-used account) alongside pool and model defaults.

**4. Workspaces and channel membership**

- **New workspace** creates the channel and supports inviting teammates (subject to each teammate's channel-add policy).
- Hosted Setup currently renders **Workspaces** and **People in channels** (`ChannelMembers`) for regular member management. The gateway may create channels and add or remove regular members; it cannot add itself to a private channel, assign the guest role, approve a workspace request (kind 40719), or share an agent (kind 30180). Those show as "Finish on your personal host".

**Moves and removals**

| Surface | Status | Reason |
| --- | --- | --- |
| Token fields, **Use in Paseo**, **Use for workers**, Gemini `Copy enroll command` | Removed from Setup UI (#104) | One sign-in delivers to every consumer. |
| **Copy profiles for Ghost Kitchen** | Removed from hosted daemon (#104) | Import runs on the personal host. Routing and model policy replace per-profile models. |
| Registered-agent model and effort | Folded into `model_policy` + persona `level` (#103, #104) | Instructions stay on the personal host (owner-signed). |
| **Work accounts** tab on the hosted daemon | Removed in Phase 4 cleanup | Hosted accounts serve both workers and the Paseo assistant automatically. |
| Workspace requests inbox, invited workspaces (`join-private`) | Keep on the personal host; hosted daemon shows pending status | Approval and private join need the owner key. |
| Pairing, gateway grant renewal | Keep on the personal host | Create and renew the 90-day delegation. |
| Starter-team deploy, agent sharing, channel settings | Keep on the personal host | Owner-signed. |

Owner-signed actions that stay on the personal host: enrollment, worker profile credentials, gateway grant and renewal, account revoke, workspace approval, private-channel join, agent sharing, guest roles, starter-team deploy, and agent instructions.

### Implementation phases

| # | Work | Status |
| --- | --- | --- |
| 1 | **Unified sign-in runner, store & K8s-CAS Codex broker:** extend `claude-signin.py` (`claude` \| `codex` \| `gemini`) + `POST /result`; update `claude_signin.rs` & `work_accounts.rs` (`token_expires_at`, `Renew`, `Discard`, skip PVC, delete legacy Claude PVC on Renew); add `codex_broker_k8s.rs` (`buzz-codex-broker-<key>` etcd CAS, zero DynamoDB), wire `wa_*` grants in `codex_login/server.rs`, and wire `wham/usage` into the availability cache (#99). | Shipped (#102) |
| 2 | **Agent routing, model/effort policy & Paseo assistant layer:** deliver `BUZZ_ROUTED_CODEX_GRANT` via `profile.py`'s existing `configure_codex_login`; add `model_policy` and persona `level`; skip expired Claude tokens; auto-include all 3 providers in `BUZZ_PASEO_WORK_ACCOUNTS` v2; reuse `shared-login.mjs` `bootstrap()` for Codex in `work-account-launch.mjs`; add Gemini temp-`HOME` launch and approval-gated `geminiAssistant` (`extends: "acp"`) in `assistant-providers.mjs`. | Shipped (#103) |
| 3 | **Hosted Setup UI:** daemon-only `set_credentials`, unified Claude/ChatGPT/Gemini sign-in with `Renew`/`Reconnect`/`Discard` (no token paste fields), gateway `pool` + `set_model_policy` + `set_level` editors, and hosted Setup cleanup. | Shipped (#104) |
| 4 | **Legacy cleanup (after staging accounts renew):** remove `runner_busy`, `busy_accounts`, `held_key`, legacy Claude PVCs, `enable_codex` / `codex_worker`, the hosted Work accounts tab, and document removal of the legacy DynamoDB table. | Pending staging renewals |

Rollout order: deploy `paseo-daemon` (reading v1 and v2) before `buzz-sandbox-manager` writes `BUZZ_PASEO_WORK_ACCOUNTS` v2. Zero Terraform apply is required.

### Open risks

- **Codex single-use refresh token serialization:** a second refresher outside the K8s-Secret-CAS broker would invalidate the login (`refresh_token_reused`). All refreshes for a work account go through `buzz-codex-broker-<key>` CAS and `codex-refresh:8443`.
- **Gemini (`agy`) approval enforcement in hosted Paseo:** `wa-*` Gemini providers run under `extends: "acp"` with `auto_accept: false` and `clientCapabilities` disabled while base `antigravity` stays disabled; re-verify permission prompts on any `agy` upgrade.
- **Claude and Gemini usage visibility:** usage is known only after an agent hits a limit, so the first session on an exhausted account fails once and continues on the next account.
- **Credential isolation:** Sandbox Pods receive credentials readable by tools running as the same UID, so Claude, Codex, and Gemini work accounts stay owner-only until `credential_isolation` is implemented.
- **Shared concurrency:** one sign-in now carries many concurrent sessions, so each subscription reaches its provider usage windows sooner; cross-provider routing and continuation absorb exhaustion.

## Acceptance checks

Each phase adds tests for the rows it delivers. Phase 1 covers the rows that need no credential delivery with unit and fake-cluster tests. Live checks need operator approval, and Codex sessions stay paused until he resumes them.

| # | Check | Expected result | Phase |
| --- | --- | --- | --- |
| 1 | Give two workers two accounts of each provider and run them in parallel. | Each thread pins its own account. Each provider reports the expected work identity on the first run and on resume. | 2, 4 |
| 2 | Start the same routed worker by owner mention, `start`, delegated gateway, scheduled workflow, shared requester, recovery, and agent-signed thread deploy. | Every path uses the same resolution and the same pin. No requester field selects an account. | 1 |
| 3 | Route to an unknown, pending, revoked, on-hold, cross-owner, and wrong-provider account. Route to ready accounts with a personal login, an unlisted org, and no org. | The first group fails with a sanitized reason before any model request. The ready accounts route, whatever their org. No path uses the developer's default profile or API billing. | 1 |
| 4 | Give a worker two accounts. Report the first account above 90 percent used, or running out within 30 minutes. | A new thread pins the second account. A null or unavailable report keeps the account eligible. | 3 |
| 5 | Return a usage-limit error during a thread, for each provider. | One continuation session, one thread notice, an updated pin, an owner record, and recovery on the new account. | 3 |
| 6 | Mark every account exhausted. | The launch fails before a model request and shows the earliest reset. | 1 (selection), 3 (marks) |
| 7 | Revoke the first account in a list. | The launch fails. It does not continue to the second account. | 1 |
| 8 | Send an `account_limit` stop record while a fresh usage report shows headroom. | The mark expires after at most 15 minutes. | 3 |
| 9 | Start two launches of one thread at once, and change the list or revoke an account during a launch. | One pin wins before any launch Secret exists. An interrupted launch leaves no reusable grant and does not change the stored list. | 1 (pin), 2 (Secret) |
| 10 | Inspect a routed Sandbox: launch Secret, environment, checkpoint, and AWS access. | It holds only its own `CODEX_ACCESS_TOKEN`. Its role is denied the legacy profile and the manager store. | 2 |
| 11 | Reconnect a Claude account and restart its runner. | One refresh authority. The runner checks for a subscription login before ready. Threads keep their pin. | 4 |
| 17 | Start a Claude-routed worker as the owner, the owner's gateway, the owner's scheduled workflow, the owner's agent, and a shared requester. Revoke the account. Start a second thread while the first runs. | The owner's requests run on the account's runner. Without `credential_isolation` the shared requester skips Claude, Codex, and Gemini entries or fails with `work_account_owner_only`; with it, Claude and Codex entries serve it and Gemini is still skipped. A revoked account launches nothing. The second thread gets `work_account_busy`. | 4 |
| 18 | Inspect a Claude runner and its storage. | Only the runner mounts the account volume. No launch Secret, checkpoint, quarantine, log, or manager response holds the Claude credential. Other Pods cannot mount or reach it. | 4 |
| 12 | Run mixed versions: an older manager with a routed registration, a newer manager with legacy workers, and older Ghost Kitchen Setup with a newer manager. | The older manager does not list, start, or save routed (`v2`-labelled) workers. Legacy `version: 1` workers launch unchanged. Older clients keep working. | 1 |
| 13 | Stop a session with `limit: "account_on_hold"`. | The thread fails with the reason and does not continue. A new thread of the same worker fails the same way. | 3 |
| 14 | Exhaust a Codex workspace's credits. Give a second workspace that buys no credits a balance of 0 and window headroom. | The first is skipped until a report shows credits. The second is selected. | 3 |
| 15 | Assign a selector entry, a pool, and each `fallback` and `review_independence` value. Send an assign without `policy`. Assign a policy with an empty list, an unknown fallback, or a pool with a duplicate or revoked account. | Valid values are stored and read back. An assign without `policy` keeps the stored one. Invalid input is refused. A launch that reaches a selector selects from the pool; one that matches no ready pool account fails with `work_accounts_pool_unavailable`. | 1 (schema), 3 (selection) |
| 19 | Connect a ready Claude account. Start a new worker and an existing unrouted worker. Then put the account on hold, add a second account, revoke both, and set the owner's default and a worker's setting. | Both workers route with no enable step and pin with the automatic label. New threads follow each account change. All on hold, and all revoked, refuse with `work_accounts_auto_unavailable`. A thread pinned to a revoked account refuses with `work_account_revoked`. `off` and custom lists are kept. | Automatic |
| 20 | Route a worker that answers anyone, a Codex worker with only assistant tokens, a pilot worker, a shared requester, a list cleared by an older manager, and another owner's accounts. | Each keeps the developer profile with its reason, the cleared list is flagged for review, and no worker uses another owner's account. | Automatic |
| 21 | Route a worker, then roll the manager back to `446c61c5`, turn the kill switch on, and choose **Developer profile** for it. Also redeploy a live thread after choosing **Developer profile**. | The older manager refuses the bound worker. The kill switch refuses it until the owner chooses **Developer profile**, which Setup still allows. A live session keeps its route until it ends. No step switches billing silently. | Automatic |
| 16 | Give a worker a pool of two tiers and `fallback: pool`. Exhaust the first tier. Delegate a review with `soft` and with `strict` when only the author's provider has headroom. | New threads spread within tier 1, then move to tier 2. `soft` runs on the same provider with one notice. `strict` refuses. | 3 (tiers and fallback); review independence later |
| 22 | Give a Codex worker an owner with only a ready Claude account. Then mark the Codex account out of credits for a worker pooled on Codex first. | The worker runs `claude-agent-acp` on the Claude account without its Codex model, and its registration carries `cross_provider`. The out-of-credits thread continues on Claude, and the next thread skips the marked account. | Automatic |

Check provider requirements before enrolling production credentials. [Codex workspace access tokens](https://learn.chatgpt.com/docs/enterprise/access-tokens) · [Claude Code authentication and credential use](https://code.claude.com/docs/en/legal-and-compliance#authentication-and-credential-use)

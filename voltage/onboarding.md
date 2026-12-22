# Developer onboarding

Ghost Kitchen has two places you work in. Keep them apart:

- **Personal host** is your own computer running Paseo with **Ghost Kitchen
  Setup**. It holds your owner key and decides what is delegated.
- **Hosted Paseo** is the daemon that runs your agents, on phone or desktop.
  It acts only within what you allow from the personal host.

New here? Do the [personal host setup](#personal-host-setup-and-recovery)
first, then follow the hosted path below. Every button name in this guide is
the label on screen. The one screenshot below is rendered from a disposable fixture with synthetic
data at 390x844, not from a real account. The screens named here
are the ones the plugin tests exercise, and `paseo-setup/test-onboarding-guide.mjs`
checks that the labels below exist in the plugin.

## Hosted Paseo

Sign in with the identity that received the invitation. Confirm the host
and any trust or approval prompts privately. On phone or desktop, open the
sidebar and choose **Workspaces**. Choose **Open** beside your workspace.
A guest can read only. Opening again does not change the roster.

- **Retry** means access could not be confirmed. If hosted sync is still
  registering the workspace, choose **Check again** after it finishes.
- If the list is empty, choose **Create workspace**, **Check again** after
  an invitation, or **Skip for now**. If you expected access, check which
  identity and host you chose before creating anything.

### First conversation

In the workspace, start a new conversation and choose your agent in the
agent picker. Send “What can you help me with here?” Reopen the conversation
and check for the reply. Choosing the threads provider alone starts a
channel thread without addressing an agent.

### Channels, sharing and permissions

Four things are separate. Check the right one before changing anything:

| Question | Where it is decided |
| --- | --- |
| Who is in a channel? | **People in channels**. Membership puts someone in the channel; what they can read depends on the channel. |
| Who can change members and settings? | Admin rights, set in **People in channels** within your role. |
| Who can invoke an agent? | Sharing, set on your personal host under **Manage channels and agents → Agents in channels**. Adding someone to a channel does not share an agent. |
| What can the hosted daemon do for you? | The hosted channel permissions grant, set on your personal host. |

**Add one agent to just one channel.** On the personal host, open **Manage
channels and agents → Agents in channels** and choose the channel. Use **Add an
agent to `<channel>`** and pick the agent. This stages the agent as **Shared with
channel**, so eligible teammates in that channel can invoke the agent and its
tools. If you only want it present, change its state to **In channel, private**
before you apply. Members can still read an agent's messages in the channel even
when it is private.

If **Agents joining** shows more than the one agent you want, choose **Review
team**, set every other agent to **Not in channel**, and check each row. Then
read the whole pending list before **Apply changes**. **Apply changes** sends
every pending edit, including edits staged for other channels, so the
assurance that other channels are unchanged holds only when the pending list
contains nothing else. Afterwards confirm the agent reads **In channel, private**
or **Shared with channel** as intended and that the others read **Not in
channel**.

**Model defaults and one agent’s level.** Provider-wide model and effort
choices live under **Routing & personas → Edit model defaults → Save model
defaults**. To change one routed agent’s level, open **Routing & personas →
Edit `<name>` → Level for `<name>` → Save level for `<name>`**. **Remote agent
settings → Save settings** does not change a routed agent’s level. Check **Ready
for workers** on the account before relying on either.

### Review and save hosted permissions

On your personal host, open **Ghost Kitchen Setup**. Under **Channels and
agents**, choose **Review permissions**. (It is the same form as **Credentials
& API keys → Edit enrollment and credentials → Hosted channel permissions**.)
The form shows:

- The **current grant**. “none” means a grant with no permissions; “unknown”
  means it could not be read. Unknown is never treated as none.
- Three switches: create private channels, manage channel members, and manage
  admins. **What your hosted assistant can do** states what the saved grant allows
  right now (or that it is unknown), and describes any unsaved switch changes
  separately as what it could do after saving. Ownership, agent sharing and gateways are never delegated.
- **What changes on save**, and **Also saving** if you have pending credential
  edits.

Switches you do not touch keep the current grant. The save button says what it
will save: **Save permissions** for a permission-only edit, **Save credentials
and permissions** for both, **Save credential changes** when permissions are
unchanged, and **Run setup** only for first enrollment or renewal. If the
grant could not be read, changing a switch warns that saving replaces it with
exactly the switches shown.

Then return to hosted **People in channels** and choose **Refresh**.

- **Missing permission** — the grant lacks **Manage channel members**. Open
  Ghost Kitchen Setup → Channels and agents → Review permissions, turn it on,
  save, then **Refresh**. The reason, this path and **Refresh** show together;
  **Show details** opens the longer explanation.

  ![Hosted People in channels on a phone: Missing permission, the personal-host path Ghost Kitchen Setup → Channels and agents → Review permissions, and Refresh, with Show details collapsed. Synthetic fixture data.](images/hosted-permission-missing-phone.png)
- **Inactive delegation** — the grant is not active; this is not a missing
  permission. Open Ghost Kitchen Setup → Hosted daemon → Edit enrollment and
  credentials → **Run setup**, then **Refresh**.
- **The last read failed** — nobody is shown as in or out of any channel. Choose
  **Refresh** to retry.

### Another account

Open **Ghost Kitchen Setup → Accounts** on either your hosted daemon or your
enrolled personal host. When accounts are enabled, **Add account** stays above
the list after the first account. Ready accounts collapse behind **Manage** so
the list stays scannable; pending or sign-in accounts stay expanded. Use a
distinct name, finish sign-in privately, and check **Ready for workers** and
**Automatic routing** before starting new threads. Never put a code, key,
sign-in link, or token in chat.

- **Hosted daemon** can add and sign in Claude/Codex/Gemini accounts, paste or
  remove Paseo assistant tokens, edit automatic or per-agent routing
  (**Agent accounts → Agent → Add to this list → Save account list**), and
  manage channel members.
- **Personal host** is required to enable Codex worker billing
  (**Use `<name>` for workers**), revoke an account (two-step confirmation:
  **Revoke** → **Confirm revoke**), enroll Gemini via CLI
  (**Copy enroll command**), and rotate stored profile credentials.

### Rotating credentials and API keys

Once your hosted daemon is enrolled, open **Ghost Kitchen Setup → Credentials &
API keys** on your personal host and choose **Edit enrollment and credentials**.
Leave fields blank to keep their stored values.
Pending credential changes are listed under **Credential change preview**. The
save button reads **Save credential changes**, or **Save credentials and
permissions** if you also changed hosted permissions.

- **Agent GitHub, Git identity, and 1Password tokens** take effect in new
  Sandbox sessions.
- **Developer profile API keys** (OpenRouter, Anthropic, OpenAI, or fallback
  subscription tokens) are used only by agents routed to **Developer profile**;
  multi-account subscriptions belong under **Accounts** above.
- **Daemon read-only credentials** (Paseo GitHub read token, or fallback Claude
  and Codex tokens) require the operator to restart the hosted daemon after you
  choose **Save credential changes**. Mounted daemon `via` credentials refresh
  automatically.

### Shared workspace

From **Create workspace**, enter a name, choose **Add a teammate**, choose
**Review**, then **Create workspace**. Check the short key before inviting.
**Agents joining** counts your team. Under **Advanced**, turn off individual
agents or choose **Exclude all**. Up to 64 agents can join in one hosted
create. Membership does not share tools. If you see **Request approval**,
the owner reviews **Workspace requests** on the personal host and can choose
a teammate there.

For an existing workspace, use **People → Add a person** if authorized.
The invited person can open the workspace immediately after access syncs.
Only the joining user can approve their team. On their personal host,
open **Workspace requests** in the sidebar. Under **Invited workspaces**,
check the channel and choose **Approve team**. The same approval appears
in **Ghost Kitchen Setup**. Missing private
memberships are selected by default. **Advanced** lets you exclude individual
agents or **Exclude all**. Personal approval supports up to 128 additions,
compared with 64 for hosted creation. Guests cannot add agents.

Choose **Check invitations** after a new invitation. After a partial failure,
choose **Check again**, then **Retry** for the remaining agents. Opening a
workspace never submits an approval. If a result is unknown, check the roster
in **Agents in channels** before making any further changes.

## Personal host setup and recovery

Ask your operator for the trusted relay address, manager public key and a
compatible Paseo installation. If the operator has not provisioned these,
start with the [local relay](../README.md#try-the-relay-locally).

Finish the Paseo welcome tour or choose **Skip setup**.

### Voltage

Check the [installer requirements](paseo-setup/README.md#install-or-update),
download [install.sh](https://github.com/voltagecloud/ghost-kitchen-releases/blob/main/install.sh)
and run `bash install.sh` from the download folder. The script installs or
updates the plugin and configures the connection. Open **Ghost Kitchen Setup**
in Paseo. If you already have a working identity, keep it.

### Other deployments

Extract your operator’s reviewed bundle to a permanent
folder on your personal host. In **Settings → Plugins → More plugin actions →
Install from source**, enter the full folder path and choose **Install**.
If prompted, choose **Allow** only if you trust the bundle and recognize
the host. In **Plugins → Installed → Ghost Kitchen Setup**, enter the same
folder path, relay URL and manager public key. Verify the two public values
with your operator, then choose **Enable setup**.

### First enrollment

1. Choose **Create identity** and back up the key privately. If you already
   have a Ghost Kitchen identity, choose **Use existing identity** and **Import identity**
   on this host. **Cancel import** clears the private key field.
2. Choose **Copy owner public key**. Give your operator only the public key
   and your handle. Once approved, choose **Check Ghost Kitchen access**.
3. For a new account, enter the agent GitHub token, Git name, Git email and
   agent 1Password service account token. Model credentials can wait. Review
   any permissions you want to delegate and choose **Run setup**. Pair the
   client with the private link or QR code. Treat either as a credential.
4. In a private workspace, ask the agent to summarize a disposable repository
   without editing it. Reconnect and confirm the same thread shows its reply.
   Ask for a branch only after confirming that the agent has the expected permissions.

If you lose a device or share a pairing link accidentally, contact the operator
to revoke its access. Never paste keys, codes or setup logs in chat.

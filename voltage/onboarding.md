# Developer onboarding

Ghost Kitchen has two places you work in. Keep them apart:

- **Personal host** is your own computer running Paseo with **Ghost Kitchen
  Setup**. It holds your owner key and decides what is delegated.
- **Hosted Paseo** is the daemon that runs your agents, on phone or desktop.
  It acts only within what you allow from the personal host.

New here? Do the [personal host setup](#personal-host-setup-and-recovery)
first, then follow the hosted path below. Every button name in this guide is
the label on screen. The screenshots use synthetic data from a disposable
fixture at 390 × 844. The screens named here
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

Open your workspace and start a new conversation. Tap the picker or use
the arrow keys and Enter to choose **Personal Assistant** or a named Buzz
agent. Personal Assistant selects a subscription automatically. Check account
details and usage in **Ghost Kitchen Setup**. If a name is missing, refresh
the workspace and check membership before sending.

Send “What can you help me with here?” Reopen the conversation to check
for the reply. When two names match, check the suffix before choosing.

### Channels, sharing and permissions

Four things are separate. Check the right one before changing anything:

| Question | Where it is decided |
| --- | --- |
| Who is in a channel? | **People in channels**. Membership puts someone in the channel; what they can read depends on the channel. |
| Who can change members and settings? | Admin rights, set in **People in channels** within your role. |
| Who can invoke an agent? | Sharing, set on your personal host under **Manage channels and agents → Agents in channels**. Adding someone to a channel does not share an agent. |
| What can the hosted daemon do for you? | The hosted channel permissions grant, set on your personal host. |

**Add one agent to just one channel.** On the personal host, open **Manage
channels and agents → Agents in channels** and choose the channel.

1. Start with no unrelated pending edits. If the page already shows **Review N
   pending changes**, stop: **Apply changes** sends every pending edit, including
   edits for other channels. Apply or discard those first.
2. Under **Add an agent to `<channel>`**, pick one agent. Existing members stay
   as they are and the other agents stay **Not in channel**.
3. The pick stages that agent as **Shared with channel**, so eligible teammates in
   that channel can invoke the agent and its tools. If you only want it present,
   change that agent's own row to **In channel, private** before you apply.
   Members can still read an agent's messages in the channel even when it is
   private.
4. Read the pending list. It must show exactly one change, the agent in that
   channel, for example `Not in channel → Shared with channel`. If it shows
   anything else, stop and do not choose **Apply changes**.
5. Choose **Apply changes**. Afterwards confirm that agent reads **In channel,
   private** or **Shared with channel** as you intended, and that everyone else
   is unchanged.

**Model defaults and one agent’s level.** Provider-wide model and effort
choices live under **Routing & personas → Edit model defaults → Save model
defaults**. To change one routed agent’s level, open **Routing & personas →
Edit `<name>` → Level for `<name>` → Save level for `<name>`**. **Remote agent
settings → Save settings** does not change a routed agent’s level. Check **Ready
for workers** on the account before relying on either.

### Add a whole team to one channel

For an invited or existing team, **Agents in channels** shows **Agents joining
(N)** with **Review team** while nothing is pending. N counts the eligible agents
that are not in the channel; it does not count pending joins. **Review team**
stages every one of them as **In channel, private**, then it disappears. Use
**Not in channel** on a row to leave an agent out, check the pending list, then
choose **Apply changes**. Members already in the channel are not changed. To add
a single agent use the steps above, not this.

### Review and save hosted permissions

On your personal host, open **Ghost Kitchen Setup**. Under **Channels and
agents**, choose **Review permissions**. The guarded form opens right there,
under that button, even while the channel and agent panels below it are
expanded, so on a phone you do not scroll down to Credentials & API keys. Its
switches and save button are next in keyboard order; the same button now reads
**Hide permissions** and closes the form with your draft kept. (**Credentials &
API keys → Edit enrollment and credentials → Hosted channel permissions** is the
same form.) The form shows:

- The **current grant**. “none” means none of these three channel permissions.
  The gateway can still run agents. “unknown” means Setup could not read the
  grant.
- Three switches: create private channels, manage channel members, and manage
  admins. **What your hosted assistant can do** states what the saved grant allows
  right now (or that it is unknown), and describes any unsaved switch changes
  separately as what it could do after saving. Turning every switch off only
  removes these three channel permissions: delegation stays active and your
  agents’ prompts are unchanged. Ownership, agent sharing and gateways are never delegated.
- **What changes on save**, and **Also saving** if you have pending credential
  edits.

Leave all switches untouched to keep the current grant. Once you edit any
switch, saving sends the full set shown. Refresh keeps your draft. If a
previously unknown grant becomes readable, compare the current grant with
the switches and turn on every permission you want to keep before saving.

Choose **Save permissions** for a permission-only edit or **Save credentials
and permissions** for both. If permissions are unchanged, the button reads
**Save credential changes**. **Run setup** is for first enrollment or renewal.

Then return to hosted **People in channels** and choose **Refresh**.

- **Missing permission** — the grant lacks **Manage channel members**. Open
  Ghost Kitchen Setup → Channels and agents → Review permissions, turn it on,
  save, then **Refresh**. The reason, this path and **Refresh** show together;
  **Show details** opens the longer explanation.

  ![Hosted People in channels on a phone: Missing permission, the personal-host path Ghost Kitchen Setup → Channels and agents → Review permissions, and Refresh, with Show details collapsed. Synthetic fixture data.](images/hosted-permission-missing-phone.png)

  ![Review permissions open inline on a 390x844 phone with switches, effect summary and Save permissions. Synthetic fixture data.](paseo-setup/evidence/review-permissions-inline-phone.png)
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
**Agents joining** counts the agents selected to join this workspace privately.
Before you create it, open **Advanced** to turn off individual agents.
Choose **Exclude all** to clear the selection and check that the count is zero. Up to 64 agents can join in one hosted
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
   any permissions you want to delegate and choose **Run setup**. Under **Pair
   your hosted daemon**, choose **Show pairing QR code** or **Copy pairing link**
   and pair the client. Treat either as a credential.
4. Check **Ghost Kitchen status** on the personal host. If the status is
   unavailable, choose **Refresh Ghost Kitchen access and channels** under
   **Ghost Kitchen access**. Wait for confirmed access before continuing.
5. If you have no channels, choose **Open channels and agents**. Enter your
   **Developer handle**, select the runtime and choose **Deploy starter team**
   to create a private team channel. Or ask an admin to invite your owner key
   to an existing channel with posting access. On your personal host, choose
   **Check invitations** under **Invited workspaces**. If you want to add your
   team, review the selection before choosing **Approve team**.
   After an invitation, go to **Maintenance**, choose **Open maintenance**,
   then **Refresh Ghost Kitchen access and channels** to load the new channel.
   To post you need an agent that can post in the channel: use an existing
   channel provider if its agent can post there, otherwise add an agent under
   **Your agents** or choose **Import custom team**. If needed, follow the
   [single-agent steps](#channels-sharing-and-permissions).
6. Choose **Prepare a workspace**. Select your **Existing team channel**.
   Enter a **Workspace name** or reuse an existing workspace under **Workspace
   for this channel** if available. Choose a **Remote agent**. Review the
   sharing choice, then choose **Prepare workspace**. Wait for **Ready: open
   your workspace to start a chat.**
7. On the hosted daemon, open **Workspaces**, choose **Open** beside that
   workspace and select the agent in a new conversation. Send a short question.
   Reopen the thread and confirm the agent’s reply. See
   [First conversation](#first-conversation). The fixture evidence for this path
   ([Setup README](paseo-setup/README.md#journey-check)) drives a disposable
   host and derives a simulated reply from the recorded send, so it
   proves labels and order, not delivery.

If you lose a device or share a pairing link accidentally, contact the operator
to revoke its access. Never paste keys, codes or setup logs in chat.

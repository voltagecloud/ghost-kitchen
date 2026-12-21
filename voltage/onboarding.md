# Developer onboarding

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

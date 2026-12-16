# Developer onboarding

Ask your operator for the trusted relay address, manager public key and a
compatible Paseo installation. If the operator has not provisioned these,
start with the [local relay](../README.md#try-the-relay-locally).

1. Extract your operator’s reviewed [Ghost Kitchen Setup bundle](paseo-setup/README.md)
   to a permanent folder on your personal host. The bundle includes the CLI.
   Finish the Paseo welcome tour or choose **Skip setup**. In **Settings →
   Plugins → More plugin actions → Install from source**, enter the full
   folder path and choose **Install**.
2. If prompted, check that **Ghost Kitchen Setup (buzz-setup)** is on your personal host.
   Choose **Allow** only if you trust the bundle and recognize the host.
   In **Plugins → Installed → Ghost Kitchen Setup**, enter the same folder path,
   the relay URL and the manager public key. Verify the
   two public values with your operator, then choose **Enable setup**.
3. Choose **Create identity** and back up the key privately. If you already
   have a Ghost Kitchen identity, choose **Use existing identity** and **Import identity**
   on this host. **Cancel import** clears the private key field.
4. Choose **Copy owner public key**. Give your operator only the public key
   and your handle. Once approved, choose **Check Ghost Kitchen access**.
5. For a new account, enter the agent GitHub token, Git name, Git email and
   agent 1Password service account token. Model credentials can wait. Review
   any permissions you want to delegate and choose **Run setup**. Pair the
   client with the private link or QR code. Treat either as a credential.
6. In a private workspace, ask the agent to summarize a disposable repository
   without editing it. Reconnect and confirm the same thread shows its reply.
   Ask for a branch only after confirming that the agent has the expected permissions.

If you lose a device or share a pairing link accidentally, contact the operator
to revoke its access. Never paste keys, codes or setup logs in chat.

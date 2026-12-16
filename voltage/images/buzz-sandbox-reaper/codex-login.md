# Shared ChatGPT login for remote agents

The manager can share one owner’s ChatGPT subscription between their
profile workers and the [hosted personal assistant](../paseo-daemon/README.md).
Work accounts retain their own subscriptions.

## Owner setup

Use a trusted Ghost Kitchen Setup bundle with the pinned Codex helper on
your personal host. Choose **Sign in with ChatGPT**, complete device sign-in
privately, confirm the enrollment destination and choose **Run setup** within
15 minutes. This replaces your profile’s OpenAI API key or workspace token.
If workers already use the login, enable **Update stored credentials** and
run setup with the credential fields blank to update the daemon projection.
To revoke the login choose **Disconnect** and run setup again.

## Broker

The manager is the only refresh authority. It prevents concurrent
Sandboxes and workers from rotating one shared OpenAI refresh token independently.
Enrollment remains an owner-signed, NIP-44 encrypted `enroll` request over the relay.
The HTTPS endpoint exists because the pinned native Codex refresh client requires it.

```mermaid
sequenceDiagram
    participant App as Enrolling client
    participant Manager as Singleton manager
    participant SM as Secrets Manager
    participant Journal as DynamoDB journal
    participant Agent as Sandbox or worker
    participant OAuth as OpenAI OAuth
    App->>Manager: Encrypted dedicated login
    Manager->>SM: Stage pending login, retain active login
    Manager->>Journal: CAS exact secret version
    Manager->>SM: Commit profile with broker credential and CA
    Manager->>Journal: Activate staged login via new secret version
    Agent->>Manager: HTTPS bootstrap or versioned refresh
    Manager->>Journal: Consistent read of exact secret version
    Manager->>SM: Read that immutable version
    opt Token expired or current version needs refresh
        Manager->>Journal: Commit Refreshing marker via new secret version
        Manager->>OAuth: Refresh once
        Manager->>Journal: Commit rotated bundle via new secret version
    end
    Manager-->>Agent: Short-lived tokens and versioned broker credential
```

## Ownership and failure handling

| Store | Contents | Readers |
| --- | --- | --- |
| Developer profile secret | Existing accounts, broker URL, public CA, revocable broker credential | That developer's agents and manager |
| `voltage/staging/agents/<id>/codex-login` secret | Active and pending login, real tokens, refresh state | Manager only |
| `example-login-journal` DynamoDB table | Developer ID and committed secret version ID | Manager only |

Every journal read is strongly consistent. A conditional update publishes an exact immutable
secret version; the broker never follows `AWSCURRENT`. An unpublished or temporarily unreadable
version cannot cause the broker to fall back to an older refresh token.
A refresh marker is committed before contacting OpenAI. Cancellation, an uncertain OAuth result,
or a failed result write leaves the login interrupted. The next attempt requires re-enrollment.
This favors an explicit sign-in over risking reuse of a rotated token.

Enrollment and refresh share a per-developer mutex. A failed profile write preserves the prior active
login. Activation follows the profile write; if activation fails, enrollment reports a saved profile with a pending login and
new sessions refuse the staged credential until enrollment succeeds. Retrying enrollment can activate
the persisted pending login. Disconnect revokes in the journal before changing the profile, so a stale
profile cannot restore access. Already-issued access tokens remain valid until upstream expiry or revocation.
The manager must still run as one replica with `Recreate`: relay replay and idempotency caches are local.

Bodies, upstream replies, wait times, concurrency, certificate reload, and shutdown are bounded.
Error responses and logs never include credentials or provider bodies. Runtime credential files
are private and excluded from checkpoints. Broker grants authorize one developer only.

## Rollout

Configure the manager in your deployment repository. The Helm chart in
this checkout installs the relay. The manager starts no broker unless
`BUZZ_CODEX_REFRESH_URL` is set.

1. Review and apply the corresponding infrastructure change: empty login secrets,
   manager IAM, metadata journal, and agent egress to the manager on TCP 8443. Review the entire plan;
   exclude unrelated existing staging-agent drift from this rollout.
2. Verify the [compiled trust settings](../../remote-agents.md) and build the
   [images](../README.md) from a reviewed revision. Record immutable digests.
   Roll out the daemon before the manager. Project the optional daemon
   Secret key `codex_login` as a read-only file at
   `/etc/paseo-buzz/credentials/codex-login.json` using a directory volume
   so updates propagate.
   Allow the daemon to reach the broker and test with a new conversation
   after enrollment. Remove the projection before rolling back to a manager
   that rejects the additional key.
3. Pin the agent digest in both the manager's interactive provider configuration (CD values) and the
   Terraform worker template. Apply/sync those changes before enrolling the new profile shape.
   An old bootstrap rejects profiles with `codex_login`.
4. Pin the manager digest. Set `BUZZ_CODEX_JOURNAL_TABLE` to the provisioned
   DynamoDB table and set `BUZZ_CODEX_REFRESH_URL` to
   `https://codex-refresh.buzz-sandbox-manager.svc.cluster.local:8443/oauth/token`.
   In the `buzz-sandbox-manager` namespace, route the internal `codex-refresh`
   Service on TCP 8443 to the manager listener on port 8443. Issue a leaf
   certificate for the Service DNS name. Mount the public CA at
   `/etc/buzz-codex-ca/ca.crt`, the certificate at `/etc/buzz-codex-tls/tls.crt`
   and its key at `/etc/buzz-codex-tls/tls.key` as read-only files. Keep the CA
   private key off the manager. Review the rendered deployment and obtain
   operator clearance before manually syncing `buzz-sandbox-manager`.
5. Confirm Certificate and Deployment readiness. Before enrollment verify
   HTTPS `GET /healthz` returns 200 through that Service using the public CA.
   The manager reloads the leaf certificate every 60 seconds. CA replacement requires re-enrollment.
6. Enroll through Ghost Kitchen Setup and test a
   fresh interactive session and worker.

Disabling the broker causes enrolled shared-login sessions to fail closed. Before rolling back to
an old manager or agent image, disconnect shared logins and enroll a supported API key or workspace
access token. Do not copy the upstream refresh token into a profile or an agent auth cache.

## Validation before marking DEV-2948 complete

Automated tests use synthetic tokens and a local OAuth issuer; they do not prove a real OpenAI subscription.
Run the native form, cancel and replace a sign-in, confirm the dedicated cache is removed, and enroll.
Start five concurrent Sandboxes plus workers using one login, maintain activity beyond 24 hours,
and retain redacted evidence of successful refreshes without 401/re-login loops. Exercise manager restart,
re-enrollment, and disconnect. A fresh session using a revoked or stale profile must fail before its harness starts.
The issue remains open until this live acceptance test and human app testing succeed.

The hosted client contract is tested with Codex 0.177.4: JSON refresh grant, the fixed public client ID,
`CODEX_REFRESH_TOKEN_URL_OVERRIDE`, and file-backed persistence of the returned refresh credential.
OpenAI's [managed-auth guidance](https://developers.openai.com/codex/auth/ci-cd-auth) advises against
sharing an ordinary `auth.json` across concurrent runners. This is a custom broker, not a supported
managed-login sharing mode. Verify the pinned contract before any Codex upgrade.

# Opt-in Staging Tester Launcher (`LDEV-169`)

This document specifies the trusted Ghost Kitchen launcher support for an
explicitly owner-authorized, isolated, fresh interactive staging recording
sandbox — starting with `tee8z`'s registered Loki worker for the
`checkout-admin-walkthrough` profile.

The feature is **disabled by default** and fails closed when any operator
configuration, owner signature, or registered worker binding is missing.

## Sandbox and Pod contract

When an authorized launch selects `checkout-admin-walkthrough`, the session
manager (`buzz-sandbox-reaper`) and Kubernetes provider
(`buzz-backend-kubernetes`) enforce the following immutable Pod shape:

| Field | Value |
| --- | --- |
| Namespace | Operator-configured developer namespace (e.g. `buzz-agent-staging-tee8z`) |
| `metadata.labels` | `buzz.voltage.cloud/staging-test-profile: checkout-admin-walkthrough` |
| `spec.serviceAccountName` | `agent-staging-test` |
| `spec.priorityClassName` | `buzz-agent-session` |
| `spec.automountServiceAccountToken` | `false` |
| `spec.enableServiceLinks` | `false` |
| CA ConfigMap volume | Same-namespace ConfigMap `staging-api-gateway-ca`, key `ca.crt` only, mode `0444`, `optional: false` |
| CA mount | Read-only at `/etc/gateway-ca` (exposing `/etc/gateway-ca/ca.crt`) in `agent` and, when `tool_isolation` is on, `tools` |
| Node.js TLS trust | `NODE_EXTRA_CA_CERTS=/etc/gateway-ca/ca.crt` on container `env` (normal TLS validation preserved; `NODE_TLS_REJECT_UNAUTHORIZED` is refused) |
| `spec.hostAliases` | Maps **only** `admin-backend.staging.int.voltageapp.io`, `auth.staging.int.voltageapp.io`, and `backend.staging.int.voltageapp.io` to the operator-configured staging walkthrough gateway Service ClusterIP |
| Pod & container security | Unchanged: non-root (`10001`), `RuntimeDefault` seccomp, `allowPrivilegeEscalation: false`, `capabilities.drop: ["ALL"]`, `shareProcessNamespace: false`, no `hostNetwork`/`hostPID`/`hostIPC`/`hostPath` |

### Credential and isolation invariants

- **No AWS or staff credentials**: `eks_irsa`, `profile_secret_name`,
  `git_mirror_claim`, `brain_reader_accounts`, `enable_subagents`, and routed
  work accounts (`claude_account`, `codex_account`, `gemini_account`) are
  refused at config validation and stripped by the manager. Any `AWS_*`,
  `BUZZ_DEVELOPER_PROFILE_*`, `BUZZ_DEVELOPER_ID`, `OP_SERVICE_ACCOUNT_TOKEN`,
  `GITHUB_TOKEN`, `GH_TOKEN`, or `NODE_TLS_REJECT_UNAUTHORIZED` env var is
  stripped and refused at the provider boundary.
- **Fresh session only; no reuse or checkpoint sharing**:
  - Checkpointing is forced off (`BUZZ_SANDBOX_CHECKPOINT=disabled`, with
    `BUZZ_CHECKPOINT_BUCKET` and `BUZZ_CHECKPOINT_PREFIX` removed).
  - The provider refuses to launch a staging-test profile on any thread that
    already has a live or ended Sandbox or recovery journal.
  - Standard sessions cannot reuse a live staging-test Sandbox (create-intent
    fingerprint diverges → `config_differs`) and cannot checkpoint-recover a
    staging-test tombstone (`no_checkpoint`).
- **Normal Loki sessions unchanged**: Ordinary mentions, desktop `Op::Deploy`,
  and `Op::Start` without `staging_test_profile` follow the standard launch
  path untouched.
- **Excluded callers**: Order Up / direct jobs (`POST /v1/jobs/start` and
  `job_journal`), PR jobs, verifiers, swarms, continuations, shared tasks,
  deny-only sessions, delegated gateways, other owners, private pilot workers,
  agent-signed `Op::Deploy`, and untrusted `provider_config` overrides cannot
  select this profile.

## Safe opt-in

1. **Provision cluster prerequisites (Terraform #1450)**:
   - Create ServiceAccount `agent-staging-test` (with no AWS IRSA role
     annotation) in `buzz-agent-staging-tee8z`.
   - Create ConfigMap `staging-api-gateway-ca` with key `ca.crt` containing the
     public staging API gateway CA certificate in `buzz-agent-staging-tee8z`.
   - Ensure PriorityClass `buzz-agent-session` exists.
   - Apply the namespace NetworkPolicy and admission policy binding label
     `buzz.voltage.cloud/staging-test-profile=checkout-admin-walkthrough` to
     `serviceAccountName=agent-staging-test` and restricting private egress to
     the walkthrough gateway Service ClusterIP.
2. **Confirm the worker's registered identity**:
   - Use Loki's 64-character lowercase hex Nostr public key (never a display
     name string) and confirm Loki already has a saved mobile-launch
     registration Secret in `buzz-agent-staging-tee8z`.
3. **Configure `sandbox-manager-config` (disabled by default)**:
   Add `staging_test` under `developers.tee8z` in `sandbox-manager-config`
   (`config.json`). Keep `"enabled": false` until cluster prerequisites and
   review are complete:

   ```json
   {
     "developers": {
       "tee8z": {
         "owner_pubkey": "<tee8z-64-hex-pubkey>",
         "namespace": "buzz-agent-staging-tee8z",
         "profile_secret_arn": "<existing-profile-secret-arn>",
         "staging_test": {
           "enabled": false,
           "profiles": {
             "checkout-admin-walkthrough": {
               "service_account": "agent-staging-test",
               "priority_class_name": "buzz-agent-session",
               "gateway_cluster_ip": "<walkthrough-gateway-service-cluster-ip>",
               "allowed_agents": [
                 "<loki-64-hex-pubkey>"
               ]
             }
           }
         }
       }
     }
   }
   ```

   Never put `pod_options.staging_test_profile` in `BUZZ_SANDBOX_PROVIDER_CONFIG`
   global defaults; `check_managed_defaults` refuses it at startup.
4. **Enable**:
   - Flip `"enabled": true` in `developers.tee8z.staging_test` and roll
     `buzz-sandbox-manager`.
   - Launch only on a fresh channel thread using a direct owner-signed
     `Op::Start` (kind 24210) carrying
     `"staging_test_profile": "checkout-admin-walkthrough"`.

## Revocation

1. Set `"enabled": false` (or remove the worker's pubkey from `allowed_agents`
   or remove the `staging_test` block) in `sandbox-manager-config` and roll
   `buzz-sandbox-manager`. New launches fail closed immediately with
   `staging_test_denied`.
2. Stop any running staging-test Sandbox in `buzz-agent-staging-tee8z` labelled
   `buzz.voltage.cloud/staging-test-profile=checkout-admin-walkthrough` via
   `Op::Stop` or deleting the Sandbox object. Because checkpointing is disabled
   and the workspace is an `emptyDir`, stopping the session discards all
   ephemeral workspace state.

## Browser trust prerequisites

`NODE_EXTRA_CA_CERTS=/etc/gateway-ca/ca.crt` configures Node.js (including the
Playwright test runner and Node HTTP clients) to trust the mounted public CA
while preserving normal TLS validation.

Browsers do **not** read `NODE_EXTRA_CA_CERTS`:

- **Chromium / Playwright Chromium** reads the user's NSS certificate database
  (`$HOME/.pki/nssdb`) and the OS trust store. To trust `/etc/gateway-ca/ca.crt`
  without weakening TLS validation or browser sandboxing:
  1. Ensure `certutil` (`libnss3-tools`) is available in the recording image,
     or pre-populate an NSS database in the session's writable `$HOME/.pki/nssdb`
     at recording startup:
     ```sh
     mkdir -p "$HOME/.pki/nssdb"
     certutil -d "sql:$HOME/.pki/nssdb" -N --empty-password
     certutil -d "sql:$HOME/.pki/nssdb" -A -t "C,," \
       -n "staging-api-gateway-ca" -i /etc/gateway-ca/ca.crt
     ```
  2. Never set `ignoreHTTPSErrors: true`, `--ignore-certificate-errors`,
     `NODE_TLS_REJECT_UNAUTHORIZED=0`, or `--no-sandbox`.
- **Firefox / Playwright Firefox** reads its profile's `cert9.db` (also
  manageable via `certutil -d sql:<profile-dir> -A -t "C,," ...`) or a
  read-only enterprise policy (`Certificates.Install: ["/etc/gateway-ca/ca.crt"]`)
  while keeping the Firefox sandbox intact.

## Remaining deployment and integration prerequisites

The manager and provider enforce the full trusted launch contract and fail
closed when any binding is missing. Two follow-up integrations remain outside
this draft:

1. **Owner-signed client trigger (CLI / Paseo)**: The manager accepts
   `staging_test_profile` **only** on a direct owner-signed kind 24210
   `Op::Start` request (never from chat prompts, mention-launch, delegated
   gateways, or agent `Op::Deploy`). Neither `buzz-cli` nor Paseo currently
   exposes a subcommand or UI action that sends `Op::Start` with
   `staging_test_profile`. Adding an explicit owner-signed `buzz` CLI command
   (or Paseo owner-key action) is a separate follow-up; until then, only a
   direct owner-signed `Op::Start` client can invoke the profile.
2. **Non-AWS model credential for the recording session**: Because the contract
   forbids provisioning AWS/staff credentials (`BUZZ_DEVELOPER_PROFILE_ARN` and
   work-account routing are excluded), the registered worker's `launch.json`
   must carry a non-AWS, non-staff model credential (or a future dedicated
   scoped model-only binding) for the recording agent to run turns.

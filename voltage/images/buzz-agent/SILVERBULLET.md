# Private SilverBullet pilot

The pilot worker reads Team and creates or updates Markdown pages in the isolated agent space.
Its provider accepts five operations: `list`, `search`, `read`, `create`, and `update`.
Fixed HTTPS API origins terminate on the SilverBullet-only gateway.
Team uses `team.notes.example.invalid`; agent notes use `agents.notes.example.invalid`.
The gateway excludes management and the restricted sample space; no shared Traefik egress exception is used.
The helper rejects redirects, attachment paths, arbitrary URLs, and Team writes before transport.

## Enrollment boundary

Do not add SilverBullet to `shared-via-profile.toml` or the ordinary developer profile.
Create a separate full worker profile after deployment approval.
Use its own scoped provider credential and the non-admin SilverBullet identities.
Use `silverbullet-via.example.toml` as the capability template.
Secrets appear only in provider references; enrollment remains outside this PR.

The isolated profile ARN must use this path:

```text
arn:aws:secretsmanager:<region>:<account>:secret:voltage/staging/silverbullet/agent/<agent-pubkey>-<six-character-suffix>
```

Configure the manager's operator-owned map:

```json
{
  "private_workers": {
    "<agent-pubkey>": {
      "channel_id": "<private-conversation-uuid>",
      "relay_url": "wss://relay.example.invalid",
      "profile_secret_arn": "<isolated-profile-arn>",
      "service_account": "silverbullet-<first12-agent-pubkey>"
    }
  }
}
```

Stop all existing sessions of this agent before enabling the map.
Register the agent through an ordinary owner startup before enabling the map.
Unscoped starts for enrolled worker keys are refused.

The manager checks the current relay-authored metadata and membership before deployment or recovery.
The channel and TLS relay must match the configured direct conversation.
Only the owner, target agent, and that owner's manager-enrolled gateway can be members.
Missing metadata, extra members, changed channels, and shared-task admission fail closed.
The manager overrides both the profile ARN and service account after authorization.
The provider marks only the identity-matched dedicated service account with `voltage.cloud/silverbullet-private=<first32-agent-pubkey>`.
Network policy selects this dedicated marker. Admission must bind it to the pilot service account; ordinary and shared accounts receive no marker.
Terraform must deny the isolated profile to general worker roles.
The dedicated service account must read only its isolated profile and required checkpoint paths.

Admission checks are snapshots. Stop the pilot worker before changing conversation membership or configuration.
Do not share the enrolled worker or add teammates to its conversation during the pilot.
Live membership revocation during an existing turn needs a separate authorization design.

## Operations

```sh
buzz knowledge list --space team
buzz knowledge search --space team --query synthetic
buzz knowledge read --space team --page Welcome.md
printf 'Synthetic agent note\n' | buzz knowledge create --space agents --page Notes/Pilot.md
buzz knowledge read --space agents --page Notes/Pilot.md
printf 'Updated synthetic note\n' | buzz knowledge update --space agents --page Notes/Pilot.md --revision '"sha256:<observed-hash>"'
```

`read` returns JSON with `content` and `revision`.
Use that observed revision when preparing the next update.
On conflict, reread and prepare a new edit; the adapter never retries a write.
Create uses `If-None-Match: *`; update uses `If-Match` with `X-Silverbullet-Revision`.
The ordinary typed ETag is unsuitable for update conditions in SilverBullet 3.0.1.

Requests and responses have a one MiB limit and a 20-second socket timeout.
Read output contains UTF-8 Markdown only.
Search uses the confirmed `words` mode with a bounded query.

## Validation and live checks

Run `python3 voltage/images/buzz-agent/test-silverbullet.py`, the image tests, and `just ci`.
Before enabling the pilot, verify the exact image, private DNS, certificate, network exception, and IAM policy.
Exercise list/search/read, successful create/update, duplicate create, stale update, and direct restricted attachment denial.
Verify Team writes fail at both provider and server boundaries.
Verify a shared or changed-membership launch cannot select the private profile or service account.
Use synthetic content only.
The daemon keeps its own read-only credential; it delegates writing tasks through the authorized private worker conversation.

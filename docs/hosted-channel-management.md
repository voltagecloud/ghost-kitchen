# Hosted channel management

The hosted Paseo daemon can create a private channel and its workspace, and
manage channel members, while your personal host is offline. It uses its own
gateway key. Your owner key stays on your personal host.

Each action needs a permission on your gateway grant. Permissions are opt-in
and revocable. The relay checks the grant, the permission and your current
channel role in the same transaction that commits the change.

## Permissions

A permission is a `["permission", <name>]` tag on the owner-signed gateway
grant (kind `30181`, see [Gateway keys](agent-gateway-key.md)). The grant
already names one owner, one gateway and one community. Expiry, revocation, the
grant coordinate lock and NIP-09 refusal apply unchanged.

| Name | Ghost Kitchen Setup label | Allows |
| --- | --- | --- |
| `channel-create` | Create channels and workspaces | Create a private stream channel that you own, and its workspace |
| `channel-members` | Manage channel members | Read rosters and eligible people; add a community member as a regular member; remove a regular member |
| `channel-admins` | Manage channel admins | Promote a member to admin; demote an admin to member |

No permission delegates ownership changes, agent sharing or gateway
management. Clients that do not know these tags ignore them, so older harnesses
and managers keep working.

A grant without permission tags delegates none of these actions. A renewal
keeps the permissions of the current enabled head unless the owner chooses
others:

```bash
buzz gateway grant <gateway> --permission channel-create --permission channel-members
buzz gateway grant <gateway> --permission none       # delegate none
buzz paseo setup ... --gateway-permission channel-members
```

### Upgrade an existing installation

Existing grants carry no permissions. To authorize once, open **Ghost Kitchen Setup**
on your personal host. Under **Channels and agents**, choose **Review
permissions** (the same form is under **Credentials & API keys → Edit enrollment
and credentials → Hosted channel permissions**). Turn on the permissions you
want, then choose **Save permissions**. With pending credential edits the
button reads **Save credentials and permissions**. Before enrollment completes
it reads **Run setup**. Setup signs a new grant through the renewal journal.
Later renewals keep your choice.

## Requests

The gateway signs one unstored command, kind `40720`. Its content names the
owner and one action. The relay verifies the gateway signature and refuses a
key that it records as an agent. Then it commits the action in one transaction.
Inside that transaction, it locks the grant coordinate and checks that the
owner's grant to this gateway is live and has the required permission.

### Create

```json
{"owner": "<owner hex>", "action": {"create": {"project": <event>, "channel_create": <event>, "agents": ["<agent hex>"]}}}
```

The gateway signs both enclosed records: a workspace project (kind `30621`)
and a private stream channel create (kind `9007`). Each record has one
`["buzz-owner", <owner hex>]` tag and nothing else that adds members. The
command itself has no tags.

The relay creates the channel with the owner as channel owner and the gateway
as a member. The project, the channel and the agent memberships commit
together, or nothing commits.

`agents` is optional and chooses which of the owner's agents join:

- **Present:** only the listed agents join; an empty list adds none. Each key
  must be an agent that the relay records for this owner. Otherwise the
  relay refuses the whole create with `a selected agent is not one of the
  owner's agents`. A listed agent that is archived or deactivated, or whose
  channel-add policy is `nobody`, is skipped, the same as without a list. The
  list holds at most 64 distinct keys.
- **Absent:** every eligible agent of the owner joins. Gateways released
  before agent selection send this form.

An older relay refuses a request that has `agents` as malformed. It never
enrolls every agent in its place.

The channel UUID is the request ID. The client chooses the ID and the signing
time before the first attempt and keeps them for retries
(`buzz paseo workspace create-for-owner --request --created-at`). Keep
`--agents` the same as well. `--agents=<hex,…>` sends the list, and
`--agents` with no value sends an empty list. With `--agents`, the command
reads the channel roster back and reports `agents.joined` and
`agents.not_joined`. The report is `null` when the roster cannot be read. A retry with
the same signed records returns the committed result. Another request with the
same ID is refused with `the requested channel already exists`. A name that is
already one of the owner's workspace slugs is refused with `the requested
workspace slug already exists`.

### Member change

```json
{"owner": "<owner hex>", "action": {"member": {"channel": "<uuid>", "pubkey": "<hex>", "change": "add|remove|promote|demote"}}}
```

The command has exactly an `h` tag for the channel and one `nonce` tag. The
nonce makes each intended change a distinct event. Without it, two identical
changes in one second have the same event ID, so the second one looks like a
replay of the first.

The relay locks the channel membership and checks each change against the
owner's current role:

| Change | Transition | Permission | Owner role |
| --- | --- | --- | --- |
| `add` | absent → member | `channel-members` | Any posting role |
| `remove` | member → absent | `channel-members` | Owner or admin |
| `promote` | member → admin | `channel-admins` | Owner or admin |
| `demote` | admin → member | `channel-admins` | Owner or admin |

An admin must be demoted before removal. The target cannot be the owner, the
gateway, another gateway of the owner, or one of the owner's agents. An add
needs a community member and passes the person's channel-add policy. The
gateway must be a posting member of the channel.

The relay stores the gateway-signed command in the channel, in the same
transaction as the change. That records who signed it. An exact retry of a
committed command is a no-op that returns `duplicate:`, even if later changes
mean the same command would now be refused.

As an ordinary posting member, the gateway can still add regular members
through plain NIP-29 under the existing relay rules.

## Readers

Workspace readers accept a project signed by the owner. They also accept a
project signed by a gateway of that owner, but only if it has exactly one
`buzz-owner` tag that names the owner. The owner trusts every gateway that one
of its grant heads names, live, expired or revoked. A workspace the hosted
daemon created therefore stays in the owner's list after the grant lapses, is
revoked, or the hosted daemon enrolls with a new gateway key. A gateway trusts
only its own projects, so a new gateway key does not list the workspaces of
the key it replaced. A lapsed gateway cannot add or change such a project,
because the relay accepts `buzz-owner` projects only through a delegated
create against a live grant. An owner-signed project with a
`buzz-owner` tag is skipped. The relay refuses `buzz-owner` projects that do
not come through the delegated create path. `buzz paseo workspace list`
reports each workspace's `signer`.

## Paseo

- **Hosted Buzz workspace form** (New workspace → Buzz workspace). The form
  reads `buzz paseo delegation`. With `channel-create`, it creates the
  workspace directly:
  1. It loads the owner's agents with `buzz paseo workspace owner-agents
     --owner`. This is the inventory that Agents in channels uses: listed,
     attested and not archived. Each agent starts turned off.
  2. With `channel-members`, it offers the community's people as optional
     teammates, from `channel-members show --owner`. Without that
     permission, it names the owner step instead: People in channels on the
     personal host.
  3. **Review** lists exactly who joins and who does not. The channel is
     private, and nothing is shared, so teammates cannot invoke the owner's
     agents. No activity marker is set, and the grant does not change.
  4. **Create workspace** sends one create with `--agents`. Each teammate is
     then added with `channel-members set --owner`.

  The result shows who joined, and the reason for each agent or teammate
  that did not join. Before a create is confirmed, **Retry** resends the same
  request and choices, and a committed create returns its result. On the
  result screen, **Retry** adds only the teammates who were not added. It
  never resends the create. A teammate already in the channel keeps their
  role. A relay refusal unlocks the choices only when it answers the first
  send. A refusal of a later send keeps the request, because an earlier send
  may have created the workspace. Without `channel-create`, the form shows the same agent picker and
  **Review**, then sends an approval request. The request carries the choice
  (`buzz paseo workspace-request send --agents`); see
  [Approval requests](#approval-requests).
- **Hosted Ghost Kitchen Setup.** It shows **People in channels** in delegated mode
  (`buzz paseo channel-members show|set --owner`). The screen shows the
  owner's role in each channel and the permissions the grant holds. It offers
  only the transitions above. Channel settings stay on the personal host.
- **Personal-host Ghost Kitchen Setup.** It shows the current grant's permissions
  (`buzz paseo onboarding --gateway` reports `gateway_permissions`). It also
  offers one switch for each permission, a summary of what the daemon can do
  and what changes on save, and the save button described above.

## Approval requests

Without `channel-create`, the hosted daemon cannot write. It sends the owner
an encrypted request instead (`buzz paseo workspace-request send`), and the
owner approves it on the personal host with the owner key
(`buzz paseo workspace approve`). That approval is one owner-signed command,
kind `40719`. The relay commits the project, any
new private channel, the gateway, the optional teammate and the agents in one
transaction.

The request and the approval carry the same optional `agents` list as a
delegated create:

| Request `agents` | Owner review | Approval `agents` | The relay enrolls |
| --- | --- | --- | --- |
| absent (older hosted daemon) | "every eligible agent joins, as before" | absent | every eligible agent |
| `[]` | "the hosted form chose no agents" | `[]` | no agent |
| `[a, b]` | a and b, each one can be turned off | a subset, such as `[a]` | exactly that subset |

- Ghost Kitchen Setup accepts only a subset of the request's list, and only keys that
  are the owner's agents now. The relay checks that every key is the owner's
  agent, as for a delegated create. Any other key refuses the whole approval.
- `null` is malformed in both the request and the approval.
- The approval journal keeps the approved list with the fixed signing time.
  A retry signs the identical records. The relay's replay path returns the
  committed result and never enrolls on a replay, so a replay that carries
  another list changes nothing.
- `approve --agents` reads the relay roster back and reports
  `agents.joined` and `agents.not_joined`. Ghost Kitchen Setup's completion message
  counts the confirmed agents and names any that did not join.

Rollout order: the relay first, then Ghost Kitchen Setup and the CLI on personal hosts,
then the hosted daemon image. An older relay refuses an approval with
`agents` as malformed. An older Ghost Kitchen Setup cannot read a request with
`agents`, because it refuses unknown fields, so the request stays out of its
inbox until it is updated. Neither ever falls back to enrolling every agent.

## Verification

`crates/buzz-test-client/tests/e2e_paseo_delegated_channels.rs` runs the
gateway CLI against a live relay while the owner key stays offline. It covers
these cases: refusal without a grant or a permission, the one-time upgrade,
agent selection (only the chosen agents join; a key the owner does not own
is refused),
create retries, every member transition, role boundaries and revocation. The
`buzz-db` Postgres tests in `store/channel/paseo/members_postgres_tests.rs`
cover the same rules at the transaction level.

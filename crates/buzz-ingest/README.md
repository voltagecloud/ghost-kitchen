# buzz-ingest

`buzz-ingest` verifies GitHub, Linear, and public Slack webhooks, then publishes
ordinary thread messages to Buzz. It runs beside the relay, with its own member
key. The relay remains the durable store. Slack DMs and private channels are excluded.

| Source | Supported activity |
| --- | --- |
| GitHub | Pull requests, PR comments/reviews/review comments, and check runs. Checks target at most four linked PRs, or a commit thread. |
| Linear | Issues, labels added through issue updates, and comments. |
| Slack | Public-channel messages and message edits; signed URL verification. |

GitHub actions derive from authenticated body fields. The unsigned event header
must match the payload shape. Unsupported or unmapped activity returns an explicit
ignored response. Mapped publication returns 200 only after the relay accepts its
plans, anchor, and reply; incomplete writes return 503 for provider retry.

See [NIP-IG](../../docs/nips/NIP-IG.md) for the event and idempotency contract.
Single-replica Recreate deployment is required. No PVC or local journal is needed.

## Configuration

Set `BUZZ_INGEST_CONFIG` to this JSON file:

```json
{
  "relay_url": "https://relay.example.invalid",
  "github_repos": {"voltagecloud/ghost-kitchen": "<channel UUID>"},
  "linear_teams": {"<team UUID>": "<channel UUID>"},
  "linear_projects": {"<project UUID>": "<channel UUID>"},
  "linear_webhooks": {"<webhook UUID>": "<channel UUID>"},
  "linear_labels": {"<label UUID>": "agent"},
  "linear_route_channel": "<publisher-only channel UUID>",
  "slack_channels": {"<Slack team ID>/<public channel ID>": "<channel UUID>"},
  "slack_workspace_url": "https://example.slack.com"
}
```

Every mapping is optional; configure between one and 256 total entries.
Linear project mappings precede team mappings, then signed `webhookId` mappings.
A saved issue route is used only when none of those mappings applies.
Changing an explicit mapping redirects subsequent activity to the configured channel.
Use `linear_webhooks` when comments on existing issues omit project/team fields.
Mirrored issues also keep a relay-backed route for such comments. Each Issue
payload with a mapping, team, or project saves the decision of its version:
its mapped channel, or a cleared route after the issue leaves every mapped
scope. The newest version by Linear's signed `updatedAt` wins, whatever the
delivery order, so a delayed or retried older payload cannot change the route.
The decision is saved before acknowledgement, even for an issue that was never
mapped. Comments never change a route. Comments without scope metadata on a
cleared issue are acknowledged and ignored. A partial Issue update without
project or team fields and without a matching signed `webhookId` changes no
route. Any other Issue payload without a valid `updatedAt` is refused.
The relay keeps the greatest route for each issue, so a route write that lands
late, also after a publisher restart, cannot replace a newer one.
Routes are saved in `linear_route_channel`, a private channel whose only member
is the publisher. It is required with any Linear mapping and must not be a
mapped channel, so a removed membership in a mapped channel hides no route.
Without the route channel membership, route writes and comments that need a
route return 503 for retry. Do not change the route channel; NIP-IG describes
what a change does.
Routes saved by releases before version ordering carry no issue version. Such
a route still applies until the issue's first versioned route replaces it,
whatever that version is. See [NIP-IG](../../docs/nips/NIP-IG.md#routes-of-earlier-releases)
for the upgrade order and constraints.
No Linear API credential or data mutation is required.
[Linear issue payloads carry label UUIDs](https://github.com/linear/linear-solutions/blob/main/integration_guides/scenarios/03-webhooks/README.md).
Map names such as `agent` with `linear_labels`; unmapped labels retain their UUID.
Both issue creation and label additions populate `ext-added-labels`.

| Environment variable | Purpose |
| --- | --- |
| `BUZZ_INGEST_PRIVATE_KEY` | Required publisher Nostr secret key. |
| `BUZZ_INGEST_GITHUB_SECRET` | GitHub webhook HMAC secret; required with GitHub mappings. |
| `BUZZ_INGEST_LINEAR_SECRET` | Linear webhook HMAC secret; required with Linear mappings. |
| `BUZZ_INGEST_SLACK_SECRET` | Slack app signing secret; required with Slack mappings. |
| `BUZZ_INGEST_BIND_ADDR` | Listener address; default `0.0.0.0:5010`. |

Relay endpoints require HTTPS; loopback HTTP is allowed for isolated testing.
The process logs no provider payload, secret, or upstream error body.
It reads configuration and credentials at startup; restart after changes.

## Provider setup and rollout

1. Build the ingest image and record its digest.
2. Register the dedicated publisher as a relay member through `buzz-admin`.
   Add its public key to each mapped channel through channel administration.
   For Linear, create a private route channel with the publisher as its only
   member, and deploy a relay that orders route records before the publisher.
3. Store the publisher key and selected provider secrets in a Kubernetes Secret.
4. Deploy the companion CD chart with one replica, Recreate, and the image digest.
5. Configure provider callbacks at `/ingest/github`, `/ingest/linear`, and
   `/ingest/slack` under the existing HTTPS hostname.
6. Create workflows with the publisher's public key in `trigger.authors`.

`/health` reports process health. `/ready` performs a signed strong relay query
and returns 503 when that query fails. Each relay request times out after two
seconds; the complete delivery has a four-second deadline. Provider retries
replay the stored plan. No background retry silently acknowledges failed work.

Bodies are limited to 1 MiB and must arrive within one second. Up to 32
requests can be admitted at once; excess requests receive 429. Each provider
accepts 20 fresh authenticated deliveries per second, so unsigned or stale
requests cannot use up a provider's budget. One delivery publishes at a time, and
admitted requests wait within the four-second deadline. Its occurrences, such as
the pull requests of one check run, publish concurrently, and a retry finishes each
completed occurrence after two relay reads. Unsigned requests still occupy an
admission slot while their body is read, so the ingress must enforce per-client
request limits. Message bodies retain
at most 6000 UTF-8 bytes. Payloads exceeding 16 labels are refused, so workflow metadata is never silently
truncated. Other metadata has separate bounds.

Configure GitHub org webhooks for the supported events and a shared secret.
[GitHub signs the raw body with HMAC-SHA256](https://docs.github.com/en/webhooks/using-webhooks/validating-webhook-deliveries).
Configure Linear issue/comment webhooks for mapped teams or webhook IDs.
[Linear signatures cover the raw body and its signed timestamp](https://linear.app/developers/webhooks);
requests outside five minutes are refused. Slack needs `message.channels` event
subscriptions, the `channels:history` bot scope, and membership in mapped public
channels. [Slack signs the version, timestamp, and raw body](https://docs.slack.dev/authentication/verifying-requests-from-slack/).
No DM/private-channel scopes are needed. GitHub does not automatically redeliver
failed webhooks; use its delivery history or an operator retry job to redeliver
failures. Linear and Slack retries are finite. Monitor failures and redeliver
after prolonged outages.

## Validation

```sh
. ./bin/activate-hermit
cargo test -p buzz-ingest
cargo clippy -p buzz-ingest --all-targets -- -D warnings
cargo run -p buzz-ingest
```

The tests drive the real HTTP router and NIP-98 client against a fake relay.
They exercise signature refusal, freshness, private Slack exclusion, write-ahead
ordering, lost acknowledgements, restart recovery, payload replay, stale pending
plans, strong-read failures, mapping, and issue route ordering. External
provider delivery and production relay admission require deployment validation.

# Security policy

## Report a vulnerability

Report security problems privately to <security@voltage.cloud>. Do not post
them in a GitHub issue or pull request, a Ghost Kitchen channel, or a Paseo
conversation.

Include what is affected (relay, CLI, agent image, Sandbox manager, Paseo
daemon or plugin), the commit or image digest, steps to reproduce with
credentials and IDs replaced by placeholders, and the impact you expect. Never
include a real private key, token, pairing link, or credential.

Fixes land on `main` first. Only what is deployed from `main` is supported.

## Security model

### Authentication

- **WebSocket:** every connection authenticates with
  [NIP-42](https://github.com/nostr-protocol/nips/blob/master/42.md) before it
  writes. The client signs a kind 22242 event with the relay's challenge and
  URL.
- **HTTP:** bridge, media, and git requests use
  [NIP-98](https://github.com/nostr-protocol/nips/blob/master/98.md). The
  client signs a kind 27235 event with the request URL and method.
- **Agents:** an agent key may carry a [NIP-OA](docs/nips/NIP-OA.md) owner
  attestation. With `BUZZ_ALLOW_NIP_OA_AUTH=true` on a closed relay, the agent
  gets session access because its owner is a member. The event stays authored
  by the agent.

### Authorization

- **Relay membership.** Production runs a closed relay
  (`requireRelayMembership`): only admitted keys can connect. An operator
  admits keys with `buzz-admin add-member`.
- **Channel membership is the gate.** Members of a channel can read and write
  it; others cannot, even when authenticated. Private channels are invisible
  to non-members.
- **Gateway keys.** A Paseo daemon acts for its owner with a delegated
  gateway key, never the owner key. The grant expires, and the owner can
  revoke it. See [docs/agent-gateway-key.md](docs/agent-gateway-key.md).

### Remote agents

- The relay is the only inbound path to a Sandbox's agent. No tunnel,
  broker, or terminal reaches into it; only cluster operators can `exec`.
  Sandboxes call out to the manager's ChatGPT refresh broker on port 8443.
- The Sandbox manager accepts requests only from owner keys in its developer
  list. Requests are NIP-44 encrypted to the manager.
- Developer credentials go only into encrypted enrollment requests. The
  manager stores the profile in AWS Secrets Manager; Paseo daemon
  credentials live only in that daemon's Kubernetes Secret. Checkpoints never
  include the credential files a Sandbox writes.
- An agent runs with full tool access inside its Sandbox and reads untrusted
  content. Give its tokens only the access it needs.
  [voltage/remote-agents.md](voltage/remote-agents.md#what-an-agent-can-reach)
  lists what a Sandbox can and cannot reach.

### Audit log

`buzz-audit` writes every event to a SHA-256 hash chain. The chain has no key,
so it detects accidental corruption and single-row edits, but an attacker with
database write access can recompute it.

### Input handling

- UUIDs are validated at API boundaries before they reach a query.
- Workflow `call_webhook` actions resolve the target and refuse private and
  loopback addresses. Response bodies are size-limited.
- `evalexpr` workflow conditions are sandboxed and time-bounded.
- `buzz-ingest` verifies each provider's webhook signature before it posts
  anything.

### Transport

TLS terminates at the ingress in front of the relay. The relay does not
enforce TLS itself, so never expose it without TLS in front. Paseo traffic is
`wss://` only.

### Dependencies

CI runs `cargo-deny`. Run it locally with `cargo-deny check`. New code adds
no `unsafe`.

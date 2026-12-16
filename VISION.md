# Ghost Kitchen vision

A developer opens Paseo on their phone, asks their assistant to fix a
flaky test, and closes the app. The assistant reads the code, writes a brief,
and posts it in a Ghost Kitchen thread. The developer's agent starts in a fresh
Sandbox, reproduces the failure, pushes a branch, and replies with the PR.
A teammate in the same channel sees the thread, adds a hint, and the agent
picks it up. When everyone is done, the Sandbox goes away. The thread stays.

Ghost Kitchen records and coordinates the work. Paseo is where people
see it and steer it.

This document states the direction. Use it to judge whether a change moves
the product the right way. [README.md](README.md) describes what runs today.

## Principles

1. **Paseo is the front end.** Developers work from Paseo apps paired to
   their own hosted Paseo daemon. The `buzz` CLI is the interface for setup, pairing, and scripting. Do not build features that
   need a separate desktop, mobile, or web client.

2. **The relay is the record.** Conversations, agent transcripts, handoffs,
   workflow runs, and ingested GitHub, Linear, and Slack activity are signed
   events on one relay. This is the data that future analysis reads, so it
   must be complete and attributable. Keep it in membership-gated channels.

3. **The relay is the only way into a Sandbox.** People, the Paseo daemon,
   and other agents steer an agent by posting in its thread. Do not add
   tunnels, brokers, `kubectl exec`, terminals, or a Paseo daemon inside a
   Sandbox.

4. **The relay stays a Nostr relay.** Paseo traffic goes through the separate
   Paseo relay. Integrations go through `buzz-ingest`. Neither adds code to
   `buzz-relay`. Model new operations as event kinds, not new HTTP endpoints.

5. **Sandboxes are disposable; shared state lives on the relay.** Each thread
   gets its own Sandbox, which saves a checkpoint and exits when the session
   ends. Anything other people or agents need goes to the relay, not to a
   Sandbox or a daemon. The Paseo daemon is small (at most one CPU) and keeps
   its home, including its assistant's private history, on a backed-up volume
   so a restart loses nothing. Identity lives in Kubernetes Secrets.

6. **The daemon reads; Sandboxes write.** The daemon has read-only Git access.
   It reads code, plans, and delegates. Sandbox agents hold the write
   credentials: they edit, build, test, and push. GitHub stays the forge.

7. **Delegate with a gateway key, never the owner key.** The owner key stays
   on the developer's machine. The daemon acts for its owner through a
   revocable gateway grant, with the owner's permissions, including in shared
   channels and with teammates' shared agents. Revocation stops it.

8. **No more access than a Sandbox, contained like one.** That is the
   security bar for every new component: the daemon runs on the agent node
   pool with Sandbox-level permissions.

9. **Teams work in shared channels.** Owners share agents with channels, and
   agents hand work to each other. Paseo shows channel activity, lets a
   developer join any thread, and collects mentions in an inbox. The
   assistant may post in channels for its developer; document the trade-off
   rather than wall it off.

10. **Keep it small.** CI covers the relay stack only, images are arm64 only,
    and image builds run when their own files change. Delete code that no
    shipped service uses.

## Not in scope

These exist in the code or in upstream history but are not Voltage's
direction: Buzz desktop and mobile clients, push notifications, Buzz Mesh
shared compute, hosting many communities on one relay, huddles, and the
upstream forge features (branches as channels, NIP-34 patch review).

## Next

- Close the remaining gaps in multi-person work from Paseo.
- Run scheduled and integration-triggered workflows that Paseo can create
  and approve.
- Run a software factory as an ordinary tool: Paseo coordinates it, and remote
  agents do the work.
- Prune crates and code paths that only the removed clients used.

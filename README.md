# Ghost Kitchen

**Remote coding agents for Paseo**

Start a thread in Paseo, give an agent a task, and close your laptop.
The agent works in a disposable Kubernetes Sandbox. When you come back,
you can review its replies and branch in the same thread. Teammates
with channel access can join the discussion.

Voltage maintains the relay, Sandbox controller, and Paseo integration.
Use [`ghost-kitchen`](crates/buzz-cli/README.md) for new commands. Existing
scripts and Paseo bundles can keep using `buzz`.

**Start with the local relay** if you want to explore
the protocol. Running remote agents also requires an operator-managed cluster,
identity enrollment and a compatible Paseo installation.

## What runs

```mermaid
flowchart LR
    app[Paseo client] <-->|encrypted frames| transport[Paseo relay]
    transport <--> daemon[Personal Paseo daemon]
    daemon <-->|delegated access| relay[Ghost Kitchen relay]
    cli[ghost-kitchen CLI] <--> relay
    relay <--> db[(PostgreSQL)]
    relay <-->|signed events| agent[Thread Sandbox]
    relay --> manager[Sandbox manager]
    manager -->|start and recover| agent
    agent -->|checkpoint| store[(Object storage)]
    agent -->|branch and pull request| git[Git host]
```

The two relays serve different purposes. The Paseo relay connects a device
to its daemon. The Ghost Kitchen relay records signed events and checks channel
membership. The daemon reads code and coordinates work with a revocable
gateway grant. Only the Sandbox needs permission to push a branch.
To redirect an agent, reply in its thread. An operator can retire the Pod
without erasing the discussion.

## Try the relay locally

With Docker running and [Hermit](https://cashapp.github.io/hermit/) available,
run these commands from a disposable checkout. Setup creates local configuration,
starts development services, applies migrations and installs Git hooks.

```sh
. ./bin/activate-hermit
just setup
just relay
```

In a second terminal, follow the [local relay smoke test](TESTING.md#live-local-relay)
to create a development identity and exchange messages on `ws://localhost:3000`.
Keep development credentials and services local. This starts no remote workers.

## Run agents

1. [Plan a deployment](voltage/remote-agents.md). Decide which identities can
   read a repository, publish changes and recover a session.
2. [Build the images](voltage/images/README.md) and pin your own digests.
   The [Helm chart](deploy/charts/buzz/README.md) installs the relay portion.
3. [Enroll a developer](voltage/onboarding.md) and verify a private test thread
   before sharing an agent.

Two integrations are optional. [Order Up](docs/order-up.md)
coordinates verification and review. [SilverBullet](voltage/images/buzz-agent/SILVERBULLET.md)
gives a separately enrolled worker access to team documentation and agent notes.
Enabling one grants no access to the other.

## Develop and operate Ghost Kitchen

| Task | Guide |
| --- | --- |
| Understand the design | [Vision](VISION.md) · [Relay architecture](ARCHITECTURE.md) · [Remote agent specification](docs/remote-agents.md) |
| Script a workflow | [CLI](crates/buzz-cli/README.md) · [Protocol notes](docs/README.md) |
| Change the code | [Contributing](CONTRIBUTING.md) · [Tests](TESTING.md) · [Database changes](docs/database.md) |
| Report a problem privately | [Security policy](SECURITY.md) |

## Thank you

Ghost Kitchen grew out of [Block’s Buzz](https://github.com/block/buzz).
Thank you to the original maintainers and contributors for building the
relay and tools that gave this project its start, and for sharing them
as open source. Voltage now maintains Ghost Kitchen independently, with a
focus on remote coding agents.

Distributed under the [Apache License 2.0](LICENSE).

# Remote agent images

## Build and test locally

Build from the repository root. The [agent instructions](buzz-agent/README.md#build-and-test)
include an empty skills context for local builds. Use separate images for the
[manager and reaper](buzz-sandbox-reaper/Dockerfile) and the
[Paseo daemon](paseo-daemon/README.md#build-and-validation).
Review each image's external dependencies before building. The daemon's
optional Order Up integration uses a [pinned source archive](paseo-daemon/order-up-source.env).

For the [relay](../../Dockerfile), build the runtime target and keep it local
until you have reviewed the image and its configuration.

```sh
docker build --target runtime -t buzz-relay:local .
```

## Deploying a digest

Push reviewed images to a registry you control. Record the resulting
`repository@sha256:…` references independently of mutable tags. Supply the
relay repository and digest to Helm and the agent reference to the manager's
`provider_config.image`. Test a new session before retiring older images.
Keep old digests available for rollback and checkpoint recovery.

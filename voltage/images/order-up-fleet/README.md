# Order Up Fleet image

Fleet serves read-only views across kitchens. It reads Litestream replicas from
object storage and keeps a rebuildable local cache. Each kitchen still owns its
database and queue.

The image uses the [Order Up source pin](../paseo-daemon/order-up-source.env)
shared by Paseo and the verifier. Build and test it from the repository root on
native Linux amd64 or arm64.

```sh
docker buildx build --load -f voltage/images/order-up-fleet/Dockerfile -t order-up-fleet:ci .
bash voltage/images/order-up-fleet/test-image.sh order-up-fleet:ci
```

The test starts the image with a read-only root filesystem, temporary scratch
space and no external network. A separate probe shares only its loopback
network. It checks signed S3 listing requests for two configured prefixes,
skips an unknown prefix, and verifies viewer and metrics permissions.
The fixture serves empty listings. A missing source must remain visible to
its authorized viewer as missing. Use actual Litestream replicas to verify
history, restore integrity and lag.

## Runtime inputs

- Mount a private policy read-only and pass its path with `--auth-config`.
  Bind each prefix to the controller's kitchen UUID, developer and repositories.
  Give viewers both developer and repository grants. Keep metrics credentials separate.
- Pass `--s3-endpoint`, `--s3-bucket`, `--s3-region` and `--s3-prefix`.
  Supply read-only credentials through the runtime secret manager. Fleet
  needs prefix listings and object reads. Treat replica contents as private.
- Give UID 10001 a writable `--work-dir` and temporary storage. Keep the
  listener private. The default address is `127.0.0.1:8742`.
- Check replica status through an authorized view. The `/ready` endpoint
  checks HTTP availability only.

The pull request workflow builds and tests the image without publishing it.

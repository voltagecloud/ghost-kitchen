# Lific container

This optional image packages stock Lific and Litestream for a single-writer
deployment. Supply the runtime configuration, storage and identity separately.

On a native ARM64 Docker host, run these commands from the repository root.

```sh
docker buildx build --load --platform linux/arm64 -t lific:ci voltage/images/lific
bash voltage/images/lific/test-image.sh lific:ci
```

Pull requests validate the image without write permissions. Publication
requires a manual run on main with publish selected and the repository
variable LIFIC_STAGING_PUBLISH set to true. Leave it unset by default.
Operators supply LIFIC_PUBLISH_ROLE, LIFIC_REGION and LIFIC_REPOSITORY
as repository secrets. Use a dedicated role limited to the target private
ECR repository. The publish job tests its own build before signing in.
Keep the immutable commit tag and verify the digest before rollout.
Publishing does not deploy the image.

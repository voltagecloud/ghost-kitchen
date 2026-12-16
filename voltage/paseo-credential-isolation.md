# Credential isolation

Keep the owner's signing key on their personal host. Give the hosted daemon
a revocable gateway grant and read-only repository access. Use a separate
profile per worker and a separate identity for restricted knowledge access.

Before enrollment, check each provider's vault, repository scope and token
expiry. Verify that the daemon, other workers and shared channels cannot
retrieve the worker's credentials. Revoke access before moving a worker
between trust domains. See [runtime isolation](paseo-credential-isolation-runtime.md)
and [private knowledge access](images/buzz-agent/SILVERBULLET.md).

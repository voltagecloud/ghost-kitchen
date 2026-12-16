#!/bin/sh
set -eu
# The daemon gets its own enrolled profile, never the Sandbox profile or
# op-token file. An absent profile fails in via without falling back to the
# user's default config. This wrapper selects a profile; it is not an
# authorization boundary. The enrolled provider must enforce read authority.
# Terraform mounts the daemon Secret's credential keys as one read-only
# directory and names it here; without it, read them from the home volume.
credentials=${PASEO_CREDENTIALS_DIR:-$HOME/.config/paseo}
# Never inherit a worker or parent process vault identity.
unset OP_SERVICE_ACCOUNT_TOKEN
if [ -f "$credentials/op-token" ]; then
    OP_SERVICE_ACCOUNT_TOKEN=$(cat "$credentials/op-token")
    [ -n "$OP_SERVICE_ACCOUNT_TOKEN" ] || { echo "daemon vault token is empty" >&2; exit 64; }
    export OP_SERVICE_ACCOUNT_TOKEN
fi
# via resolves op through PATH; keep this path local to via and its children.
PATH="/opt/agent-tools:$PATH"
export PATH
# The bundle contains public roots. Cache it atomically, then replace this
# wrapper so stdin, the controlling terminal and signal delivery stay intact.
ca_source="$credentials/kube-ca.crt"
if [ -f "$ca_source" ]; then
    ca_directory="$HOME/.cache/paseo"
    ca_bundle="$ca_directory/ca-bundle.pem"
    # Serialize snapshots and publication so an older refresh cannot overwrite
    # a newer one. Preparation has its own stdin and never consumes via input.
    # Isolate imports from repository files and inherited PYTHON* settings.
    python3 -I - "$ca_source" "$ca_bundle" <<'PYTHON'
import fcntl
import os
from pathlib import Path
import sys
import tempfile

source, bundle = map(Path, sys.argv[1:])
os.umask(0o077)
bundle.parent.mkdir(parents=True, exist_ok=True)
with bundle.with_suffix(".lock").open("a") as lock:
    fcntl.flock(lock, fcntl.LOCK_EX)
    contents = Path("/etc/ssl/certs/ca-certificates.crt").read_bytes() + source.read_bytes()
    if not bundle.exists() or bundle.read_bytes() != contents:
        with tempfile.NamedTemporaryFile(dir=bundle.parent, prefix="ca-bundle.", delete=False) as staging:
            staged_path = Path(staging.name)
            try:
                staging.write(contents)
                staging.flush()
                os.replace(staged_path, bundle)
            finally:
                staged_path.unlink(missing_ok=True)
PYTHON
    SSL_CERT_FILE="$ca_bundle"
    export SSL_CERT_FILE
fi
exec /opt/agent-tools/via --config "$credentials/via.toml" "$@"

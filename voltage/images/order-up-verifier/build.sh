#!/bin/sh
# Trusted builder only. Accept one source and compile only the worker.
set -eu
url=${ORDER_UP_TARBALL_URL:-}
sha=${ORDER_UP_TARBALL_SHA256:-}
if [ -n "$url$sha" ]; then
    test -z "$(ls -A /src)"
    case "$url" in https://*) ;; *) exit 1 ;; esac
    case "$sha" in *[!a-f0-9]*) exit 1 ;; esac
    test "${#sha}" = 64
    curl --proto '=https' --proto-redir '=https' -fsSL --retry 5 "$url" -o source.tar.gz
    printf '%s  source.tar.gz\n' "$sha" | sha256sum -c -
    mkdir /source
    tar -xzf source.tar.gz --strip-components=1 -C /source
    src=/source
else
    src=/src
fi
test -s "$src/crates/order-up-verifier/src/sandbox.rs" || {
    echo "Supply an Order Up checkout or pinned archive with sandbox support" >&2
    exit 1
}
cp -a "$src/Cargo.toml" "$src/Cargo.lock" "$src/crates" .
sh /with-sccache.sh cargo build --locked --release -p order-up-verifier --bin order-up-verifier
install -D -m 0755 -s target/release/order-up-verifier /out/order-up-verifier

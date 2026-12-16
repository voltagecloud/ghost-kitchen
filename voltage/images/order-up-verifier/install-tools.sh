#!/bin/sh
# Match the nextest and Helm releases in CI and the cargo-deny pin in bin/.
set -eu
case "$1" in
    amd64)
        cpu=x86_64
        deny=0e8c2aa59128612c90d9e09c02204e912f29a5b8d9a64671b94608cbe09e064f
        nextest=a098eed56f2dd88c7fdca1e554a6b99fa1ffbd2a7a1c41b865700112981f6f52
        helm=fc307327959aa38ed8f9f7e66d45492bb022a66c3e5da6063958254b9767d179
        ;;
    arm64)
        cpu=aarch64
        deny=2b3567a60b7491c159d1cef8b7d8479d1ad2a31e29ef49462634ad4552fcc77d
        nextest=2a6d9e1dd07b56b4bbe03b73778615dbff2f623e54c8dd4fa9642901e11494ee
        helm=d3f8f15b3d9ec8c8678fbf3280c3e5902efabe5912e2f9fcf29107efbc8ead69
        ;;
    *) echo "Unsupported architecture: $1" >&2; exit 1 ;;
esac

install_tool() (
    dir=$(mktemp -d)
    trap 'rm -rf "$dir"' EXIT
    curl --proto '=https' --proto-redir '=https' -fsSL --retry 5 "$3" -o "$dir/archive.tgz"
    printf '%s  %s/archive.tgz\n' "$2" "$dir" | sha256sum -c -
    tar -xzf "$dir/archive.tgz" -C "$dir"
    install -m 0755 "$(find "$dir" -type f -name "$1")" "/usr/local/bin/$1"
)

install_tool cargo-deny "$deny" "https://github.com/EmbarkStudios/cargo-deny/releases/download/0.19.0/cargo-deny-0.19.0-$cpu-unknown-linux-musl.tar.gz"
install_tool cargo-nextest "$nextest" "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.136/cargo-nextest-0.9.136-$cpu-unknown-linux-gnu.tar.gz"
install_tool helm "$helm" "https://get.helm.sh/helm-v3.16.4-linux-$1.tar.gz"

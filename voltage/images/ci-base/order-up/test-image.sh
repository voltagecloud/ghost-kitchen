#!/usr/bin/env bash
# Contract-test ci-order-up with the restrictions of a verifier pod and no network.
set -euo pipefail
if [[ $# != 1 ]]; then
    echo "usage: $0 IMAGE" >&2
    exit 2
fi
run=(docker run --rm --network none --read-only --cap-drop ALL
    --security-opt no-new-privileges --pids-limit 256 --cpus 2 --memory 5g
    --tmpfs '/tmp:rw,exec,nosuid,nodev,mode=1777,size=4g')

if output=$("${run[@]}" "$1" 2>&1) || [[ $output != *'missing ORDER_UP_VERIFY'* ]]; then
    echo "Expected the default entrypoint to reject a missing claim" >&2
    exit 1
fi

"${run[@]}" -i --entrypoint /usr/bin/timeout "$1" -k 5 300 /bin/bash -eu <<'SH'
test "$(id -u):$(id -g)" = 10001:10001
for tool in order-up-server gh kubectl aws paseo; do
    if command -v "$tool" >/dev/null; then
        echo "Unexpected privileged tool $tool" >&2
        exit 1
    fi
done

source /usr/local/share/order-up-runner/env
rustc --version | grep -F 'rustc 1.95.0 '
cargo clippy --version
rustfmt --version
cargo deny --version
gitleaks version
node --version
npm --version
jq --version
rg --version | head -n 1
gawk --version | head -n 1

# Tests link and load DuckDB.
cd /tmp
echo 'extern int duckdb_library_version(void); int main(void) { return duckdb_library_version == 0; }' > duck.c
cc duck.c -L"$DUCKDB_LIB_DIR" -lduckdb -o duck
./duck

# Every locked input resolves offline. Evaluate a package from nixpkgs.
mapfile -t inputs < "$ORDER_UP_RUNNER_FLAKE_INPUTS.paths"
nix copy --no-check-sigs --from "file://$ORDER_UP_RUNNER_FLAKE_INPUTS" "${inputs[@]}"
mkdir flake
jq '{version, root, nodes: {root: {inputs: {nixpkgs: "nixpkgs"}}, nixpkgs: .nodes.nixpkgs}}' \
    "$ORDER_UP_RUNNER_FLAKE_LOCK" > flake/flake.lock
ref=$(jq -r '.nodes.nixpkgs.original | "github:\(.owner)/\(.repo)/\(.ref)"' flake/flake.lock)
cat > flake/flake.nix <<NIX
{
  inputs.nixpkgs.url = "$ref";
  outputs = { nixpkgs, ... }: { hello = nixpkgs.legacyPackages.x86_64-linux.hello; };
}
NIX
nix eval --no-update-lock-file --raw path:/tmp/flake#hello.drvPath | grep -E '^/nix/store/.*hello.*[.]drv$'
SH
echo "ci-order-up image contract test passed"

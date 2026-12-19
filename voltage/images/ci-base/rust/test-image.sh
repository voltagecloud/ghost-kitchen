#!/usr/bin/env bash
# Contract-test ci-rust offline against a disposable Git mirror with zero host mounts or network.
set -euo pipefail
if [[ $# != 1 ]]; then
    echo "usage: $0 IMAGE" >&2
    exit 2
fi
image=$1
run=(docker run --rm --network none --read-only --cap-drop ALL
    --security-opt no-new-privileges --pids-limit 128 --cpus 1 --memory 4g
    --tmpfs '/tmp:rw,exec,nosuid,nodev,mode=1777,size=2g'
    --tmpfs '/work:rw,exec,nosuid,nodev,mode=1777,size=512m')

if output=$("${run[@]}" "$image" 2>&1) || [[ $output != *'missing ORDER_UP_VERIFY'* ]]; then
    echo "Expected the default entrypoint to reject a missing claim" >&2
    exit 1
fi

"${run[@]}" -i --entrypoint /usr/bin/timeout "$image" -k 5 180 /bin/sh -eu <<'SH'
test "$(id -u):$(id -g)" = 10001:10001
test "$HOME" = /tmp
test "$ORDER_UP_DATA_DIR" = /etc/order-up
if env | grep -Eq '^(GITHUB_TOKEN|GH_TOKEN|AWS_ACCESS_KEY_ID|AWS_SECRET_ACCESS_KEY|SSH_AUTH_SOCK|KUBECONFIG|SCCACHE_.*|PASEO_.*)='; then
    echo 'Unexpected credentials or agent configuration' >&2
    exit 1
fi
for tool in order-up-server gh kubectl aws paseo; do
    if command -v "$tool" >/dev/null; then
        echo "Unexpected privileged tool $tool" >&2
        exit 1
    fi
done

export ORDER_UP_DATA_DIR=/tmp/data
export ORDER_UP_CANONICAL_WORK_DIR=/work/repo
mkdir -p "$ORDER_UP_DATA_DIR/types"
cat > "$ORDER_UP_DATA_DIR/projects.toml" <<'TOML'
version = 2
[targets.demo]
name = "Demo"
project = "DEMO"
repository = "example/demo"
branch = "main"
status_context = "order-up/verification"
deployment = "Manual."
TOML

git init -q -b main /tmp/mirror
git config --global url.file:///tmp/mirror.insteadOf https://github.com/example/demo.git
cd /tmp/mirror
git config user.name Fixture
git config user.email fixture@example.invalid
cat > .order-up.toml <<'TOML'
version = 2
[stages.toolchain]
name = "Toolchain checks"
trigger = ["verification"]
argv = ["sh", "-e", "check.sh"]
TOML
cat > check.sh <<'STAGE'
test "$(pwd)" = /work/repo
rustc --version
cargo --version
rustfmt --version
cargo clippy --version
cargo-nextest --version
cargo-deny --version
sccache --version
mbx --version
test -x /usr/local/libexec/mbx/cargo
mold --version
clang --version
node --version
pnpm --version
helm version --short
helm unittest --help >/dev/null
ct version
hadolint --version
pgschema --version
yamllint --version
yamale --version
just --version
python3 --version
ruby -ryaml -e 'exit 0'
psql --version
redis-cli --version
grep -qx good candidate.txt
STAGE
git add .order-up.toml check.sh
git commit -qm base
base=$(git rev-parse HEAD)
plan=$(order-up-verifier plan --repo /tmp/mirror --target demo --rev "$base" --json)

for content in good bad; do
    echo "$content" > candidate.txt
    git add candidate.txt
    git commit -qm "$content"
    head=$(git rev-parse HEAD)
    ORDER_UP_VERIFY=$(echo "$plan" | jq -c --arg base "$base" --arg head "$head" '{
        task_id:"verify-00000000000040008000000000000001",
        repository_url:"https://github.com/example/demo.git",
        request:{run_id:"00000000-0000-4000-8000-000000000001",attempt:1,
                 target_id:"demo",repository:"example/demo",head:$head,base:$base,
                 manifest:".order-up.toml",phase:"verification",stage_hash:.stage_hash,
                 profile_hash:.profile_hash,expected_stages:.verification_stages}
    }')
    export ORDER_UP_VERIFY
    result="/tmp/$content.json"
    rc=0
    order-up-verifier sandbox "$result" || rc=$?
    case "$content:$rc" in
        good:0) passed=true ;;
        bad:20) passed=false ;;
        *) echo "Unexpected verifier status $rc for $content" >&2; exit 1 ;;
    esac
    test "$(wc -c < "$result")" -le 8192
    jq -e --argjson task "$ORDER_UP_VERIFY" --argjson passed "$passed" '
        .task_id == $task.task_id and .base == $task.request.base and
        .stage_hash == $task.request.stage_hash and .profile_hash == $task.request.profile_hash and
        .control.head == $task.request.head and .control.phase == "verification" and
        .control.passed == $passed and ($passed or .control.failed_stage == "toolchain") and
        (.control.timings_ms | type == "object")
    ' "$result" >/dev/null
    rm -rf /work/repo /tmp/.cargo
done
SH
echo "ci-rust image contract test passed"

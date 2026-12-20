#!/usr/bin/env bash
# Full-stack PA-driven k3d handoff verification for Ghost Kitchen + Order Up:
# Paseo Personal Assistant -> Order Up controller -> Direct jobs / Mention launch
# -> buzz-sandbox-reaper (serve + reconcile) -> remote buzz-agent Sandboxes
# (brokkr coder, tyr reviewer/crash-test, sindri direct/swarm) -> mock-forge
# -> PA thread live cards & active wakeups.
set -Eeuo pipefail
umask 077

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
E2E_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
REPO_ROOT="$(cd "${E2E_DIR}/../../.." && pwd)"
ORDER_UP_SRC="${ORDER_UP_SRC:-}"
KEEP_CLUSTER="${KEEP_CLUSTER:-0}"
AGENT_BASE_IMAGE="${AGENT_BASE_IMAGE:-buzz-agent:local}"
PASEO_BASE_IMAGE="${PASEO_BASE_IMAGE:-paseo-daemon:local}"

K3D_BIN="${K3D_BIN:-$(command -v k3d || find /nix/store -maxdepth 3 -name k3d -type f -print -quit 2>/dev/null || true)}"
KUBECTL_BIN="${KUBECTL_BIN:-$(command -v kubectl || find /nix/store -maxdepth 3 -name kubectl -type f -print -quit 2>/dev/null || true)}"
test -x "${K3D_BIN:-}" || { echo "k3d binary not found: ${K3D_BIN}" >&2; exit 1; }
test -x "${KUBECTL_BIN:-}" || { echo "kubectl binary not found: ${KUBECTL_BIN}" >&2; exit 1; }

unset DOCKER_CONTEXT DOCKER_TLS_VERIFY DOCKER_CERT_PATH KUBERNETES_MASTER KUBERNETES_SERVICE_HOST KUBERNETES_SERVICE_PORT
export DOCKER_HOST=unix:///var/run/docker.sock

for base in "$AGENT_BASE_IMAGE" "$PASEO_BASE_IMAGE"; do
  docker image inspect "$base" >/dev/null 2>&1 || {
    echo "Missing base image $base" >&2
    exit 1
  }
done

TMP_DIR="$(mktemp -d /tmp/gk-k3d-handoffs.XXXXXX)"
export KUBECONFIG="${TMP_DIR}/kubeconfig"

SUFFIX="$(cut -c1-8 /proc/sys/kernel/random/uuid)"
CLUSTER="gk-ho-${SUFFIX}"
REG_NAME="gk-hreg-${SUFFIX}"
NODE="k3d-${CLUSTER}-server-0"
CONTEXT="k3d-${CLUSTER}"

K3S_IMAGE="docker.io/rancher/k3s@sha256:3bbeca94f0c61095d6426f42985d54f0d287bdacb24234041df12533a2ce133e"
export K3D_IMAGE_TOOLS="ghcr.io/k3d-io/k3d-tools@sha256:c5ceb2b9e8ff2cf55917b0bee8bc9c54fe1483a16366b734117e2cfac1417bed"
AGENT_SANDBOX_URL="https://github.com/kubernetes-sigs/agent-sandbox/releases/download/v1.0.14/sandbox-with-extensions.yaml"
AGENT_SANDBOX_SHA="7cabe92916d420097f3f540f4b7e8b5bd93fcd38ed9a159e00e8b8a5f9489a40"
AGENT_SANDBOX_CTRL="registry.k8s.io/agent-sandbox/agent-sandbox-controller"
AGENT_SANDBOX_DIGEST="sha256:31d7b52e203f7ee833e7d0050e2ba3a97be88c980387f7128c831798eb0a38d3"
MOTO_IMAGE="motoserver/moto@sha256:800719627036dc38dc699e9f314f624f2c98ac3d8bb754db078cb2698f08ee77"

log() { printf '\n==> [k3d-handoffs] %s\n' "$*"; }
kc() { "${KUBECTL_BIN}" --kubeconfig "${KUBECONFIG}" --context "${CONTEXT}" --request-timeout 120s "$@"; }

CLUSTER_CREATED=0
REG_CREATED=0
IMAGE_TAGS=(gk-relay:e2e gk-agent:e2e gk-paseo:e2e postgres:17-alpine redis:7-alpine moto:5.1.14)

cleanup() {
  local rc=$?
  trap - EXIT ERR
  set +e
  if [[ "$rc" != 0 && "$CLUSTER_CREATED" == 1 ]]; then
    echo "=== HANDOFFS E2E FAILURE DIAGNOSTICS ===" >&2
    kc get pods -A -o wide >&2 || true
    kc get sandboxes,pods,events -n buzz-agent-staging-dev1 >&2 || true
    for ns in buzz-relay buzz-sandbox-manager buzz-paseo buzz-agent-staging-dev1; do
      echo "--- logs ($ns) ---" >&2
      for pod in $(kc get pods -n "$ns" -o jsonpath='{.items[*].metadata.name}' 2>/dev/null); do
        for ctr in $(kc get pod -n "$ns" "$pod" -o jsonpath='{.spec.containers[*].name}' 2>/dev/null); do
          echo "  pod/$pod container/$ctr:" >&2
          kc logs -n "$ns" "$pod" -c "$ctr" --tail=80 >&2 || true
        done
      done
    done
  fi
  if [[ "${KEEP_CLUSTER}" == "1" && "$REG_CREATED" == 1 ]]; then
    log "KEEP_CLUSTER=1: cluster=$CLUSTER registry=$REG_NAME KUBECONFIG=$KUBECONFIG images=$PUSH_HOST"
  else
    if [[ "$CLUSTER_CREATED" == 1 ]]; then
      docker stop --timeout 30 "$NODE" >/dev/null 2>&1 || true
      "${K3D_BIN}" cluster delete "$CLUSTER" >/dev/null 2>&1 || true
    fi
    if [[ "$REG_CREATED" == 1 ]]; then
      for tag in "${IMAGE_TAGS[@]}"; do
        docker image rm "$PUSH_HOST/$tag" >/dev/null 2>&1 || true
      done
      "${K3D_BIN}" registry delete "$REG_NAME" >/dev/null 2>&1 || true
    fi
    if [[ "$CLUSTER_CREATED" == 1 ]]; then
      docker network rm --force "$CONTEXT" >/dev/null || true
    fi
    rm -rf -- "$TMP_DIR"
  fi
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

for image in postgres:17-alpine redis:7-alpine "$MOTO_IMAGE"; do
  docker image inspect "$image" >/dev/null 2>&1 || docker pull "$image"
done

API_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
REG_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
PUSH_HOST="127.0.0.1:${REG_PORT}"

log "1/8 Generating ephemeral TLS CA & certs (buzz-relay + mock-forge) and local registry"
mkdir -p "${TMP_DIR}/ca"
openssl req -x509 -newkey rsa:2048 -nodes -days 1 \
  -keyout "${TMP_DIR}/ca.key" -out "${TMP_DIR}/ca/ca.crt" \
  -subj "/CN=Ghost Kitchen K3d Handoffs CA" \
  -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" >/dev/null 2>&1
cp "${TMP_DIR}/ca/ca.crt" "${TMP_DIR}/ca.crt"

cat > "${TMP_DIR}/tls.ext" <<'EOF'
subjectAltName=DNS:buzz-relay.buzz-relay.svc.cluster.local,DNS:mock-forge.buzz-relay.svc.cluster.local,DNS:paseo-relay.buzz-paseo.svc.cluster.local,DNS:localhost,IP:127.0.0.1
extendedKeyUsage=serverAuth
EOF
openssl req -newkey rsa:2048 -nodes \
  -keyout "${TMP_DIR}/server.key" -out "${TMP_DIR}/server.csr" \
  -subj "/CN=buzz-relay.buzz-relay.svc.cluster.local" >/dev/null 2>&1
openssl x509 -req -in "${TMP_DIR}/server.csr" \
  -CA "${TMP_DIR}/ca.crt" -CAkey "${TMP_DIR}/ca.key" -CAcreateserial \
  -out "${TMP_DIR}/server.crt" -days 1 -extfile "${TMP_DIR}/tls.ext" >/dev/null 2>&1

"${K3D_BIN}" registry create "${REG_NAME}" --port "127.0.0.1:${REG_PORT}" >/dev/null
REG_HOST="k3d-${REG_NAME}:${REG_PORT}"
REG_CREATED=1

if [[ -n "${ORDER_UP_SRC}" ]]; then
  test -f "${ORDER_UP_SRC}/Cargo.toml" || {
    echo "ORDER_UP_SRC does not contain Cargo.toml: ${ORDER_UP_SRC}" >&2
    exit 1
  }
  OU_BUILD_CTX="${ORDER_UP_SRC}"
  OU_SRC_LABEL="${ORDER_UP_SRC}"
else
  OU_BUILD_CTX="${TMP_DIR}/empty-ou"
  mkdir -p "${OU_BUILD_CTX}"
  OU_SRC_LABEL="voltage/images/paseo-daemon/order-up-source.env"
fi

log "2/8 Building local Ghost Kitchen + Order Up images (order-up-src=${OU_SRC_LABEL})"
for target in gk-relay gk-agent gk-paseo; do
  DOCKER_BUILDKIT=1 docker build \
    -f "${SCRIPT_DIR}/Dockerfile.handoffs" \
    --target "$target" \
    --build-context "e2e-ca=${TMP_DIR}/ca" \
    --build-context "order-up-src=${OU_BUILD_CTX}" \
    --build-arg "AGENT_BASE_IMAGE=${AGENT_BASE_IMAGE}" \
    --build-arg "PASEO_BASE_IMAGE=${PASEO_BASE_IMAGE}" \
    -t "${PUSH_HOST}/${target}:e2e" \
    "${REPO_ROOT}"
  docker push -q "${PUSH_HOST}/${target}:e2e"
done

digest_of() {
  docker image inspect --format '{{index .RepoDigests 0}}' "${PUSH_HOST}/$1:e2e" | awk -F'@' '{print $2}'
}
RELAY_IMAGE="${REG_HOST}/gk-relay@$(digest_of gk-relay)"
AGENT_IMAGE="${REG_HOST}/gk-agent@$(digest_of gk-agent)"
PASEO_IMAGE="${REG_HOST}/gk-paseo@$(digest_of gk-paseo)"

log "3/8 Starting disposable k3d cluster ${CLUSTER} + agent-sandbox v1.0.14"
curl -fsSL --max-time 45 "${AGENT_SANDBOX_URL}" -o "${TMP_DIR}/agent-sandbox.yaml"
printf '%s  %s\n' "${AGENT_SANDBOX_SHA}" "${TMP_DIR}/agent-sandbox.yaml" | sha256sum -c - >/dev/null
sed "s|image: ${AGENT_SANDBOX_CTRL}:v1.0.14$|image: ${AGENT_SANDBOX_CTRL}@${AGENT_SANDBOX_DIGEST}|" \
  "${TMP_DIR}/agent-sandbox.yaml" > "${TMP_DIR}/agent-sandbox-pinned.yaml"

"${K3D_BIN}" cluster create "${CLUSTER}" \
  --image "${K3S_IMAGE}" \
  --servers 1 --agents 0 --servers-memory 6g \
  --api-port "127.0.0.1:${API_PORT}" --no-lb \
  --registry-use "k3d-${REG_NAME}:${REG_PORT}" \
  --kubeconfig-update-default=false --kubeconfig-switch-context=false \
  --k3s-arg '--disable=traefik,servicelb,metrics-server@server:0' \
  --wait=false --timeout 120s
CLUSTER_CREATED=1

curl -ksS --retry 15 --retry-max-time 100 --retry-all-errors --connect-timeout 3 --max-time 6 \
  "https://127.0.0.1:${API_PORT}/readyz" -o /dev/null
"${K3D_BIN}" kubeconfig get "${CLUSTER}" > "${KUBECONFIG}"
kc wait --for=create "node/${NODE}" --timeout=60s >/dev/null
kc wait --for=condition=Ready "node/${NODE}" --timeout=120s >/dev/null

kc apply --server-side -f "${TMP_DIR}/agent-sandbox-pinned.yaml" >/dev/null
kc wait --for=condition=Established --timeout=45s \
  crd/{sandboxclaims.extensions,sandboxes,sandboxtemplates.extensions,sandboxwarmpools.extensions}.agents.x-k8s.io >/dev/null
kc -n agent-sandbox-system rollout status deployment/agent-sandbox-controller --timeout=120s >/dev/null

docker tag postgres:17-alpine "${PUSH_HOST}/postgres:17-alpine" && docker push -q "${PUSH_HOST}/postgres:17-alpine"
docker tag redis:7-alpine "${PUSH_HOST}/redis:7-alpine" && docker push -q "${PUSH_HOST}/redis:7-alpine"
docker tag "${MOTO_IMAGE}" "${PUSH_HOST}/moto:5.1.14" && docker push -q "${PUSH_HOST}/moto:5.1.14"
PG_K3D_IMAGE="${REG_HOST}/postgres:17-alpine"
REDIS_K3D_IMAGE="${REG_HOST}/redis:7-alpine"
MOTO_K3D_IMAGE="${REG_HOST}/moto:5.1.14"

log "4/8 Generating identities (owner, manager, controller, brokkr, tyr, sindri) and tokens"
gen_key() {
  local sk_hex pub_json pub_hex nsec
  sk_hex="$(openssl rand -hex 32)"
  pub_json="$(docker run --rm -e "BUZZ_PRIVATE_KEY=${sk_hex}" --entrypoint /usr/local/bin/buzz "${PUSH_HOST}/gk-relay:e2e" paseo identity)"
  pub_hex="$(jq -r '.pubkey' <<<"$pub_json")"
  nsec="$(python3 - "${sk_hex}" <<'PY'
import sys
CHARSET = "qpzry9x8gf2tvdw0s3jn54khce6mua7l"
def polymod(values):
    GEN = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3]
    chk = 1
    for v in values:
        b = chk >> 25
        chk = ((chk & 0x1ffffff) << 5) ^ v
        for i in range(5):
            chk ^= GEN[i] if ((b >> i) & 1) else 0
    return chk
def hrp_expand(hrp):
    return [ord(x) >> 5 for x in hrp] + [0] + [ord(x) & 31 for x in hrp]
def convertbits(data, frombits, tobits):
    acc = bits = 0
    ret = []
    maxv = (1 << tobits) - 1
    for value in data:
        acc = (acc << frombits) | value
        bits += frombits
        while bits >= tobits:
            bits -= tobits
            ret.append((acc >> bits) & maxv)
    if bits:
        ret.append((acc << (tobits - bits)) & maxv)
    return ret
raw = bytes.fromhex(sys.argv[1])
data = convertbits(raw, 8, 5)
pm = polymod(hrp_expand("nsec") + data + [0]*6) ^ 1
chk = [(pm >> 5 * (5 - i)) & 31 for i in range(6)]
print("nsec1" + "".join(CHARSET[d] for d in data + chk))
PY
)"
  printf '{"secret_key_hex":"%s","nsec":"%s","pubkey":"%s"}\n' "${sk_hex}" "${nsec}" "${pub_hex}"
}

OWNER_JSON="$(gen_key)"
MANAGER_JSON="$(gen_key)"
CTRL_JSON="$(gen_key)"
BROKKR_JSON="$(gen_key)"
TYR_JSON="$(gen_key)"
SINDRI_JSON="$(gen_key)"
ALICE_JSON="$(gen_key)"
BOB_JSON="$(gen_key)"
CHARLIE_JSON="$(gen_key)"

OWNER_SECRET_HEX="$(jq -r '.secret_key_hex' <<<"$OWNER_JSON")"
OWNER_HEX="$(jq -r '.pubkey' <<<"$OWNER_JSON")"
MANAGER_NSEC="$(jq -r '.nsec' <<<"$MANAGER_JSON")"
MANAGER_HEX="$(jq -r '.pubkey' <<<"$MANAGER_JSON")"
CTRL_NSEC="$(jq -r '.nsec' <<<"$CTRL_JSON")"
CTRL_HEX="$(jq -r '.pubkey' <<<"$CTRL_JSON")"

BROKKR_NSEC="$(jq -r '.nsec' <<<"$BROKKR_JSON")"
BROKKR_HEX="$(jq -r '.pubkey' <<<"$BROKKR_JSON")"
TYR_NSEC="$(jq -r '.nsec' <<<"$TYR_JSON")"
TYR_HEX="$(jq -r '.pubkey' <<<"$TYR_JSON")"
SINDRI_NSEC="$(jq -r '.nsec' <<<"$SINDRI_JSON")"
SINDRI_HEX="$(jq -r '.pubkey' <<<"$SINDRI_JSON")"
ALICE_NSEC="$(jq -r '.nsec' <<<"$ALICE_JSON")"
ALICE_HEX="$(jq -r '.pubkey' <<<"$ALICE_JSON")"
BOB_NSEC="$(jq -r '.nsec' <<<"$BOB_JSON")"
BOB_HEX="$(jq -r '.pubkey' <<<"$BOB_JSON")"
CHARLIE_NSEC="$(jq -r '.nsec' <<<"$CHARLIE_JSON")"
CHARLIE_HEX="$(jq -r '.pubkey' <<<"$CHARLIE_JSON")"

RELAY_SECRET_HEX="$(openssl rand -hex 32)"
JOBS_BEARER_TOKEN="$(openssl rand -hex 32)"
ORIGIN_HMAC_SECRET="$(openssl rand -hex 32)"

BROKKR_AUTH_TAG="$(docker run --rm --entrypoint /usr/local/bin/compute_auth_tag "${PUSH_HOST}/gk-relay:e2e" "${OWNER_SECRET_HEX}" "${BROKKR_HEX}")"
TYR_AUTH_TAG="$(docker run --rm --entrypoint /usr/local/bin/compute_auth_tag "${PUSH_HOST}/gk-relay:e2e" "${OWNER_SECRET_HEX}" "${TYR_HEX}")"
SINDRI_AUTH_TAG="$(docker run --rm --entrypoint /usr/local/bin/compute_auth_tag "${PUSH_HOST}/gk-relay:e2e" "${OWNER_SECRET_HEX}" "${SINDRI_HEX}")"
ALICE_AUTH_TAG="$(docker run --rm --entrypoint /usr/local/bin/compute_auth_tag "${PUSH_HOST}/gk-relay:e2e" "${OWNER_SECRET_HEX}" "${ALICE_HEX}")"
BOB_AUTH_TAG="$(docker run --rm --entrypoint /usr/local/bin/compute_auth_tag "${PUSH_HOST}/gk-relay:e2e" "${OWNER_SECRET_HEX}" "${BOB_HEX}")"
CHARLIE_AUTH_TAG="$(docker run --rm --entrypoint /usr/local/bin/compute_auth_tag "${PUSH_HOST}/gk-relay:e2e" "${OWNER_SECRET_HEX}" "${CHARLIE_HEX}")"

PASEO_KEYPAIR_JSON="$(node -e '
const crypto = require("node:crypto");
const { publicKey, privateKey } = crypto.generateKeyPairSync("x25519");
const pub = publicKey.export({ type: "spki", format: "der" }).subarray(-32);
const sec = privateKey.export({ type: "pkcs8", format: "der" }).subarray(-32);
console.log(JSON.stringify({ v: 2, publicKeyB64: pub.toString("base64"), secretKeyB64: sec.toString("base64") }));
')"

ssh-keygen -q -t ed25519 -N '' -C 'k3d-handoffs-agent' -f "${TMP_DIR}/agent-signing-key"

log "5/8 Deploying namespaces, Moto, Postgres, Redis, buzz-relay, and mock-forge"
for ns in buzz-relay buzz-sandbox-manager buzz-paseo buzz-agent-staging-dev1; do
  kc apply -f - >/dev/null <<EOF
apiVersion: v1
kind: Namespace
metadata:
  name: ${ns}
  labels:
    pod-security.kubernetes.io/enforce: restricted
    pod-security.kubernetes.io/audit: restricted
    pod-security.kubernetes.io/warn: restricted
EOF
  kc -n "${ns}" create configmap e2e-ca --from-file=ca.crt="${TMP_DIR}/ca.crt" --dry-run=client -o yaml | kc apply -f - >/dev/null
done

kc -n buzz-relay create secret tls relay-tls \
  --cert="${TMP_DIR}/server.crt" --key="${TMP_DIR}/server.key" \
  --dry-run=client -o yaml | kc apply -f - >/dev/null

# Deploy Moto
kc apply -f - >/dev/null <<EOF
apiVersion: apps/v1
kind: Deployment
metadata: { name: moto, namespace: buzz-sandbox-manager }
spec:
  replicas: 1
  selector: { matchLabels: { app: moto } }
  template:
    metadata: { labels: { app: moto } }
    spec:
      automountServiceAccountToken: false
      enableServiceLinks: false
      securityContext: { runAsNonRoot: true, runAsUser: 1000, runAsGroup: 1000, seccompProfile: { type: RuntimeDefault } }
      containers:
        - name: moto
          image: ${MOTO_K3D_IMAGE}
          env: [{ name: MOTO_PORT, value: "5000" }]
          ports: [{ containerPort: 5000 }]
          securityContext: { allowPrivilegeEscalation: false, capabilities: { drop: ["ALL"] } }
---
apiVersion: v1
kind: Service
metadata: { name: moto, namespace: buzz-sandbox-manager }
spec:
  selector: { app: moto }
  ports: [{ port: 5000, targetPort: 5000 }]
EOF
kc -n buzz-sandbox-manager rollout status deployment/moto --timeout=90s >/dev/null

PROFILE_JSON="$(python3 - "${OWNER_HEX}" "${TMP_DIR}/agent-signing-key" <<'PY'
import json, sys
from pathlib import Path
owner, key_path = sys.argv[1], Path(sys.argv[2])
profile = {
    "version": 1,
    "developer": "dev1",
    "owner_pubkey": owner,
    "git": {"name": "K3d E2E Dev", "email": "dev1@example.invalid", "ssh_signing_key": key_path.read_text()},
    "github": {"login": "k3d-e2e-dev", "token": "synthetic-e2e-github-token"},
    "via": {"profile": '[providers.fixture]\ntype="fixture"\n[services.fixture]\nprovider="fixture"\n', "op_token": "synthetic-e2e-op-token"},
    "models": {"anthropic_api_key": "synthetic-e2e-anthropic-key"},
}
print(json.dumps(profile))
PY
)"
kc -n buzz-sandbox-manager create secret generic seed-profile-data \
  --from-literal=profile.json="${PROFILE_JSON}" --dry-run=client -o yaml | kc apply -f - >/dev/null

kc apply -f - >/dev/null <<EOF
apiVersion: batch/v1
kind: Job
metadata: { name: seed-moto, namespace: buzz-sandbox-manager }
spec:
  backoffLimit: 3
  template:
    spec:
      restartPolicy: Never
      automountServiceAccountToken: false
      securityContext: { runAsNonRoot: true, runAsUser: 10001, runAsGroup: 10001, seccompProfile: { type: RuntimeDefault } }
      containers:
        - name: seed
          image: ${AGENT_IMAGE}
          command: ["python3", "-c"]
          args:
            - |
              import json, subprocess, time
              for _ in range(30):
                if subprocess.run(["aws", "secretsmanager", "list-secrets"], capture_output=True).returncode == 0: break
                time.sleep(1)
              for bucket in ("buzz-media", "buzz-checkpoints"):
                subprocess.run(["aws", "s3api", "create-bucket", "--bucket", bucket, "--create-bucket-configuration", "LocationConstraint=us-west-2"], check=True)
              out = subprocess.check_output(["aws", "secretsmanager", "create-secret", "--name", "voltage/staging/agents/dev1/profile", "--secret-string", "file:///seed/profile.json"], text=True)
              print("PROFILE_ARN=" + json.loads(out)["ARN"])
          env:
            - { name: AWS_ENDPOINT_URL, value: "http://moto.buzz-sandbox-manager.svc.cluster.local:5000" }
            - { name: AWS_ACCESS_KEY_ID, value: "testing" }
            - { name: AWS_SECRET_ACCESS_KEY, value: "testing" }
            - { name: AWS_DEFAULT_REGION, value: "us-west-2" }
            - { name: AWS_EC2_METADATA_DISABLED, value: "true" }
          securityContext: { allowPrivilegeEscalation: false, capabilities: { drop: ["ALL"] } }
          volumeMounts: [{ name: seed, mountPath: /seed, readOnly: true }]
      volumes: [{ name: seed, secret: { secretName: seed-profile-data } }]
EOF
kc -n buzz-sandbox-manager wait --for=condition=Complete job/seed-moto --timeout=240s >/dev/null
PROFILE_ARN="$(kc -n buzz-sandbox-manager logs job/seed-moto | sed -n 's/^PROFILE_ARN=//p' | tail -n 1)"

RELAY_URL="wss://buzz-relay.buzz-relay.svc.cluster.local:8443"
FORGE_URL="https://mock-forge.buzz-relay.svc.cluster.local:8443"

# Deploy Postgres, Redis, buzz-relay, and mock-forge
kc apply -f - >/dev/null <<EOF
apiVersion: apps/v1
kind: Deployment
metadata: { name: postgres, namespace: buzz-relay }
spec:
  replicas: 1
  selector: { matchLabels: { app: postgres } }
  template:
    metadata: { labels: { app: postgres } }
    spec:
      automountServiceAccountToken: false
      enableServiceLinks: false
      securityContext: { runAsNonRoot: true, runAsUser: 70, runAsGroup: 70, fsGroup: 70, seccompProfile: { type: RuntimeDefault } }
      containers:
        - name: postgres
          image: ${PG_K3D_IMAGE}
          env:
            - { name: POSTGRES_DB, value: buzz }
            - { name: POSTGRES_USER, value: buzz }
            - { name: POSTGRES_PASSWORD, value: buzz_e2e_pw }
            - { name: PGDATA, value: /var/lib/postgresql/data/pgdata }
          ports: [{ containerPort: 5432 }]
          readinessProbe: { exec: { command: ["pg_isready", "-U", "buzz", "-d", "buzz"] }, periodSeconds: 3 }
          securityContext: { allowPrivilegeEscalation: false, capabilities: { drop: ["ALL"] } }
          volumeMounts: [{ name: pgdata, mountPath: /var/lib/postgresql/data }, { name: run, mountPath: /var/run/postgresql }]
      volumes: [{ name: pgdata, emptyDir: {} }, { name: run, emptyDir: {} }]
---
apiVersion: v1
kind: Service
metadata: { name: postgres, namespace: buzz-relay }
spec: { selector: { app: postgres }, ports: [{ port: 5432, targetPort: 5432 }] }
---
apiVersion: apps/v1
kind: Deployment
metadata: { name: redis, namespace: buzz-relay }
spec:
  replicas: 1
  selector: { matchLabels: { app: redis } }
  template:
    metadata: { labels: { app: redis } }
    spec:
      automountServiceAccountToken: false
      enableServiceLinks: false
      securityContext: { runAsNonRoot: true, runAsUser: 999, runAsGroup: 999, seccompProfile: { type: RuntimeDefault } }
      containers:
        - name: redis
          image: ${REDIS_K3D_IMAGE}
          args: ["redis-server", "--save", "", "--appendonly", "no"]
          ports: [{ containerPort: 6379 }]
          securityContext: { allowPrivilegeEscalation: false, capabilities: { drop: ["ALL"] } }
---
apiVersion: v1
kind: Service
metadata: { name: redis, namespace: buzz-relay }
spec: { selector: { app: redis }, ports: [{ port: 6379, targetPort: 6379 }] }
---
apiVersion: apps/v1
kind: Deployment
metadata: { name: buzz-relay, namespace: buzz-relay }
spec:
  replicas: 1
  selector: { matchLabels: { app: buzz-relay } }
  template:
    metadata: { labels: { app: buzz-relay } }
    spec:
      automountServiceAccountToken: false
      enableServiceLinks: false
      securityContext: { runAsNonRoot: true, runAsUser: 10001, runAsGroup: 10001, fsGroup: 10001, seccompProfile: { type: RuntimeDefault } }
      containers:
        - name: buzz-relay
          image: ${RELAY_IMAGE}
          command: ["/usr/local/bin/buzz-relay"]
          env:
            - { name: BUZZ_BIND_ADDR, value: "127.0.0.1:3000" }
            - { name: BUZZ_HEALTH_PORT, value: "8080" }
            - { name: DATABASE_URL, value: "postgres://buzz:buzz_e2e_pw@postgres:5432/buzz" }
            - { name: REDIS_URL, value: "redis://redis:6379" }
            - { name: BUZZ_AUTO_MIGRATE, value: "true" }
            - { name: BUZZ_S3_ENDPOINT, value: "http://moto.buzz-sandbox-manager.svc.cluster.local:5000" }
            - { name: BUZZ_S3_ADDRESSING_STYLE, value: "path" }
            - { name: BUZZ_S3_ACCESS_KEY, value: "testing" }
            - { name: BUZZ_S3_SECRET_KEY, value: "testing" }
            - { name: BUZZ_S3_BUCKET, value: "buzz-media" }
            - { name: BUZZ_S3_REGION, value: "us-west-2" }
            - { name: BUZZ_GIT_REPO_PATH, value: "/data/git" }
            - { name: BUZZ_GIT_CONFORMANCE_PROBE, value: "false" }
            - { name: BUZZ_ADMIN_PUBKEYS, value: "${OWNER_HEX}" }
            - { name: BUZZ_RELAY_PRIVATE_KEY, value: "${RELAY_SECRET_HEX}" }
            - { name: RELAY_URL, value: "${RELAY_URL}" }
            - { name: BUZZ_RELAY_URL, value: "${RELAY_URL}" }
            - { name: BUZZ_SANDBOX_MANAGER_PUBKEY, value: "${MANAGER_HEX}" }
            - { name: RUST_LOG, value: "info,buzz_relay=info" }
          ports: [{ containerPort: 8080, name: health }]
          readinessProbe: { httpGet: { path: /_readiness, port: 8080 }, periodSeconds: 3 }
          securityContext: { allowPrivilegeEscalation: false, capabilities: { drop: ["ALL"] } }
          volumeMounts: [{ name: git-data, mountPath: /data/git }, { name: ca, mountPath: /etc/e2e-ca, readOnly: true }]
        - name: tls-proxy
          image: ${RELAY_IMAGE}
          command: ["/usr/local/bin/tls-proxy.py"]
          env:
            - { name: TLS_LISTEN_PORT, value: "8443" }
            - { name: TLS_TARGET_HOST, value: "127.0.0.1" }
            - { name: TLS_TARGET_PORT, value: "3000" }
            - { name: TLS_CERT_FILE, value: "/tls/tls.crt" }
            - { name: TLS_KEY_FILE, value: "/tls/tls.key" }
          ports: [{ containerPort: 8443, name: wss }]
          securityContext: { allowPrivilegeEscalation: false, capabilities: { drop: ["ALL"] } }
          volumeMounts: [{ name: tls, mountPath: /tls, readOnly: true }]
      volumes:
        - { name: git-data, emptyDir: {} }
        - { name: tls, secret: { secretName: relay-tls } }
        - { name: ca, configMap: { name: e2e-ca } }
---
apiVersion: v1
kind: Service
metadata: { name: buzz-relay, namespace: buzz-relay }
spec:
  selector: { app: buzz-relay }
  ports: [{ name: wss, port: 8443, targetPort: 8443 }, { name: health, port: 8080, targetPort: 8080 }]
---
apiVersion: apps/v1
kind: Deployment
metadata: { name: mock-forge, namespace: buzz-relay }
spec:
  replicas: 1
  selector: { matchLabels: { app: mock-forge } }
  template:
    metadata: { labels: { app: mock-forge } }
    spec:
      automountServiceAccountToken: false
      enableServiceLinks: false
      securityContext: { runAsNonRoot: true, runAsUser: 10001, runAsGroup: 10001, seccompProfile: { type: RuntimeDefault } }
      containers:
        - name: mock-forge
          image: ${RELAY_IMAGE}
          command: ["/usr/local/bin/mock-forge.py"]
          env:
            - { name: MOCK_FORGE_PORT, value: "8443" }
            - { name: MOCK_FORGE_DATA, value: "/tmp/mock-forge" }
            - { name: TLS_CERT_FILE, value: "/tls/tls.crt" }
            - { name: TLS_KEY_FILE, value: "/tls/tls.key" }
          ports: [{ containerPort: 8443, name: https }]
          securityContext: { allowPrivilegeEscalation: false, capabilities: { drop: ["ALL"] } }
          volumeMounts: [{ name: tls, mountPath: /tls, readOnly: true }, { name: data, mountPath: /tmp/mock-forge }]
      volumes: [{ name: tls, secret: { secretName: relay-tls } }, { name: data, emptyDir: {} }]
---
apiVersion: v1
kind: Service
metadata: { name: mock-forge, namespace: buzz-relay }
spec:
  selector: { app: mock-forge }
  ports: [{ name: https, port: 8443, targetPort: 8443 }]
EOF

kc -n buzz-relay rollout status deployment/postgres --timeout=90s >/dev/null
kc -n buzz-relay rollout status deployment/redis --timeout=90s >/dev/null
kc -n buzz-relay rollout status deployment/buzz-relay --timeout=120s >/dev/null
kc -n buzz-relay rollout status deployment/mock-forge --timeout=90s >/dev/null

# Seed buzz-relay members, channel, and kind:30177 listings for brokkr, tyr, sindri
PG_POD="$(kc -n buzz-relay get pods -l app=postgres -o jsonpath='{.items[0].metadata.name}')"
kc -n buzz-relay exec -i "${PG_POD}" -- psql -U buzz -d buzz -v ON_ERROR_STOP=1 <<SQL >/dev/null
INSERT INTO communities (host) VALUES ('buzz-relay.buzz-relay.svc.cluster.local:8443')
  ON CONFLICT (lower(host)) DO NOTHING;
DO \$\$
DECLARE cid uuid;
BEGIN
  SELECT id INTO cid FROM communities WHERE lower(host) = 'buzz-relay.buzz-relay.svc.cluster.local:8443';
  INSERT INTO relay_members (community_id, pubkey, role)
  VALUES
    (cid, '${OWNER_HEX}', 'owner'),
    (cid, '${MANAGER_HEX}', 'admin'),
    (cid, '${CTRL_HEX}', 'member'),
    (cid, '${BROKKR_HEX}', 'member'),
    (cid, '${TYR_HEX}', 'member'),
    (cid, '${SINDRI_HEX}', 'member'),
    (cid, '${ALICE_HEX}', 'member'),
    (cid, '${BOB_HEX}', 'member'),
    (cid, '${CHARLIE_HEX}', 'member')
  ON CONFLICT DO NOTHING;
END \$\$;
SQL

RELAY_POD="$(kc -n buzz-relay get pods -l app=buzz-relay -o jsonpath='{.items[0].metadata.name}')"
RELAY_HTTP_URL="https://buzz-relay.buzz-relay.svc.cluster.local:8443"
CHANNEL_CREATE_OUT="$(kc -n buzz-relay exec "${RELAY_POD}" -c buzz-relay -- \
  env SSL_CERT_FILE=/etc/e2e-ca/ca.crt BUZZ_RELAY_URL="${RELAY_HTTP_URL}" BUZZ_PRIVATE_KEY="${OWNER_SECRET_HEX}" \
  /usr/local/bin/buzz channels create --name k3d-handoffs --type stream --visibility open)"
CHANNEL_ID="$(jq -r '.channel_id // .id // empty' <<<"${CHANNEL_CREATE_OUT}")"
for member_pk in "${MANAGER_HEX}" "${CTRL_HEX}" "${BROKKR_HEX}" "${TYR_HEX}" "${SINDRI_HEX}" "${ALICE_HEX}" "${BOB_HEX}" "${CHARLIE_HEX}"; do
  kc -n buzz-relay exec "${RELAY_POD}" -c buzz-relay -- \
    env SSL_CERT_FILE=/etc/e2e-ca/ca.crt BUZZ_RELAY_URL="${RELAY_HTTP_URL}" BUZZ_PRIVATE_KEY="${OWNER_SECRET_HEX}" \
    /usr/local/bin/buzz channels add-member --channel "${CHANNEL_ID}" --pubkey "${member_pk}" --role member >/dev/null
done
for pair in \
  "brokkr:${BROKKR_HEX}" \
  "tyr:${TYR_HEX}" \
  "sindri:${SINDRI_HEX}" \
  "alice:${ALICE_HEX}" \
  "bob:${BOB_HEX}" \
  "charlie:${CHARLIE_HEX}"; do
  p_name="${pair%%:*}"
  p_pk="${pair#*:}"
  kc -n buzz-relay exec "${RELAY_POD}" -c buzz-relay -- \
    env SSL_CERT_FILE=/etc/e2e-ca/ca.crt \
    /usr/local/bin/e2e-publish-listing "${RELAY_URL}" "${OWNER_SECRET_HEX}" "${p_pk}" "${p_name}" >/dev/null
done
log "Seeded channel ${CHANNEL_ID} and 6 named agent personas (brokkr, tyr, sindri, alice, bob, charlie)"

log "6/8 Registering work-accounts + mobile-launch Secrets and deploying buzz-sandbox-reaper serve (--jobs-listen) + reconcile"
GEMINI_ACCOUNT_ID="wa_aaaaaaaaaaaaaaaaaaaaaaaaaa"
WORK_ACCOUNTS_SECRET_NAME="$(python3 - "${OWNER_HEX}" <<'PY'
import hashlib, sys
print("buzz-work-accounts-" + hashlib.sha256(f"work-accounts\n{sys.argv[1]}".encode()).hexdigest()[:40])
PY
)"
WORK_ACCOUNTS_JSON="$(python3 - "${OWNER_HEX}" "${GEMINI_ACCOUNT_ID}" <<'PY'
import base64, json, sys
owner, acc_id = sys.argv[1:3]
signin = base64.b64encode(json.dumps({
    "token": {"access_token": "synthetic-k3d-gemini-token", "token_type": "Bearer"},
    "id_token_email": "dev1@voltage.cloud",
    "auth_method": "consumer",
}).encode("utf-8")).decode("ascii")
print(json.dumps({
    "version": 1,
    "owner": owner,
    "accounts": [{
        "id": acc_id,
        "provider": "gemini",
        "alias": "K3d Gemini Pool",
        "org": "voltage.cloud",
        "status": "ready",
        "created_at": 1700000000,
        "gemini_login": signin,
    }],
}))
PY
)"
kc -n buzz-agent-staging-dev1 create secret generic "${WORK_ACCOUNTS_SECRET_NAME}" \
  --from-literal=accounts.json="${WORK_ACCOUNTS_JSON}" --dry-run=client -o yaml \
  | kc label --local -f - "buzz.voltage.cloud/work-accounts=v1" -o yaml \
  | kc apply -f - >/dev/null

register_agent() {
  local persona="$1" hex="$2" nsec="$3" auth_tag="$4" routed="${5:-v1}"
  local name json label_ver
  name="$(python3 - "${OWNER_HEX}" "${hex}" "${RELAY_URL}" <<'PY'
import hashlib, sys
print("buzz-mobile-launch-" + hashlib.sha256(f"{sys.argv[1]}\n{sys.argv[2]}\n{sys.argv[3]}".encode()).hexdigest()[:40])
PY
)"
  label_ver="${routed}"
  json="$(python3 - "${OWNER_HEX}" "${hex}" "${nsec}" "${RELAY_URL}" "${auth_tag}" "${persona}" "${FORGE_URL}" "${routed}" "${GEMINI_ACCOUNT_ID}" <<'PY'
import json, sys
owner, agent, nsec, relay, auth_tag, persona, forge_url, routed, acc_id = sys.argv[1:10]
reg = {
    "version": 2 if routed == "v2" else 1,
    "owner": owner, "agent": agent, "relay": relay,
    "payload": {
        "relay_url": relay, "private_key_nsec": nsec, "auth_tag": auth_tag,
        "launch": {
            "command": "fixture-worker-adapter", "args": [], "owner_pubkey": owner,
            "policy_env": {"BUZZ_ACP_RELAY_OBSERVER": "true", "BUZZ_ACP_SESSION_POLICY": "thread"},
            "env": {
                "FIXTURE_PERSONA": persona,
                "GIT_AUTHOR_NAME": persona,
                "MOCK_FORGE_URL": forge_url,
                "AWS_ENDPOINT_URL": "http://moto.buzz-sandbox-manager.svc.cluster.local:5000",
                "AWS_ACCESS_KEY_ID": "testing", "AWS_SECRET_ACCESS_KEY": "testing",
                "AWS_DEFAULT_REGION": "us-west-2", "AWS_EC2_METADATA_DISABLED": "true",
                "SSL_CERT_FILE": "/etc/ssl/certs/ca-certificates.crt",
            },
        },
    },
}
if routed == "v2":
    reg["routes"] = [{"account": acc_id, "provider": "gemini"}]
print(json.dumps(reg))
PY
)"
  kc -n buzz-agent-staging-dev1 create secret generic "${name}" \
    --from-literal=launch.json="${json}" --dry-run=client -o yaml \
    | kc label --local -f - "buzz.voltage.cloud/mobile-launch=${label_ver}" -o yaml \
    | kc apply -f - >/dev/null
}
register_agent brokkr "${BROKKR_HEX}" "${BROKKR_NSEC}" "${BROKKR_AUTH_TAG}" v1
register_agent tyr "${TYR_HEX}" "${TYR_NSEC}" "${TYR_AUTH_TAG}" v1
register_agent sindri "${SINDRI_HEX}" "${SINDRI_NSEC}" "${SINDRI_AUTH_TAG}" v1
register_agent alice "${ALICE_HEX}" "${ALICE_NSEC}" "${ALICE_AUTH_TAG}" v2
register_agent bob "${BOB_HEX}" "${BOB_NSEC}" "${BOB_AUTH_TAG}" v2
register_agent charlie "${CHARLIE_HEX}" "${CHARLIE_NSEC}" "${CHARLIE_AUTH_TAG}" v2

MANAGER_CONFIG="$(cat <<JSON
{
  "version": 1,
  "checkpoint_bucket": "buzz-checkpoints",
  "developers": {
    "dev1": {
      "owner_pubkey": "${OWNER_HEX}",
      "namespace": "buzz-agent-staging-dev1",
      "profile_secret_arn": "${PROFILE_ARN}",
      "job_controller_pubkey": "${CTRL_HEX}"
    }
  }
}
JSON
)"
REAPER_CONFIG="$(cat <<JSON
{
  "version": 1,
  "checkpoint_bucket": "buzz-checkpoints",
  "checkpoint_region": "us-west-2",
  "namespaces": {
    "buzz-agent-staging-dev1": {
      "developer": "dev1",
      "owner_pubkey": "${OWNER_HEX}",
      "checkpoint_prefix": "dev1/"
    }
  }
}
JSON
)"
PROVIDER_DEFAULTS="$(cat <<JSON
{
  "image": "${AGENT_IMAGE}",
  "cpu_request": "25m",
  "memory_request": "64Mi",
  "cpu_limit": "1",
  "memory_limit": "512Mi",
  "pod_options": {
    "tool_isolation": true,
    "enable_subagents": false,
    "active_deadline_seconds": 3600
  }
}
JSON
)"

kc -n buzz-sandbox-manager create configmap sandbox-manager-config --from-literal=config.json="${MANAGER_CONFIG}" --dry-run=client -o yaml | kc apply -f - >/dev/null
kc -n buzz-sandbox-manager create configmap sandbox-reaper-config --from-literal=config.json="${REAPER_CONFIG}" --dry-run=client -o yaml | kc apply -f - >/dev/null
kc -n buzz-sandbox-manager create secret generic sandbox-manager-key --from-literal=private-key="${MANAGER_NSEC}" --dry-run=client -o yaml | kc apply -f - >/dev/null
kc -n buzz-sandbox-manager create secret generic sandbox-jobs-token --from-literal=token="${JOBS_BEARER_TOKEN}" --dry-run=client -o yaml | kc apply -f - >/dev/null

kc apply -f - >/dev/null <<EOF
apiVersion: v1
kind: ServiceAccount
metadata: { name: sandbox-manager, namespace: buzz-sandbox-manager }
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata: { name: sandbox-manager-dev1, namespace: buzz-agent-staging-dev1 }
rules:
  - apiGroups: ["agents.x-k8s.io"]
    resources: ["sandboxes"]
    verbs: ["get", "list", "watch", "create", "update", "patch", "delete"]
  - apiGroups: [""]
    resources: ["pods", "pods/log", "secrets", "events"]
    verbs: ["get", "list", "watch", "create", "update", "patch", "delete"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata: { name: sandbox-manager-ns-read }
rules:
  - apiGroups: [""]
    resources: ["namespaces"]
    resourceNames: ["buzz-agent-staging-dev1"]
    verbs: ["get"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata: { name: sandbox-manager-ns-read }
subjects: [{ kind: ServiceAccount, name: sandbox-manager, namespace: buzz-sandbox-manager }]
roleRef: { apiGroup: rbac.authorization.k8s.io, kind: ClusterRole, name: sandbox-manager-ns-read }
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata: { name: sandbox-manager-dev1, namespace: buzz-agent-staging-dev1 }
subjects: [{ kind: ServiceAccount, name: sandbox-manager, namespace: buzz-sandbox-manager }]
roleRef: { apiGroup: rbac.authorization.k8s.io, kind: Role, name: sandbox-manager-dev1 }
---
apiVersion: apps/v1
kind: Deployment
metadata: { name: buzz-sandbox-manager, namespace: buzz-sandbox-manager }
spec:
  replicas: 1
  selector: { matchLabels: { app: buzz-sandbox-manager } }
  template:
    metadata: { labels: { app: buzz-sandbox-manager } }
    spec:
      serviceAccountName: sandbox-manager
      enableServiceLinks: false
      securityContext: { runAsNonRoot: true, runAsUser: 10001, runAsGroup: 10001, fsGroup: 10001, seccompProfile: { type: RuntimeDefault } }
      containers:
        - name: manager
          image: ${RELAY_IMAGE}
          command: ["/usr/local/bin/buzz-sandbox-reaper", "serve"]
          env:
            - { name: BUZZ_SANDBOX_MANAGER_CONFIG, value: "/etc/buzz-sandbox-manager/config.json" }
            - { name: BUZZ_RELAY_URL, value: "${RELAY_URL}" }
            - { name: BUZZ_PRIVATE_KEY_FILE, value: "/var/run/secrets/manager/private-key" }
            - { name: BUZZ_SANDBOX_PROVIDER_CONFIG, value: '${PROVIDER_DEFAULTS}' }
            - { name: BUZZ_SANDBOX_MENTION_LAUNCH, value: "true" }
            - { name: BUZZ_SANDBOX_JOBS_LISTEN, value: "0.0.0.0:9191" }
            - { name: BUZZ_SANDBOX_JOBS_TOKEN_FILE, value: "/var/run/secrets/jobs/token" }
            - { name: SSL_CERT_FILE, value: "/etc/e2e-ca/ca.crt" }
            - { name: AWS_ENDPOINT_URL, value: "http://moto.buzz-sandbox-manager.svc.cluster.local:5000" }
            - { name: AWS_ACCESS_KEY_ID, value: "testing" }
            - { name: AWS_SECRET_ACCESS_KEY, value: "testing" }
            - { name: AWS_DEFAULT_REGION, value: "us-west-2" }
            - { name: AWS_EC2_METADATA_DISABLED, value: "true" }
            - { name: RUST_LOG, value: "info,buzz_sandbox_reaper=debug,buzz_backend_kubernetes=debug" }
          ports: [{ containerPort: 9191, name: jobs }]
          securityContext: { allowPrivilegeEscalation: false, capabilities: { drop: ["ALL"] } }
          volumeMounts:
            - { name: cfg, mountPath: /etc/buzz-sandbox-manager, readOnly: true }
            - { name: key, mountPath: /var/run/secrets/manager, readOnly: true }
            - { name: jobs-token, mountPath: /var/run/secrets/jobs, readOnly: true }
            - { name: ca, mountPath: /etc/e2e-ca, readOnly: true }
        - name: reaper
          image: ${RELAY_IMAGE}
          command: ["/usr/local/bin/buzz-sandbox-reaper", "reconcile", "--listen", "0.0.0.0:9091", "--interval-seconds", "5"]
          env:
            - { name: BUZZ_SANDBOX_REAPER_CONFIG, value: "/etc/buzz-sandbox-reaper/config.json" }
            - { name: AWS_ENDPOINT_URL, value: "http://moto.buzz-sandbox-manager.svc.cluster.local:5000" }
            - { name: AWS_ACCESS_KEY_ID, value: "testing" }
            - { name: AWS_SECRET_ACCESS_KEY, value: "testing" }
            - { name: AWS_DEFAULT_REGION, value: "us-west-2" }
            - { name: AWS_EC2_METADATA_DISABLED, value: "true" }
            - { name: RUST_LOG, value: "info,buzz_sandbox_reaper=debug" }
          securityContext: { allowPrivilegeEscalation: false, capabilities: { drop: ["ALL"] } }
          volumeMounts:
            - { name: reaper-cfg, mountPath: /etc/buzz-sandbox-reaper, readOnly: true }
      volumes:
        - { name: cfg, configMap: { name: sandbox-manager-config } }
        - { name: reaper-cfg, configMap: { name: sandbox-reaper-config } }
        - { name: key, secret: { secretName: sandbox-manager-key, defaultMode: 0440 } }
        - { name: jobs-token, secret: { secretName: sandbox-jobs-token, defaultMode: 0440 } }
        - { name: ca, configMap: { name: e2e-ca } }
---
apiVersion: v1
kind: Service
metadata: { name: buzz-sandbox-manager, namespace: buzz-sandbox-manager }
spec:
  selector: { app: buzz-sandbox-manager }
  ports: [{ name: jobs, port: 9191, targetPort: 9191 }]
EOF
kc -n buzz-sandbox-manager rollout status deployment/buzz-sandbox-manager --timeout=90s >/dev/null

log "7/8 Deploying Paseo Personal Assistant + Order Up controller Pod (direct jobs + live PA plugin)"
AGENTS_JSON="$(cat <<JSON
[
  {"id":"brokkr","label":"Brokkr (Coder)","agent":"${BROKKR_HEX}","channel":"${CHANNEL_ID}"},
  {"id":"tyr","label":"Tyr (Reviewer)","agent":"${TYR_HEX}","channel":"${CHANNEL_ID}"},
  {"id":"sindri","label":"Sindri (Worker)","agent":"${SINDRI_HEX}","channel":"${CHANNEL_ID}"},
  {"id":"alice","label":"Alice (Team Lead)","agent":"${ALICE_HEX}","channel":"${CHANNEL_ID}"},
  {"id":"bob","label":"Bob (Backend)","agent":"${BOB_HEX}","channel":"${CHANNEL_ID}"},
  {"id":"charlie","label":"Charlie (Verifier)","agent":"${CHARLIE_HEX}","channel":"${CHANNEL_ID}"}
]
JSON
)"

ORDER_UP_PROJECTS="$(cat <<TOML
version = 2

[targets.gk]
name = "Ghost Kitchen"
project = "GK"
repository = "voltagecloud/ghost-kitchen"
branch = "main"
deployment = "Open a draft pull request for review."
TOML
)"

ORDER_UP_AGENTS="$(cat <<TOML
cooldown_hours = 1
enrolled = ["brokkr", "tyr"]
default_order = ["brokkr", "tyr"]

[providers.brokkr]
adapter = "paseo-buzz"
models = ["buzz"]
family = "claude"
review = true

[providers.tyr]
adapter = "paseo-buzz"
models = ["buzz"]
family = "codex"
review = true

[defaults]
coder = ["brokkr", "tyr"]
TOML
)"

ORDER_UP_CONFIG="$(cat <<JSON
{
  "state": "/home/paseo/.local/state/order-up",
  "runtime": "remote",
  "owner": "dev1",
  "host_alias": "k3d-handoffs",
  "tick_seconds": 2,
  "projects_file": "/etc/order-up/projects.toml",
  "buzz_agents_file": "/etc/order-up/agents.json",
  "remote_paseo_cwd": "/home/paseo/assistant",
  "github_write_enabled": true,
  "remote_ci_require_checks": true,
  "remote_ci_required_actions_check": "CI Result",
  "repositories": {
    "gk": "${FORGE_URL}/voltagecloud/ghost-kitchen.git"
  },
  "job_events": {
    "sandbox_manager_url": "http://buzz-sandbox-manager.buzz-sandbox-manager.svc.cluster.local:9191",
    "sandbox_manager_token_file": "/var/run/secrets/jobs/token",
    "ingest_url": "http://order-up.buzz-paseo.svc.cluster.local:8742/api/v1/job-events",
    "developer": "dev1",
    "isolated": true
  }
}
JSON
)"

kc -n buzz-paseo create configmap order-up-config \
  --from-literal=config.json="${ORDER_UP_CONFIG}" \
  --from-literal=projects.toml="${ORDER_UP_PROJECTS}" \
  --from-literal=agents.toml="${ORDER_UP_AGENTS}" \
  --from-literal=agents.json="${AGENTS_JSON}" \
  --dry-run=client -o yaml | kc apply -f - >/dev/null

kc -n buzz-paseo create secret generic e2e-paseo-secrets \
  --from-literal=owner-key="${OWNER_SECRET_HEX}" \
  --from-literal=paseo-password="e2e-paseo-password-0123456789" \
  --from-literal=daemon-keypair="${PASEO_KEYPAIR_JSON}" \
  --from-literal=jobs-token="${JOBS_BEARER_TOKEN}" \
  --from-literal=github-token="synthetic-e2e-github-token" \
  --from-literal=origin-secret="${ORIGIN_HMAC_SECRET}" \
  --dry-run=client -o yaml | kc apply -f - >/dev/null

kc apply -f - >/dev/null <<EOF
apiVersion: v1
kind: ServiceAccount
metadata: { name: order-up-dev1, namespace: buzz-paseo }
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata: { name: order-up-sandbox-driver, namespace: buzz-agent-staging-dev1 }
rules:
  - apiGroups: ["agents.x-k8s.io"]
    resources: ["sandboxes"]
    verbs: ["get", "list", "watch", "delete"]
  - apiGroups: ["extensions.agents.x-k8s.io"]
    resources: ["sandboxclaims"]
    verbs: ["get", "list", "watch", "create", "delete"]
  - apiGroups: [""]
    resources: ["pods", "resourcequotas"]
    verbs: ["get", "list", "watch"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata: { name: order-up-sandbox-driver, namespace: buzz-agent-staging-dev1 }
subjects: [{ kind: ServiceAccount, name: order-up-dev1, namespace: buzz-paseo }]
roleRef: { apiGroup: rbac.authorization.k8s.io, kind: Role, name: order-up-sandbox-driver }
---
apiVersion: v1
kind: Service
metadata: { name: order-up, namespace: buzz-paseo }
spec:
  selector: { app: paseo-order-up-e2e }
  ports: [{ name: job-events, port: 8742, targetPort: 8742 }]
---
apiVersion: v1
kind: Pod
metadata:
  name: paseo-order-up-e2e
  namespace: buzz-paseo
  labels: { app: paseo-order-up-e2e }
spec:
  serviceAccountName: order-up-dev1
  automountServiceAccountToken: false
  enableServiceLinks: false
  securityContext:
    runAsNonRoot: true
    runAsUser: 1000
    runAsGroup: 1000
    fsGroup: 1000
    seccompProfile: { type: RuntimeDefault }
  containers:
    - name: paseo-daemon
      image: ${PASEO_IMAGE}
      command: ["/bin/sh", "-ec"]
      args:
        - |
          mkdir -p /home/paseo/.paseo /home/paseo/assistant /tmp
          exec /usr/local/bin/paseo-entrypoint
      env:
        - { name: HOME, value: "/home/paseo" }
        - { name: PASEO_HOME, value: "/home/paseo/.paseo" }
        - { name: PASEO_RELAY_ENABLED, value: "true" }
        - { name: PASEO_RELAY_USE_TLS, value: "true" }
        - { name: PASEO_RELAY_PUBLIC_USE_TLS, value: "true" }
        - { name: PASEO_RELAY_ENDPOINT, value: "127.0.0.1:19999" }
        - { name: PASEO_SERVER_ID, value: "srv_k3dho00001" }
        - { name: PASEO_PASSWORD, valueFrom: { secretKeyRef: { name: e2e-paseo-secrets, key: paseo-password } } }
        - { name: PASEO_DAEMON_KEYPAIR, valueFrom: { secretKeyRef: { name: e2e-paseo-secrets, key: daemon-keypair } } }
        - { name: BUZZ_RELAY_URL, value: "${RELAY_URL}" }
        - { name: BUZZ_PRIVATE_KEY, valueFrom: { secretKeyRef: { name: e2e-paseo-secrets, key: owner-key } } }
        - { name: BUZZ_PASEO_OWNER, value: "${OWNER_HEX}" }
        - { name: BUZZ_SANDBOX_MANAGER_PUBKEY, value: "${MANAGER_HEX}" }
        - { name: E2E_CHANNEL_ID, value: "${CHANNEL_ID}" }
        - { name: BUZZ_PASEO_AGENTS, value: '${AGENTS_JSON}' }
        - { name: BUZZ_ACP_STARTUP_WAIT_SECS, value: "30" }
        - { name: BUZZ_PASEO_WATCH_INTERVAL_MS, value: "2000" }
        - { name: ORDER_UP_SERVER_API, value: "http://127.0.0.1:8741" }
        - { name: ORDER_UP_JOB_BIND_URL, value: "http://127.0.0.1:8741/api/v1/job-events/bind-thread" }
        - { name: ORDER_UP_ORIGIN_SECRET_FILE, value: "/var/run/secrets/origin/origin-secret" }
        - { name: ORDER_UP_K8S_NAMESPACE, value: "buzz-agent-staging-dev1" }
        - { name: SSL_CERT_FILE, value: "/etc/e2e-ca/ca.crt" }
        - { name: NODE_EXTRA_CA_CERTS, value: "/etc/e2e-ca/ca.crt" }
      securityContext: { allowPrivilegeEscalation: false, capabilities: { drop: ["ALL"] } }
      volumeMounts:
        - { name: paseo-home, mountPath: /home/paseo }
        - { name: origin-secret, mountPath: /var/run/secrets/origin, readOnly: true }
        - { name: ca, mountPath: /etc/e2e-ca, readOnly: true }
    - name: order-up
      image: ${PASEO_IMAGE}
      command: ["/bin/sh", "-ec"]
      args:
        - |
          unset PASEO_HOME
          mkdir -p /home/paseo/.local/state/order-up
          exec /usr/local/bin/order-up-server \
            --listen 127.0.0.1:8741 \
            --job-events-listen 0.0.0.0:8742 \
            --db /home/paseo/.local/state/order-up/runs.sqlite3 \
            --read-write \
            --controller \
            --config /etc/order-up/config.json \
            --projects /etc/order-up/projects.toml \
            --runtime remote
      ports: [{ containerPort: 8742, name: job-events }]
      env:
        - { name: HOME, value: "/home/paseo" }
        - { name: PASEO_HOST, value: "127.0.0.1:6767" }
        - { name: PASEO_PASSWORD, valueFrom: { secretKeyRef: { name: e2e-paseo-secrets, key: paseo-password } } }
        - { name: PASEO_SERVER_ID, value: "srv_k3dho00001" }
        - { name: ORDER_UP_RUNTIME, value: "remote" }
        - { name: ORDER_UP_K8S_NAMESPACE, value: "buzz-agent-staging-dev1" }
        - { name: ORDER_UP_ORIGIN_SECRET_FILE, value: "/var/run/secrets/origin/origin-secret" }
        - { name: GITHUB_API_URL, value: "${FORGE_URL}" }
        - { name: GITHUB_TOKEN_FILE, value: "/var/run/secrets/github/github-token" }
        - { name: GITHUB_READ_TOKEN_FILE, value: "/var/run/secrets/github/github-token" }
        - { name: SSL_CERT_FILE, value: "/etc/ssl/certs/ca-certificates.crt" }
        - { name: GIT_SSL_CAINFO, value: "/etc/ssl/certs/ca-certificates.crt" }
        - { name: RUST_LOG, value: "info,order_up_controller=debug,order_up_adapters=debug,order_up_server=info" }
      securityContext: { allowPrivilegeEscalation: false, capabilities: { drop: ["ALL"] } }
      volumeMounts:
        - { name: paseo-home, mountPath: /home/paseo }
        - { name: ou-cfg, mountPath: /etc/order-up, readOnly: true }
        - { name: jobs-token, mountPath: /var/run/secrets/jobs, readOnly: true }
        - { name: github-token, mountPath: /var/run/secrets/github, readOnly: true }
        - { name: origin-secret, mountPath: /var/run/secrets/origin, readOnly: true }
        - { name: order-up-sa, mountPath: /var/run/secrets/kubernetes.io/serviceaccount, readOnly: true }
  volumes:
    - { name: paseo-home, emptyDir: {} }
    - { name: ou-cfg, configMap: { name: order-up-config } }
    - name: jobs-token
      secret: { secretName: e2e-paseo-secrets, defaultMode: 0440, items: [{ key: jobs-token, path: token }] }
    - name: github-token
      secret: { secretName: e2e-paseo-secrets, defaultMode: 0440, items: [{ key: github-token, path: github-token }] }
    - name: origin-secret
      secret: { secretName: e2e-paseo-secrets, defaultMode: 0440, items: [{ key: origin-secret, path: origin-secret }] }
    - { name: ca, configMap: { name: e2e-ca } }
    - name: order-up-sa
      projected:
        sources:
          - serviceAccountToken: { path: token, expirationSeconds: 600 }
          - configMap: { name: kube-root-ca.crt, items: [{ key: ca.crt, path: ca.crt }] }
          - downwardAPI: { items: [{ path: namespace, fieldRef: { fieldPath: metadata.namespace } }] }
EOF

kc -n buzz-paseo wait --for=condition=Ready pod/paseo-order-up-e2e --timeout=300s >/dev/null

log "8/8 Driving ALL handoff scenarios from the live Paseo Personal Assistant inside k3d"
kc -n buzz-paseo exec paseo-order-up-e2e -c paseo-daemon -- python3 /usr/local/bin/verify-handoffs.py

log "Inspecting Kubernetes Sandboxes & tombstones in buzz-agent-staging-dev1"
kc -n buzz-agent-staging-dev1 get sandboxes -o json > "${TMP_DIR}/sandboxes.json"
python3 - "${TMP_DIR}/sandboxes.json" <<'PY'
import json, sys
items = json.load(open(sys.argv[1])).get("items", [])
print(f"Found {len(items)} Sandboxes:")
failed_tombstoned = False
job_session_stamped = False
swarm_workers_seen = 0
for sb in items:
    name = sb["metadata"]["name"]
    ann = sb["metadata"].get("annotations", {})
    lc = ann.get("sandbox.voltage.cloud/lifecycle")
    er = ann.get("sandbox.voltage.cloud/ended-reason")
    js = ann.get("sandbox.voltage.cloud/job-session-id")
    fn = ann.get("sandbox.voltage.cloud/failure-notified")
    sw = ann.get("sandbox.voltage.cloud/swarm-id")
    sww = ann.get("sandbox.voltage.cloud/swarm-worker")
    print(f"  - {name}: lifecycle={lc} ended-reason={er} job-session-id={js} failure-notified={fn} swarm={sw}/{sww}")
    if lc == "ended" and er == "failed":
        failed_tombstoned = True
    if js:
        job_session_stamped = True
    if sw:
        swarm_workers_seen += 1
assert job_session_stamped, "expected at least one direct-job Sandbox with sandbox.voltage.cloud/job-session-id"
assert failed_tombstoned, "expected crashed Sandbox to be fast-tombstoned with lifecycle=ended, ended-reason=failed"
assert swarm_workers_seen >= 3, f"expected >= 3 swarm worker Sandboxes, got {swarm_workers_seen}"
print(f"K8S SANDBOX STATE OK: direct-job stamped, crashed pods fast-tombstoned, {swarm_workers_seen} swarm worker Sandboxes verified!", flush=True)
PY

log "SUCCESS: Full PA-driven Ghost Kitchen + Order Up k3d handoff suite passed!"

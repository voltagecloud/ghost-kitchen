#!/usr/bin/env bash
# End-to-end disposable k3d validation of Ghost Kitchen:
# Paseo + Order Up + buzz-job-receiver + buzz-relay + buzz-sandbox-reaper + remote buzz-agent
# (UID 10001/10002 tool_isolation + provider-only memory emptyDir job journal, zero job PVCs/seed pods).
set -Eeuo pipefail
umask 077

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"
KEEP_CLUSTER="${KEEP_CLUSTER:-0}"
AGENT_BASE_IMAGE="${AGENT_BASE_IMAGE:-buzz-agent:local}"
PASEO_BASE_IMAGE="${PASEO_BASE_IMAGE:-paseo-daemon:local}"

# Locate k3d & kubectl (works on NixOS lab-builder and standard PATH hosts).
K3D_BIN="${K3D_BIN:-$(command -v k3d || find /nix/store -maxdepth 3 -name k3d -type f -print -quit 2>/dev/null || true)}"
KUBECTL_BIN="${KUBECTL_BIN:-$(command -v kubectl || find /nix/store -maxdepth 3 -name kubectl -type f -print -quit 2>/dev/null || true)}"
test -x "${K3D_BIN:-}" || { echo "k3d binary not found" >&2; exit 1; }
test -x "${KUBECTL_BIN:-}" || { echo "kubectl binary not found" >&2; exit 1; }

unset DOCKER_CONTEXT DOCKER_TLS_VERIFY DOCKER_CERT_PATH KUBERNETES_MASTER KUBERNETES_SERVICE_HOST KUBERNETES_SERVICE_PORT
export DOCKER_HOST=unix:///var/run/docker.sock

for base in "$AGENT_BASE_IMAGE" "$PASEO_BASE_IMAGE"; do
  docker image inspect "$base" >/dev/null 2>&1 || {
    echo "Missing $base. Build the base images as described in $SCRIPT_DIR/README.md" >&2
    exit 1
  }
done

TMP_DIR="$(mktemp -d /tmp/gk-k3d-e2e.XXXXXX)"
export KUBECONFIG="${TMP_DIR}/kubeconfig"

SUFFIX="$(cut -c1-8 /proc/sys/kernel/random/uuid)"
CLUSTER="gk-e2e-${SUFFIX}"
REG_NAME="gk-reg-${SUFFIX}"
NODE="k3d-${CLUSTER}-server-0"
CONTEXT="k3d-${CLUSTER}"

K3S_IMAGE="docker.io/rancher/k3s@sha256:3bbeca94f0c61095d6426f42985d54f0d287bdacb24234041df12533a2ce133e"
export K3D_IMAGE_TOOLS="ghcr.io/k3d-io/k3d-tools@sha256:c5ceb2b9e8ff2cf55917b0bee8bc9c54fe1483a16366b734117e2cfac1417bed"
AGENT_SANDBOX_URL="https://github.com/kubernetes-sigs/agent-sandbox/releases/download/v1.0.14/sandbox-with-extensions.yaml"
AGENT_SANDBOX_SHA="7cabe92916d420097f3f540f4b7e8b5bd93fcd38ed9a159e00e8b8a5f9489a40"
AGENT_SANDBOX_CTRL="registry.k8s.io/agent-sandbox/agent-sandbox-controller"
AGENT_SANDBOX_DIGEST="sha256:31d7b52e203f7ee833e7d0050e2ba3a97be88c980387f7128c831798eb0a38d3"
MOTO_IMAGE="motoserver/moto@sha256:800719627036dc38dc699e9f314f624f2c98ac3d8bb754db078cb2698f08ee77"

log() { printf '\n==> [k3d-e2e] %s\n' "$*"; }
kc() { "${KUBECTL_BIN}" --kubeconfig "${KUBECONFIG}" --context "${CONTEXT}" --request-timeout 120s "$@"; }

CLUSTER_CREATED=0
REG_CREATED=0
IMAGE_TAGS=(gk-relay:e2e gk-agent:e2e gk-paseo:e2e postgres:17-alpine redis:7-alpine moto:5.1.14)

cleanup() {
  local rc=$?
  trap - EXIT ERR
  set +e
  if [[ "$rc" != 0 && "$CLUSTER_CREATED" == 1 ]]; then
    echo "=== E2E FAILURE DIAGNOSTICS ===" >&2
    kc get pods -A -o wide >&2 || true
    kc get sandboxes,pvc,secrets -n buzz-agent-staging-dev1 >&2 || true
    for ns in buzz-relay buzz-sandbox-manager buzz-paseo buzz-agent-staging-dev1; do
      echo "--- events & logs ($ns) ---" >&2
      kc get events -n "$ns" --sort-by=.lastTimestamp 2>/dev/null | tail -n 15 >&2 || true
      for pod in $(kc get pods -n "$ns" -o jsonpath='{.items[*].metadata.name}' 2>/dev/null); do
        echo "  pod/$pod:" >&2
        kc logs -n "$ns" "$pod" --all-containers --tail=40 >&2 || true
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
    # The registry can keep the cluster network attached during cluster delete.
    if [[ "$CLUSTER_CREATED" == 1 ]]; then
      docker network rm --force "$CONTEXT" >/dev/null || rc=1
    fi
    rm -rf -- "$TMP_DIR"
  fi
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if docker network inspect "$CONTEXT" >/dev/null 2>&1; then
  echo "Network $CONTEXT already exists. Retry for a fresh cluster name." >&2
  exit 1
fi

for image in postgres:17-alpine redis:7-alpine "$MOTO_IMAGE"; do
  docker image inspect "$image" >/dev/null 2>&1 || docker pull "$image"
done

API_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
REG_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"

PUSH_HOST="127.0.0.1:${REG_PORT}"
for tag in "${IMAGE_TAGS[@]}"; do
  if docker image inspect "$PUSH_HOST/$tag" >/dev/null 2>&1; then
    echo "Local tag $PUSH_HOST/$tag already exists. Retry for a new registry port." >&2
    exit 1
  fi
done

log "1/7 Generating ephemeral TLS CA and creating local k3d registry k3d-${REG_NAME}.localhost:${REG_PORT}"
mkdir -p "${TMP_DIR}/ca"
openssl req -x509 -newkey rsa:2048 -nodes -days 1 \
  -keyout "${TMP_DIR}/ca.key" -out "${TMP_DIR}/ca/ca.crt" \
  -subj "/CN=Ghost Kitchen K3d E2E CA" >/dev/null 2>&1
cp "${TMP_DIR}/ca/ca.crt" "${TMP_DIR}/ca.crt"

cat > "${TMP_DIR}/tls.ext" <<'EOF'
subjectAltName=DNS:buzz-relay.buzz-relay.svc.cluster.local,DNS:paseo-relay.buzz-paseo.svc.cluster.local,DNS:localhost,IP:127.0.0.1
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

log "2/7 Building local E2E images (gk-relay, gk-agent, gk-paseo) and pushing to local registry"
for target in gk-relay gk-agent gk-paseo; do
  DOCKER_BUILDKIT=1 docker build \
    -f "${SCRIPT_DIR}/Dockerfile.e2e" \
    --target "$target" \
    --build-context "e2e-ca=${TMP_DIR}/ca" \
    --build-arg "AGENT_BASE_IMAGE=${AGENT_BASE_IMAGE}" \
    --build-arg "PASEO_BASE_IMAGE=${PASEO_BASE_IMAGE}" \
    -t "${PUSH_HOST}/${target}:e2e" \
    "${REPO_ROOT}"
  docker push -q "${PUSH_HOST}/${target}:e2e"
done

digest_of() {
  docker image inspect --format '{{index .RepoDigests 0}}' "${PUSH_HOST}/$1:e2e" | awk -F'@' '{print $2}'
}
RELAY_DIGEST="$(digest_of gk-relay)"
AGENT_DIGEST="$(digest_of gk-agent)"
PASEO_DIGEST="$(digest_of gk-paseo)"
RELAY_IMAGE="${REG_HOST}/gk-relay@${RELAY_DIGEST}"
AGENT_IMAGE="${REG_HOST}/gk-agent@${AGENT_DIGEST}"
PASEO_IMAGE="${REG_HOST}/gk-paseo@${PASEO_DIGEST}"
log "Pinned digests:"
log "  relay: ${RELAY_IMAGE}"
log "  agent: ${AGENT_IMAGE}"
log "  paseo: ${PASEO_IMAGE}"

log "3/7 Starting disposable k3d cluster ${CLUSTER} (K3s v1.35.11 + agent-sandbox v1.0.14)"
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

# Mirror cached supporting images into our local k3d registry (avoids k3d image import issues & Docker Hub pulls).
docker tag postgres:17-alpine "${PUSH_HOST}/postgres:17-alpine" && docker push -q "${PUSH_HOST}/postgres:17-alpine"
docker tag redis:7-alpine "${PUSH_HOST}/redis:7-alpine" && docker push -q "${PUSH_HOST}/redis:7-alpine"
docker tag "${MOTO_IMAGE}" "${PUSH_HOST}/moto:5.1.14" && docker push -q "${PUSH_HOST}/moto:5.1.14"
PG_K3D_IMAGE="${REG_HOST}/postgres:17-alpine"
REDIS_K3D_IMAGE="${REG_HOST}/redis:7-alpine"
MOTO_K3D_IMAGE="${REG_HOST}/moto:5.1.14"

log "4/7 Generating Nostr keypairs, Paseo Curve25519 keypair, and SSH signing key"
# Generate 4 distinct Nostr keypairs (32-byte hex secret -> pubkey via buzz paseo identity + bech32 nsec).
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
AGENT_JSON="$(gen_key)"
MANAGER_JSON="$(gen_key)"
CTRL_JSON="$(gen_key)"

OWNER_NSEC="$(jq -r '.nsec' <<<"$OWNER_JSON")"
OWNER_SECRET_HEX="$(jq -r '.secret_key_hex' <<<"$OWNER_JSON")"
OWNER_HEX="$(jq -r '.pubkey' <<<"$OWNER_JSON")"
AGENT_NSEC="$(jq -r '.nsec' <<<"$AGENT_JSON")"
AGENT_HEX="$(jq -r '.pubkey' <<<"$AGENT_JSON")"
MANAGER_NSEC="$(jq -r '.nsec' <<<"$MANAGER_JSON")"
MANAGER_HEX="$(jq -r '.pubkey' <<<"$MANAGER_JSON")"
CTRL_NSEC="$(jq -r '.nsec' <<<"$CTRL_JSON")"
CTRL_HEX="$(jq -r '.pubkey' <<<"$CTRL_JSON")"
RELAY_SECRET_HEX="$(openssl rand -hex 32)"
AGENT_AUTH_TAG="$(docker run --rm --entrypoint /usr/local/bin/compute_auth_tag "${PUSH_HOST}/gk-relay:e2e" "${OWNER_SECRET_HEX}" "${AGENT_HEX}")"

PASEO_KEYPAIR_JSON="$(node -e '
const crypto = require("node:crypto");
const { publicKey, privateKey } = crypto.generateKeyPairSync("x25519");
const pub = publicKey.export({ type: "spki", format: "der" }).subarray(-32);
const sec = privateKey.export({ type: "pkcs8", format: "der" }).subarray(-32);
console.log(JSON.stringify({ v: 2, publicKeyB64: pub.toString("base64"), secretKeyB64: sec.toString("base64") }));
')"

ssh-keygen -q -t ed25519 -N '' -C 'k3d-e2e-agent' -f "${TMP_DIR}/agent-signing-key"

log "5/7 Deploying restricted namespaces, Moto, Postgres, Redis, and buzz-relay"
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
kc -n buzz-paseo create secret tls paseo-relay-tls \
  --cert="${TMP_DIR}/server.crt" --key="${TMP_DIR}/server.key" \
  --dry-run=client -o yaml | kc apply -f - >/dev/null

# Deploy Moto (S3 + AWS Secrets Manager) in buzz-sandbox-manager
kc apply -f - >/dev/null <<EOF
apiVersion: apps/v1
kind: Deployment
metadata:
  name: moto
  namespace: buzz-sandbox-manager
spec:
  replicas: 1
  selector:
    matchLabels: { app: moto }
  template:
    metadata:
      labels: { app: moto }
    spec:
      automountServiceAccountToken: false
      enableServiceLinks: false
      securityContext:
        runAsNonRoot: true
        runAsUser: 1000
        runAsGroup: 1000
        seccompProfile: { type: RuntimeDefault }
      containers:
        - name: moto
          image: ${MOTO_K3D_IMAGE}
          env:
            - { name: MOTO_PORT, value: "5000" }
          ports: [{ containerPort: 5000 }]
          securityContext:
            allowPrivilegeEscalation: false
            capabilities: { drop: ["ALL"] }
---
apiVersion: v1
kind: Service
metadata:
  name: moto
  namespace: buzz-sandbox-manager
spec:
  selector: { app: moto }
  ports: [{ port: 5000, targetPort: 5000 }]
EOF
kc -n buzz-sandbox-manager rollout status deployment/moto --timeout=90s >/dev/null

# Seed Moto S3 bucket (`buzz-media`) + enrolled developer profile secret in Secrets Manager
PROFILE_JSON="$(python3 - "${OWNER_HEX}" "${TMP_DIR}/agent-signing-key" <<'PY'
import json, sys
from pathlib import Path
owner, key_path = sys.argv[1], Path(sys.argv[2])
profile = {
    "version": 1,
    "developer": "dev1",
    "owner_pubkey": owner,
    "git": {
        "name": "K3d E2E Dev",
        "email": "dev1@example.invalid",
        "ssh_signing_key": key_path.read_text(),
    },
    "github": {"login": "k3d-e2e-dev", "token": "synthetic-e2e-github-token"},
    "via": {
        "profile": '[providers.fixture]\ntype="fixture"\n[services.fixture]\nprovider="fixture"\n',
        "op_token": "synthetic-e2e-op-token",
    },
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
metadata:
  name: seed-moto
  namespace: buzz-sandbox-manager
spec:
  backoffLimit: 3
  template:
    spec:
      restartPolicy: Never
      automountServiceAccountToken: false
      securityContext:
        runAsNonRoot: true
        runAsUser: 10001
        runAsGroup: 10001
        seccompProfile: { type: RuntimeDefault }
      containers:
        - name: seed
          image: ${AGENT_IMAGE}
          command: ["python3", "-c"]
          args:
            - |
              import json, subprocess, time
              for _ in range(30):
                r = subprocess.run(["aws", "secretsmanager", "list-secrets"], capture_output=True)
                if r.returncode == 0: break
                time.sleep(1)
              subprocess.run([
                "aws", "s3api", "create-bucket", "--bucket", "buzz-media",
                "--create-bucket-configuration", "LocationConstraint=us-west-2",
              ], check=True)
              subprocess.run([
                "aws", "s3api", "create-bucket", "--bucket", "buzz-checkpoints",
                "--create-bucket-configuration", "LocationConstraint=us-west-2",
              ], check=True)
              out = subprocess.check_output([
                "aws", "secretsmanager", "create-secret",
                "--name", "voltage/staging/agents/dev1/profile",
                "--secret-string", "file:///seed/profile.json",
              ], text=True)
              print("PROFILE_ARN=" + json.loads(out)["ARN"])
          env:
            - { name: AWS_ENDPOINT_URL, value: "http://moto.buzz-sandbox-manager.svc.cluster.local:5000" }
            - { name: AWS_ACCESS_KEY_ID, value: "testing" }
            - { name: AWS_SECRET_ACCESS_KEY, value: "testing" }
            - { name: AWS_DEFAULT_REGION, value: "us-west-2" }
            - { name: AWS_EC2_METADATA_DISABLED, value: "true" }
          securityContext:
            allowPrivilegeEscalation: false
            capabilities: { drop: ["ALL"] }
          volumeMounts:
            - { name: seed, mountPath: /seed, readOnly: true }
      volumes:
        - name: seed
          secret: { secretName: seed-profile-data }
EOF
kc -n buzz-sandbox-manager wait --for=condition=Complete job/seed-moto --timeout=240s >/dev/null
PROFILE_ARN="$(kc -n buzz-sandbox-manager logs job/seed-moto | sed -n 's/^PROFILE_ARN=//p' | tail -n 1)"
test -n "${PROFILE_ARN}" || { echo "failed to read PROFILE_ARN from seed-moto" >&2; exit 1; }
log "Seeded Moto Secrets Manager profile: ${PROFILE_ARN}"

# Deploy Postgres 17 + Redis 7 + buzz-relay (with TLS proxy on 8443) in buzz-relay namespace
RELAY_URL="wss://buzz-relay.buzz-relay.svc.cluster.local:8443"
kc apply -f - >/dev/null <<EOF
apiVersion: apps/v1
kind: Deployment
metadata:
  name: postgres
  namespace: buzz-relay
spec:
  replicas: 1
  selector: { matchLabels: { app: postgres } }
  template:
    metadata: { labels: { app: postgres } }
    spec:
      automountServiceAccountToken: false
      enableServiceLinks: false
      securityContext:
        runAsNonRoot: true
        runAsUser: 70
        runAsGroup: 70
        fsGroup: 70
        seccompProfile: { type: RuntimeDefault }
      containers:
        - name: postgres
          image: ${PG_K3D_IMAGE}
          env:
            - { name: POSTGRES_DB, value: buzz }
            - { name: POSTGRES_USER, value: buzz }
            - { name: POSTGRES_PASSWORD, value: buzz_e2e_pw }
            - { name: PGDATA, value: /var/lib/postgresql/data/pgdata }
          ports: [{ containerPort: 5432 }]
          readinessProbe:
            exec: { command: ["pg_isready", "-U", "buzz", "-d", "buzz"] }
            periodSeconds: 3
          securityContext:
            allowPrivilegeEscalation: false
            capabilities: { drop: ["ALL"] }
          volumeMounts:
            - { name: pgdata, mountPath: /var/lib/postgresql/data }
            - { name: run, mountPath: /var/run/postgresql }
      volumes:
        - name: pgdata
          emptyDir: {}
        - name: run
          emptyDir: {}
---
apiVersion: v1
kind: Service
metadata:
  name: postgres
  namespace: buzz-relay
spec:
  selector: { app: postgres }
  ports: [{ port: 5432, targetPort: 5432 }]
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: redis
  namespace: buzz-relay
spec:
  replicas: 1
  selector: { matchLabels: { app: redis } }
  template:
    metadata: { labels: { app: redis } }
    spec:
      automountServiceAccountToken: false
      enableServiceLinks: false
      securityContext:
        runAsNonRoot: true
        runAsUser: 999
        runAsGroup: 999
        seccompProfile: { type: RuntimeDefault }
      containers:
        - name: redis
          image: ${REDIS_K3D_IMAGE}
          args: ["redis-server", "--save", "", "--appendonly", "no"]
          ports: [{ containerPort: 6379 }]
          securityContext:
            allowPrivilegeEscalation: false
            capabilities: { drop: ["ALL"] }
---
apiVersion: v1
kind: Service
metadata:
  name: redis
  namespace: buzz-relay
spec:
  selector: { app: redis }
  ports: [{ port: 6379, targetPort: 6379 }]
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: buzz-relay
  namespace: buzz-relay
spec:
  replicas: 1
  selector: { matchLabels: { app: buzz-relay } }
  template:
    metadata: { labels: { app: buzz-relay } }
    spec:
      automountServiceAccountToken: false
      enableServiceLinks: false
      securityContext:
        runAsNonRoot: true
        runAsUser: 10001
        runAsGroup: 10001
        fsGroup: 10001
        seccompProfile: { type: RuntimeDefault }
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
          ports:
            - { containerPort: 8080, name: health }
          readinessProbe:
            httpGet: { path: /_readiness, port: 8080 }
            periodSeconds: 3
          securityContext:
            allowPrivilegeEscalation: false
            capabilities: { drop: ["ALL"] }
          volumeMounts:
            - { name: git-data, mountPath: /data/git }
            - { name: ca, mountPath: /etc/e2e-ca, readOnly: true }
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
          securityContext:
            allowPrivilegeEscalation: false
            capabilities: { drop: ["ALL"] }
          volumeMounts:
            - { name: tls, mountPath: /tls, readOnly: true }
      volumes:
        - name: git-data
          emptyDir: {}
        - name: tls
          secret: { secretName: relay-tls }
        - name: ca
          configMap: { name: e2e-ca }
---
apiVersion: v1
kind: Service
metadata:
  name: buzz-relay
  namespace: buzz-relay
spec:
  selector: { app: buzz-relay }
  ports:
    - { name: wss, port: 8443, targetPort: 8443 }
    - { name: health, port: 8080, targetPort: 8080 }
EOF

kc -n buzz-relay rollout status deployment/postgres --timeout=90s >/dev/null
kc -n buzz-relay rollout status deployment/redis --timeout=90s >/dev/null
kc -n buzz-relay rollout status deployment/buzz-relay --timeout=120s >/dev/null

# Seed community host + relay_members for owner, manager, controller, agent
PG_POD="$(kc -n buzz-relay get pods -l app=postgres -o jsonpath='{.items[0].metadata.name}')"
kc -n buzz-relay exec -i "${PG_POD}" -- psql -U buzz -d buzz -v ON_ERROR_STOP=1 <<SQL >/dev/null
INSERT INTO communities (host) VALUES ('buzz-relay.buzz-relay.svc.cluster.local:8443')
  ON CONFLICT (lower(host)) DO NOTHING;
DO \$\$
DECLARE
  cid uuid;
BEGIN
  SELECT id INTO cid FROM communities WHERE lower(host) = 'buzz-relay.buzz-relay.svc.cluster.local:8443';
  INSERT INTO relay_members (community_id, pubkey, role)
  VALUES
    (cid, '${OWNER_HEX}', 'owner'),
    (cid, '${MANAGER_HEX}', 'admin'),
    (cid, '${CTRL_HEX}', 'member'),
    (cid, '${AGENT_HEX}', 'member')
  ON CONFLICT DO NOTHING;
END
\$\$;
SQL

# Create the test channel via real `buzz channels create` + `add-member` so the relay
# emits authentic signed NIP-29 kind-39000/39002 channel metadata & membership events.
RELAY_POD="$(kc -n buzz-relay get pods -l app=buzz-relay -o jsonpath='{.items[0].metadata.name}')"
RELAY_HTTP_URL="https://buzz-relay.buzz-relay.svc.cluster.local:8443"
CHANNEL_CREATE_OUT="$(kc -n buzz-relay exec "${RELAY_POD}" -c buzz-relay -- \
  env SSL_CERT_FILE=/etc/e2e-ca/ca.crt BUZZ_RELAY_URL="${RELAY_HTTP_URL}" BUZZ_PRIVATE_KEY="${OWNER_SECRET_HEX}" \
  /usr/local/bin/buzz channels create --name k3d-e2e --type stream --visibility open)"
CHANNEL_ID="$(jq -r '.channel_id // .id // empty' <<<"${CHANNEL_CREATE_OUT}")"
test -n "${CHANNEL_ID}" || { echo "failed to parse CHANNEL_ID from: ${CHANNEL_CREATE_OUT}" >&2; exit 1; }
for member_pk in "${MANAGER_HEX}" "${CTRL_HEX}" "${AGENT_HEX}"; do
  kc -n buzz-relay exec "${RELAY_POD}" -c buzz-relay -- \
    env SSL_CERT_FILE=/etc/e2e-ca/ca.crt BUZZ_RELAY_URL="${RELAY_HTTP_URL}" BUZZ_PRIVATE_KEY="${OWNER_SECRET_HEX}" \
    /usr/local/bin/buzz channels add-member --channel "${CHANNEL_ID}" --pubkey "${member_pk}" --role member >/dev/null
done
# Publish the owner-signed kind:30177 remote agent listing so mention-launch admits the agent.
kc -n buzz-relay exec "${RELAY_POD}" -c buzz-relay -- \
  env SSL_CERT_FILE=/etc/e2e-ca/ca.crt \
  /usr/local/bin/e2e-publish-listing "${RELAY_URL}" "${OWNER_SECRET_HEX}" "${AGENT_HEX}" >/dev/null
log "Seeded buzz-relay community, members, channel ${CHANNEL_ID} (NIP-29 39002), and kind:30177 remote listing"

log "6/7 Deploying buzz-sandbox-reaper serve (with RBAC) + paseo-daemon/order-up/buzz-job-receiver Pod"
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

PROVIDER_DEFAULTS="$(cat <<JSON
{
  "image": "${AGENT_IMAGE}",
  "cpu_request": "100m",
  "memory_request": "256Mi",
  "cpu_limit": "1",
  "memory_limit": "1Gi",
  "pod_options": {
    "tool_isolation": true,
    "enable_subagents": false,
    "active_deadline_seconds": 3600
  }
}
JSON
)"

kc -n buzz-sandbox-manager create configmap sandbox-manager-config \
  --from-literal=config.json="${MANAGER_CONFIG}" --dry-run=client -o yaml | kc apply -f - >/dev/null
kc -n buzz-sandbox-manager create secret generic sandbox-manager-key \
  --from-literal=private-key="${MANAGER_NSEC}" --dry-run=client -o yaml | kc apply -f - >/dev/null

# Pre-register the test agent in buzz-agent-staging-dev1 so mention-launch starts it immediately on mention
MOBILE_LAUNCH_NAME="$(python3 - "${OWNER_HEX}" "${AGENT_HEX}" "${RELAY_URL}" <<'PY'
import hashlib, sys
h = hashlib.sha256(f"{sys.argv[1]}\n{sys.argv[2]}\n{sys.argv[3]}".encode()).hexdigest()[:40]
print(f"buzz-mobile-launch-{h}")
PY
)"
MOBILE_LAUNCH_JSON="$(python3 - "${OWNER_HEX}" "${AGENT_HEX}" "${AGENT_NSEC}" "${RELAY_URL}" "${AGENT_AUTH_TAG}" <<'PY'
import json, sys
owner, agent, nsec, relay, auth_tag = sys.argv[1:6]
reg = {
    "version": 1,
    "owner": owner,
    "agent": agent,
    "relay": relay,
    "payload": {
        "relay_url": relay,
        "private_key_nsec": nsec,
        "auth_tag": auth_tag,
        "launch": {
            "command": "fixture-acp-adapter",
            "args": [],
            "owner_pubkey": owner,
            "policy_env": {
                "BUZZ_ACP_RELAY_OBSERVER": "true",
                "BUZZ_ACP_SESSION_POLICY": "thread",
            },
            "env": {
                "AWS_ENDPOINT_URL": "http://moto.buzz-sandbox-manager.svc.cluster.local:5000",
                "AWS_ACCESS_KEY_ID": "testing",
                "AWS_SECRET_ACCESS_KEY": "testing",
                "AWS_DEFAULT_REGION": "us-west-2",
                "AWS_EC2_METADATA_DISABLED": "true",
                "SSL_CERT_FILE": "/etc/ssl/certs/ca-certificates.crt",
            },
        },
    },
}
print(json.dumps(reg))
PY
)"
kc -n buzz-agent-staging-dev1 create secret generic "${MOBILE_LAUNCH_NAME}" \
  --from-literal=launch.json="${MOBILE_LAUNCH_JSON}" --dry-run=client -o yaml \
  | kc label --local -f - "buzz.voltage.cloud/mobile-launch=v1" -o yaml \
  | kc apply -f - >/dev/null
log "Registered mobile-launch Secret ${MOBILE_LAUNCH_NAME} in buzz-agent-staging-dev1"

kc apply -f - >/dev/null <<EOF
apiVersion: v1
kind: ServiceAccount
metadata:
  name: sandbox-manager
  namespace: buzz-sandbox-manager
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: sandbox-manager-dev1
  namespace: buzz-agent-staging-dev1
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
metadata:
  name: sandbox-manager-ns-read
rules:
  - apiGroups: [""]
    resources: ["namespaces"]
    resourceNames: ["buzz-agent-staging-dev1"]
    verbs: ["get"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: sandbox-manager-ns-read
subjects:
  - kind: ServiceAccount
    name: sandbox-manager
    namespace: buzz-sandbox-manager
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: ClusterRole
  name: sandbox-manager-ns-read
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: sandbox-manager-dev1
  namespace: buzz-agent-staging-dev1
subjects:
  - kind: ServiceAccount
    name: sandbox-manager
    namespace: buzz-sandbox-manager
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: sandbox-manager-dev1
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: buzz-sandbox-manager
  namespace: buzz-sandbox-manager
spec:
  replicas: 1
  selector: { matchLabels: { app: buzz-sandbox-manager } }
  template:
    metadata: { labels: { app: buzz-sandbox-manager } }
    spec:
      serviceAccountName: sandbox-manager
      enableServiceLinks: false
      securityContext:
        runAsNonRoot: true
        runAsUser: 10001
        runAsGroup: 10001
        seccompProfile: { type: RuntimeDefault }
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
            - { name: SSL_CERT_FILE, value: "/etc/e2e-ca/ca.crt" }
            - { name: AWS_ENDPOINT_URL, value: "http://moto.buzz-sandbox-manager.svc.cluster.local:5000" }
            - { name: AWS_ACCESS_KEY_ID, value: "testing" }
            - { name: AWS_SECRET_ACCESS_KEY, value: "testing" }
            - { name: AWS_DEFAULT_REGION, value: "us-west-2" }
            - { name: AWS_EC2_METADATA_DISABLED, value: "true" }
            - { name: RUST_LOG, value: "info,buzz_sandbox_reaper=debug,buzz_backend_kubernetes=debug" }
          securityContext:
            allowPrivilegeEscalation: false
            capabilities: { drop: ["ALL"] }
          volumeMounts:
            - { name: cfg, mountPath: /etc/buzz-sandbox-manager, readOnly: true }
            - { name: key, mountPath: /var/run/secrets/manager, readOnly: true }
            - { name: ca, mountPath: /etc/e2e-ca, readOnly: true }
      volumes:
        - name: cfg
          configMap: { name: sandbox-manager-config }
        - name: key
          secret: { secretName: sandbox-manager-key }
        - name: ca
          configMap: { name: e2e-ca }
EOF
kc -n buzz-sandbox-manager rollout status deployment/buzz-sandbox-manager --timeout=90s >/dev/null

# Deploy Order Up + Paseo + buzz-job-receiver Pod in buzz-paseo with fsGroup=1000 PVC
kc -n buzz-paseo create secret generic e2e-paseo-secrets \
  --from-literal=controller-key="${CTRL_NSEC}" \
  --from-literal=owner-key="${OWNER_SECRET_HEX}" \
  --from-literal=paseo-password="e2e-paseo-password-0123456789" \
  --from-literal=daemon-keypair="${PASEO_KEYPAIR_JSON}" \
  --dry-run=client -o yaml | kc apply -f - >/dev/null

kc apply -f - >/dev/null <<EOF
apiVersion: v1
kind: ServiceAccount
metadata:
  name: order-up-dev1
  namespace: buzz-paseo
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: order-up-sandbox-driver
  namespace: buzz-agent-staging-dev1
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
metadata:
  name: order-up-sandbox-driver
  namespace: buzz-agent-staging-dev1
subjects:
  - kind: ServiceAccount
    name: order-up-dev1
    namespace: buzz-paseo
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: order-up-sandbox-driver
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: job-grant-store
  namespace: buzz-paseo
spec:
  accessModes: ["ReadWriteOnce"]
  resources:
    requests:
      storage: 64Mi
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
          mkdir -p /home/paseo/.paseo /tmp
          exec /usr/local/bin/paseo-entrypoint
      env:
        - { name: HOME, value: "/home/paseo" }
        - { name: PASEO_HOME, value: "/home/paseo/.paseo" }
        - { name: PASEO_RELAY_ENABLED, value: "true" }
        - { name: PASEO_RELAY_USE_TLS, value: "true" }
        - { name: PASEO_RELAY_PUBLIC_USE_TLS, value: "true" }
        - { name: PASEO_RELAY_ENDPOINT, value: "127.0.0.1:19999" }
        - { name: PASEO_SERVER_ID, value: "srv_k3de2e0001" }
        - { name: PASEO_PASSWORD, valueFrom: { secretKeyRef: { name: e2e-paseo-secrets, key: paseo-password } } }
        - { name: PASEO_DAEMON_KEYPAIR, valueFrom: { secretKeyRef: { name: e2e-paseo-secrets, key: daemon-keypair } } }
        - { name: BUZZ_RELAY_URL, value: "${RELAY_URL}" }
        - { name: BUZZ_PRIVATE_KEY, valueFrom: { secretKeyRef: { name: e2e-paseo-secrets, key: owner-key } } }
        - { name: BUZZ_PASEO_OWNER, value: "${OWNER_HEX}" }
        - { name: BUZZ_PASEO_AGENTS, value: '[{"id":"dev1-agent","label":"K3d E2E Agent","agent":"${AGENT_HEX}","channel":"${CHANNEL_ID}"}]' }
        - { name: ORDER_UP_SERVER_API, value: "http://127.0.0.1:8741" }
        - { name: ORDER_UP_K8S_NAMESPACE, value: "buzz-agent-staging-dev1" }
        - { name: BUZZ_SANDBOX_MANAGER_PUBKEY, value: "${MANAGER_HEX}" }
        - { name: BUZZ_JOB_ISSUANCE_DIR, value: "/var/lib/buzz-job-receiver/grants" }
        - { name: BUZZ_JOB_CONTROLLER_KEY_FILE, value: "/var/run/secrets/controller/controller-key" }
        - { name: E2E_AGENT_PUBKEY, value: "${AGENT_HEX}" }
        - { name: E2E_CHANNEL_ID, value: "${CHANNEL_ID}" }
        - { name: SSL_CERT_FILE, value: "/etc/e2e-ca/ca.crt" }
        - { name: NODE_EXTRA_CA_CERTS, value: "/etc/e2e-ca/ca.crt" }
      securityContext:
        allowPrivilegeEscalation: false
        capabilities: { drop: ["ALL"] }
      volumeMounts:
        - { name: paseo-home, mountPath: /home/paseo }
        - { name: grant-store, mountPath: /var/lib/buzz-job-receiver }
        - { name: controller-key, mountPath: /var/run/secrets/controller, readOnly: true }
        - { name: ca, mountPath: /etc/e2e-ca, readOnly: true }
    - name: order-up
      image: ${PASEO_IMAGE}
      command: ["/bin/sh", "-ec"]
      args:
        - |
          mkdir -p /home/paseo/.local/state/order-up
          exec /usr/local/bin/order-up-server \
            --listen 127.0.0.1:8741 \
            --db /home/paseo/.local/state/order-up/runs.sqlite3 \
            --read-write \
            --runtime remote
      env:
        - { name: HOME, value: "/home/paseo" }
        - { name: PASEO_HOST, value: "127.0.0.1:6767" }
        - { name: PASEO_HOME, value: "" }
        - { name: ORDER_UP_RUNTIME, value: "remote" }
        - { name: ORDER_UP_K8S_NAMESPACE, value: "buzz-agent-staging-dev1" }
      securityContext:
        allowPrivilegeEscalation: false
        capabilities: { drop: ["ALL"] }
      volumeMounts:
        - { name: paseo-home, mountPath: /home/paseo }
        - { name: order-up-sa, mountPath: /var/run/secrets/kubernetes.io/serviceaccount, readOnly: true }
    - name: job-receiver
      image: ${PASEO_IMAGE}
      command: ["/bin/sh", "-ec"]
      args:
        - |
          mkdir -p -m 0700 /var/lib/buzz-job-receiver/grants
          exec /usr/local/bin/buzz-job-receiver serve \
            --state-dir /var/lib/buzz-job-receiver/grants \
            --key-file /var/run/secrets/controller/controller-key \
            --relay-url "${RELAY_URL}" \
            --order-up-url "http://127.0.0.1:8741" \
            --loopback-local
      env:
        - { name: SSL_CERT_FILE, value: "/etc/e2e-ca/ca.crt" }
        - { name: RUST_LOG, value: "info,buzz_job_receiver=debug" }
      securityContext:
        allowPrivilegeEscalation: false
        capabilities: { drop: ["ALL"] }
      volumeMounts:
        - { name: grant-store, mountPath: /var/lib/buzz-job-receiver }
        - { name: controller-key, mountPath: /var/run/secrets/controller, readOnly: true }
        - { name: ca, mountPath: /etc/e2e-ca, readOnly: true }
  volumes:
    - name: paseo-home
      emptyDir: {}
    - name: grant-store
      persistentVolumeClaim: { claimName: job-grant-store }
    - name: controller-key
      secret:
        secretName: e2e-paseo-secrets
        defaultMode: 0400
        items: [{ key: controller-key, path: controller-key }]
    - name: ca
      configMap: { name: e2e-ca }
    - name: order-up-sa
      projected:
        sources:
          - serviceAccountToken: { path: token, expirationSeconds: 600 }
          - configMap: { name: kube-root-ca.crt, items: [{ key: ca.crt, path: ca.crt }] }
          - downwardAPI:
              items: [{ path: namespace, fieldRef: { fieldPath: metadata.namespace } }]
EOF

kc -n buzz-paseo wait --for=condition=Ready pod/paseo-order-up-e2e --timeout=300s >/dev/null

log "7/7 Running end-to-end verification suite inside paseo-order-up-e2e"
kc -n buzz-paseo exec paseo-order-up-e2e -c paseo-daemon -- python3 /usr/local/bin/k3d-e2e-verify.py

log "Verifying live K8s state in buzz-agent-staging-dev1 (zero job-* PVCs, zero seed-job-* pods, memory emptyDir on UID 10001 only)"
PVCS_JSON="$(kc -n buzz-agent-staging-dev1 get pvc -o json)"
PODS_JSON="$(kc -n buzz-agent-staging-dev1 get pods -o json)"
BINDINGS="$(kc -n buzz-agent-staging-dev1 get secrets -l buzz.voltage.cloud/job-binding=true -o name)"
python3 - <<'PY' "${PVCS_JSON}" "${PODS_JSON}" "${BINDINGS}"
import json, sys

pvcs = json.loads(sys.argv[1]).get("items", [])
pods = json.loads(sys.argv[2]).get("items", [])
bindings = sys.argv[3].splitlines()

job_pvcs = [p["metadata"]["name"] for p in pvcs if p["metadata"]["name"].startswith("job-")]
assert not job_pvcs, f"expected zero job-* PVCs, found {job_pvcs}"

seed_pods = [p["metadata"]["name"] for p in pods if p["metadata"]["name"].startswith("seed-job-")]
assert not seed_pods, f"expected zero seed-job-* pods, found {seed_pods}"

assert len(bindings) == 1, f"expected one binding after re-bind, found {len(bindings)}"

assert pods, "expected at least one Sandbox agent Pod"
agent_pod = pods[0]
spec = agent_pod["spec"]
vols = {v["name"]: v for v in spec.get("volumes", [])}
assert "job-journal" in vols, f"missing job-journal volume: {list(vols)}"
jj = vols["job-journal"]
assert "persistentVolumeClaim" not in jj, f"job-journal must not be a PVC: {jj}"
ed = jj.get("emptyDir", {})
assert ed.get("medium") == "Memory" and ed.get("sizeLimit") == "4Mi", f"unexpected job-journal emptyDir: {jj}"

inits = spec.get("initContainers", [])
init_names = [c["name"] for c in inits]
assert init_names == ["tools"], f"expected only native tools sidecar in initContainers, got {init_names}"
assert inits[0].get("restartPolicy") == "Always", f"tools sidecar missing restartPolicy=Always: {inits[0]}"

agent_mounts = {m["name"]: m for m in spec["containers"][0].get("volumeMounts", [])}
assert agent_mounts.get("job-journal", {}).get("mountPath") == "/run/buzz-job", f"agent missing /run/buzz-job mount: {agent_mounts}"
tools_mounts = {m["name"]: m for m in inits[0].get("volumeMounts", [])}
assert "job-journal" not in tools_mounts, f"tools must never mount job-journal: {tools_mounts}"
assert tools_mounts.get("job-observations", {}).get("readOnly") is True, f"tools observations mount must be readOnly: {tools_mounts}"
print("K8S STATE OK: zero job-* PVCs, zero seed-job-* pods, zero check-job-journal init, Memory emptyDir on agent (10001) only", flush=True)
PY
log "SUCCESS: Full Paseo -> Order Up -> buzz-job-receiver -> buzz-relay -> buzz-sandbox-reaper -> remote buzz-agent (UID 10001/10002) k3d E2E passed!"

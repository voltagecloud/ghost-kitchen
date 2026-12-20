# Sourced after scope selection. Only a local Order Up archive needs services.
# A Kubernetes runner already owns its sidecars and an explicit PGHOST takes
# precedence. The isolated child sets PGHOST before re-entering the stage.
provision_local_services() {
  [[ -n "${KITCHEN_BASE:-}" && -z "${PGHOST:-}" && -z "${KUBERNETES_SERVICE_HOST:-}" ]] || return 0
  if ! command -v nix >/dev/null; then
    echo "Local Order Up archives require Nix to start disposable services" >&2
    exit 1
  fi
  local stage="$1"
  shift
  local packages=(nixpkgs#postgresql_17 nixpkgs#pgschema nixpkgs#valkey)
  if [[ "$stage" == integration-full ]]; then
    packages+=(nixpkgs#silo nixpkgs#minio-client)
  fi
  # Resolve the locked tools before disconnecting the runner from the network.
  # PID 1 owns the services. The kernel also tears them down on cancellation.
  exec nix shell --inputs-from . "${packages[@]}" -c \
    unshare --user --map-current-user --keep-caps --net --pid --fork --kill-child --mount-proc \
    python3 -B scripts/ci/local_services.py "$stage" "$@"
}

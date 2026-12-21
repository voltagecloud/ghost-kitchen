#!/usr/bin/env bash
# Exercise install.sh against a stub `paseo` CLI that mirrors the output of
# stock Paseo 0.19.1, 0.20.2, and 0.21.1, which match for the commands install.sh parses
# (`daemon status`, `daemon config get`, `plugin ls --json`).
#   bash voltage/paseo-setup/test-install.sh
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(mktemp -d)"
root="$(cd -P -- "$root" && pwd -P)"
trap 'rm -rf "$root"' EXIT
pass=0
ok() { pass=$((pass + 1)); printf 'ok %d - %s\n' "$pass" "$1"; }
die() { printf 'not ok - %s\n' "$1" >&2; [ -f "$root/calls" ] && sed 's/^/  call: /' "$root/calls" >&2; exit 1; }

export HOME="$root/home" PASEO_HOME="$root/home/.paseo" STUB_STATE="$root/state"
unset XDG_DATA_HOME
mkdir -p "$PASEO_HOME" "$STUB_STATE"
export PASEO_CLI="$root/paseo"
cat > "$PASEO_CLI" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
s="$STUB_STATE"
[ "$1" = --home ] && [ "$2" = "$PASEO_HOME" ] || exit 64
shift 2
echo "$*" >> "$s/../calls"
case "$*" in
  "daemon status") [ -f "$s/down" ] || echo "localDaemon: running" ;;
  "daemon config get pluginsEnabled")
    if [ -f "$s/enabled" ]; then echo '{ "path": "pluginsEnabled", "set": true, "value": true }'
    else echo '{ "path": "pluginsEnabled", "set": false }'; fi ;;
  "daemon config set pluginsEnabled true") touch "$s/enabled" ;;
  "daemon config unset pluginsEnabled") rm -f "$s/enabled" ;;
  "daemon reload") ;;
  "plugin ls --json"|"plugin ls buzz-setup --json")
    if [ -f "$s/path" ]; then
      enabled=true
      [ ! -f "$s/paused" ] || enabled=false
      jq -cn --arg path "$(cat "$s/path")" --argjson enabled "$enabled" \
        '[{id: "buzz-setup", path: $path, enabled: $enabled, status: "running"}]'
    else
      echo '[]'
    fi ;;
  "plugin install "*)
    [ -f "$s/enabled" ] || { echo "plugins are disabled" >&2; exit 1; }
    [ ! -f "$s/path" ] || { echo "already installed" >&2; exit 1; }
    parent="$(cd -P -- "$(dirname "$3")" && pwd -P)"
    printf '%s/%s' "${parent%/}" "${3##*/}" > "$s/path"
    [ ! -f "$s/fail-install" ] ;;
  "plugin remove buzz-setup")
    rm -f "$s/path"
    rm -rf "$PASEO_HOME/plugin-settings/buzz-setup" ;;
  "plugin disable buzz-setup")
    if [ -f "$s/save-before-disable" ]; then
      settings="$PASEO_HOME/plugin-settings/buzz-setup/buzz-host.json"
      jq -c --arg manager "$(cat "$s/save-before-disable")" '.values.manager = $manager' "$settings" > "$settings.pending"
      mv "$settings.pending" "$settings"
      rm "$s/save-before-disable"
    fi
    touch "$s/paused" ;;
  "plugin enable buzz-setup")
    rm -f "$s/paused"
    if [ -f "$s/fail-enable" ]; then rm "$s/fail-enable"; exit 1; fi ;;
  "plugin reload buzz-setup")
    [ -f "$s/path" ] || exit 1
    if [ -f "$s/fail-reload" ]; then rm "$s/fail-reload"; exit 1; fi ;;
  *) echo "unexpected: $*" >&2; exit 64 ;;
esac
STUB
chmod +x "$PASEO_CLI"

# A minimal bundle with the release layout; MARKER tells two builds apart.
bundle() {
  local out="$root/$1.tar.gz" src="$root/src-$1"
  mkdir -p "$src/buzz-setup/bin" "$src/buzz-setup/shared"
  echo '{ "id": "buzz-setup", "name": "Ghost Kitchen Setup" }' > "$src/buzz-setup/paseo-plugin.json"
  printf '{\n  "relay": "wss://relay.example",\n  "manager": "%s"\n}\n' "$(printf 'a%.0s' {1..64})" > "$src/buzz-setup/shared/chatgpt-target.json"
  printf '#!/bin/sh\n' > "$src/buzz-setup/bin/buzz"; chmod +x "$src/buzz-setup/bin/buzz"
  echo "$1" > "$src/buzz-setup/MARKER"
  printf '%040d\n' 1 > "$src/buzz-setup/SOURCE_REVISION"
  jq -cn --arg platform "$bundle_os" --arg arch "${2:-$bundle_arch}" --arg revision "$(cat "$src/buzz-setup/SOURCE_REVISION")" \
    '{platform: $platform, arch: $arch, sourceRevision: $revision}' > "$src/buzz-setup/shared/release.json"
  tar -czf "$out" -C "$src" buzz-setup
  if command -v sha256sum >/dev/null; then (cd "$root" && sha256sum "$1.tar.gz" > "$1.tar.gz.sha256")
  else (cd "$root" && shasum -a 256 "$1.tar.gz" > "$1.tar.gz.sha256"); fi
}
bundle_os=linux bundle_arch=arm64
if [ "$(uname -s)" = Darwin ]; then
  dir="$HOME/Library/Application Support/buzz-setup"
  bundle_os=darwin
else
  dir="$HOME/.local/share/buzz-setup"
  case "$(uname -m)" in x86_64|amd64) bundle_arch=x64 ;; esac
fi
bundle first
bundle second
bundle mismatch unsupported
settings="$PASEO_HOME/plugin-settings/buzz-setup/buzz-host.json"
manager="$(printf 'a%.0s' {1..64})"
run() { : > "$root/calls"; "$BASH" "$here/install.sh" "$@" > "$root/out" 2>&1; }
calls() { grep -c "^$1" "$root/calls" || true; }

mkdir -p "$(dirname "$settings")"
printf '{"version":1,"values":{}}\n' > "$settings"
cp "$settings" "$root/before-first"
touch "$STUB_STATE/fail-install"
if run --archive "$root/first.tar.gz" --dir "$HOME/./${dir#"$HOME"/}"; then die "a failed first install is reported"; fi
if [ -e "$dir" ] || [ -e "$STUB_STATE/path" ] || [ -e "$STUB_STATE/enabled" ] \
    || ! cmp -s "$settings" "$root/before-first"; then
  die "first-install failure restores the original state"
fi
rm -f "$STUB_STATE/fail-install"
ok "a failed first install clears its registration and restores settings and the global switch"

run --archive "$root/first.tar.gz" || { cat "$root/out" >&2; die "fresh install succeeds"; }
[ "$(cat "$dir/MARKER")" = first ] || die "fresh install extracts the bundle into the default folder"
[ "$(cat "$STUB_STATE/path")" = "$dir" ] || die "fresh install registers the bundle folder"
[ "$(calls 'daemon config set pluginsEnabled true')" = 1 ] || die "fresh install enables plugins"
[ "$(cat "$settings")" = "{\"version\":1,\"values\":{\"enabled\":true,\"bundleDirectory\":\"$dir\",\"relay\":\"wss://relay.example\",\"manager\":\"$manager\"}}" ] \
  || die "fresh install saves enabled settings with the bundle defaults"
[ "$(stat -c %a "$settings" 2>/dev/null || stat -f %Lp "$settings")" = 600 ] || die "settings are owner-only"
ok "fresh install extracts, registers, enables plugins, and saves settings"

new_manager="$(printf 'b%.0s' {1..64})"
printf '%s\n' "$new_manager" > "$STUB_STATE/save-before-disable"
run --archive "$root/second.tar.gz" --relay wss://staging.example || { cat "$root/out" >&2; die "update succeeds"; }
[ "$(cat "$dir/MARKER")" = second ] || die "update replaces the bundle in place"
[ "$(calls 'plugin install')" = 0 ] && [ "$(calls 'plugin remove')" = 0 ] && [ "$(calls 'daemon reload')" = 0 ] \
  || die "update reloads without reinstalling or restarting the daemon"
[ "$(calls 'plugin disable buzz-setup')" = 1 ] && [ "$(calls 'plugin enable buzz-setup')" = 1 ] \
  || die "settings update stops and restarts the plugin"
grep -q '"relay":"wss://staging.example"' "$settings" || die "--relay overrides the relay"
grep -q "\"manager\":\"$new_manager\"" "$settings" || die "--relay keeps the manager saved before the plugin paused"
ok "update replaces the bundle in place and reloads"

revision="$(printf '%040d' 1)"
other_revision="$(printf '%040d' 2)"
run --archive "$root/second.tar.gz" --tag "buzz-cli-${revision:0:12}" --revision "$revision" \
  || die "the checked release installs"
if run --archive "$root/first.tar.gz" --revision "$other_revision"; then die "a different archive revision is rejected"; fi
grep -q 'archive does not match the checked release revision' "$root/out" || die "revision mismatch is reported"
[ "$(calls 'plugin reload')" = 0 ] && [ "$(cat "$dir/MARKER")" = second ] || die "a mismatched revision leaves the installed bundle running"
if run --archive "$root/first.tar.gz" --tag buzz-cli-bbbbbbbbbbbb --revision "$revision"; then die "pinning a different tag fails"; fi
grep -q 'tag does not match' "$root/out" || die "tag mismatch is reported"
ok "a checked bundle tag and full archive revision are enforced before reload"

touch -t 202001010000 "$settings"
cp -p "$settings" "$root/before-rerun"
run --archive "$root/first.tar.gz" || die "rerun succeeds"
grep -q '"relay":"wss://staging.example"' "$settings" || die "rerun keeps the saved relay"
[ ! "$settings" -nt "$root/before-rerun" ] && [ "$(calls 'plugin reload buzz-setup')" = 1 ] \
  || die "routine update reloads the plugin without rewriting settings"
[ -z "$(find "$(dirname "$dir")" -maxdepth 1 -name '.buzz-setup-stage.*')" ] || die "staging folders are removed"
ok "rerun keeps saved settings and leaves no staging folders"

mkdir "$root/unrelated"
touch "$root/unrelated/keep"
if run --archive "$root/second.tar.gz" --dir "$root/unrelated"; then die "another destination is rejected"; fi
[ -f "$root/unrelated/keep" ] && [ "$(cat "$STUB_STATE/path")" = "$dir" ] || die "another destination is preserved"
ok "an alternate destination leaves the current install intact"

saved="$(cat "$settings")"
touch "$STUB_STATE/fail-enable"
if run --archive "$root/second.tar.gz" --relay wss://failed.example; then die "a failed reload is reported"; fi
[ "$(cat "$dir/MARKER")" = first ] && [ "$(cat "$settings")" = "$saved" ] \
  && [ "$(calls 'plugin enable buzz-setup')" = 2 ] || die "rollback restores and reloads the original plugin"
ok "a failed reload restores the bundle and settings"

if run --archive "$root/mismatch.tar.gz"; then die "a wrong-platform bundle fails"; fi
grep -q 'does not match this host' "$root/out" || die "the archive mismatch is reported"
[ "$(cat "$dir/MARKER")" = first ] || die "a wrong-platform bundle leaves the current bundle installed"
ok "a wrong-platform bundle fails before replacing the current bundle"

cp "$root/first.tar.gz.sha256" "$root/second.tar.gz.sha256"
if run --archive "$root/second.tar.gz"; then die "a checksum mismatch fails"; fi
grep -q 'SHA-256 mismatch' "$root/out" || die "a checksum mismatch is reported"
[ "$(calls 'plugin')" = 0 ] && [ "$(calls 'daemon config set')" = 0 ] || die "a checksum mismatch changes nothing in Paseo"
ok "a checksum mismatch fails before any change"

touch "$STUB_STATE/down"
if run --archive "$root/first.tar.gz"; then die "a stopped daemon fails"; fi
grep -q 'Open the Paseo desktop app' "$root/out" || die "a stopped daemon is reported"
rm "$STUB_STATE/down"
ok "a stopped daemon fails with guidance"

if run --archive "$root/first.tar.gz" --manager "$manager"$'\ntrailing'; then die "an invalid manager key fails"; fi
grep -q 'invalid manager public key' "$root/out" || die "an invalid manager key is reported"
ok "an invalid manager key is rejected"

mkdir "$root/bin"
unset BUZZ_SETUP_REPO
cat > "$root/bin/gh" <<'STUB'
#!/usr/bin/env bash
record_repo() {
  local action="$2"
  while [ "$#" -gt 0 ] && [ "$1" != -R ]; do shift; done
  printf '%s %s\n' "$action" "${2:-missing}" >> "$STUB_STATE/repos"
}
case "$1 $2" in
  "auth status") exit 0 ;;
  "release list")
    record_repo "$@"
    printf '%s\n' "$@" | grep -Fxq -- --exclude-drafts || exit 64
    if printf '%s\n' "$@" | grep -Fxq -- --exclude-pre-releases; then exit 64; fi
    printf '%s\n' buzz-cli-new buzz-cli-old ;;
  "release view")
    record_repo "$@"
    if [ "$3" != buzz-cli-new ]; then touch "$STUB_STATE/used-older-release"; fi
    if [ -e "$STUB_STATE/view-error" ]; then exit 1; fi
    printf 'buzz-setup-%s.tar.gz\n' linux-x86_64 linux-aarch64 macos-arm64 ;;
  "release download")
    record_repo "$@"
    exit 1 ;; # Stop before any installation.
  *) exit 64 ;;
esac
STUB
chmod +x "$root/bin/gh"
export PATH="$root/bin:$PATH"
check_release_repo() {
  : > "$STUB_STATE/repos"
  if run; then die "the stub download must stop the install"; fi
  [ "$(cat "$STUB_STATE/repos")" = "$(printf '%s %s\n' list "$1" view "$1" download "$1")" ] \
    || die "all release requests must use $1"
}
check_release_repo voltagecloud/ghost-kitchen-releases
BUZZ_SETUP_REPO=example/mirror check_release_repo example/mirror
ok "discovery excludes drafts and keeps prereleases on ghost-kitchen-releases and mirrors"

touch "$STUB_STATE/view-error"
if run; then die "a release API error stops the install"; fi
grep -q 'could not inspect release buzz-cli-new' "$root/out" || die "the release API error is reported"
[ ! -e "$STUB_STATE/used-older-release" ] || die "the installer does not select an older release after an API error"
ok "a failed release lookup stops version discovery"

printf '1..%d\n' "$pass"

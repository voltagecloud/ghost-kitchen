#!/usr/bin/env bash
# Install or update Ghost Kitchen Setup in the Paseo desktop app on this computer.
#
# Run it from a checkout of voltagecloud/ghost-kitchen: bash voltage/paseo-setup/install.sh
# See README.md.
#
# The script downloads the newest published buzz-cli Setup bundle for this platform from
# voltagecloud/ghost-kitchen-releases with `gh`,
# verifies its SHA-256, extracts it into a permanent folder, installs it in the
# running Paseo daemon, and saves the Ghost Kitchen Setup connection settings. Run it
# again to update; it replaces the bundle in place and keeps your settings.
#
# Options (pass after `bash -s --` when piping):
#   --archive PATH  Install this bundle instead of downloading one. PATH.sha256
#                   must sit next to it.
#   --tag TAG       Download this release instead of the newest one.
#   --revision SHA  Require the bundle to come from this full Git revision.
# Supports revision-pinned updates with --revision.
#   --relay URL     Ghost Kitchen relay URL (default: saved value, then the bundle's).
#   --manager HEX   Sandbox manager public key (default: saved value, then the
#                   bundle's).
#   --dir DIR       Bundle folder for a new install (default: a per-user data folder).
#
# Environment: PASEO_CLI (path to Paseo's `paseo` CLI), PASEO_HOME (default
# ~/.paseo), BUZZ_SETUP_REPO (mirror override; default
# voltagecloud/ghost-kitchen-releases).
set -euo pipefail

# The whole script is one function, so a piped copy is fully read before any
# command can consume standard input.
main() {
PLUGIN_ID=buzz-setup
# The plugin manifest enforces this range; failed installation rolls back.
printf 'Ghost Kitchen Setup: this release requires Paseo 0.19.x, 0.20.x, or 0.21.x on the host and app.\n' >&2
SETTINGS_ID=buzz-host
REPO="${BUZZ_SETUP_REPO:-voltagecloud/ghost-kitchen-releases}"
PASEO_HOME="${PASEO_HOME:-$HOME/.paseo}"
archive="" tag="" revision="" relay="" manager="" dir=""

fail() { printf 'buzz-setup install: %s\n' "$*" >&2; exit 1; }
say() { printf '==> %s\n' "$*" >&2; }

while [ $# -gt 0 ]; do
  case "$1" in
    --archive|--tag|--revision|--relay|--manager|--dir)
      [ $# -ge 2 ] || fail "$1 needs a value"
      case "$1" in
        --archive) archive="$2" ;; --tag) tag="$2" ;; --revision) [ -n "$2" ] || fail "--revision needs a value"; revision="$2" ;; --relay) relay="$2" ;;
        --manager) manager="$2" ;; --dir) dir="$2" ;;
      esac
      shift 2 ;;
    -h|--help) echo "usage: install.sh [--archive PATH] [--tag TAG] [--revision SHA] [--relay URL] [--manager HEX] [--dir DIR]"; exit 0 ;;
    *) fail "unknown option: $1" ;;
  esac
done

if [ -n "$revision" ]; then
  [[ "$revision" =~ ^[0-9a-f]{40}$ ]] || fail "--revision must be a full Git SHA"
  if [ -n "$tag" ]; then
    [ "$tag" = "buzz-cli-${revision:0:12}" ] || fail "--tag does not match --revision"
  elif [ -z "$archive" ]; then
    fail "--revision requires --tag or --archive"
  fi
fi

case "$(uname -s)/$(uname -m)" in
  Linux/x86_64|Linux/amd64) platform=linux-x86_64; bundle_os=linux; bundle_arch=x64 ;;
  Linux/aarch64|Linux/arm64) platform=linux-aarch64; bundle_os=linux; bundle_arch=arm64 ;;
  Darwin/arm64) platform=macos-arm64; bundle_os=darwin; bundle_arch=arm64 ;;
  *) fail "no Ghost Kitchen Setup bundle for $(uname -s) $(uname -m)" ;;
esac
asset="buzz-setup-$platform.tar.gz"

command -v jq >/dev/null || fail "install jq, then run this again."

# Paseo's CLI drives the running desktop daemon.
paseo="${PASEO_CLI:-}"
if [ -z "$paseo" ]; then
  for candidate in "$(command -v paseo || true)" \
    /Applications/Paseo.app/Contents/Resources/bin/paseo \
    "$HOME/Applications/Paseo.app/Contents/Resources/bin/paseo"; do
    if [ -n "$candidate" ] && [ -x "$candidate" ]; then paseo="$candidate"; break; fi
  done
fi
[ -n "$paseo" ] || fail "Paseo's 'paseo' CLI was not found. Install the Paseo desktop app, or set PASEO_CLI to its resources/bin/paseo."
paseo_local() { "$paseo" --home "$PASEO_HOME" "$@"; }
daemon_status="$(paseo_local daemon status)" || fail "could not check the local Paseo daemon"
grep -q '^localDaemon: running$' <<< "$daemon_status" \
  || fail "the Paseo daemon is not running. Open the Paseo desktop app, then run this again."

lock="$PASEO_HOME/.buzz-setup-install.lock"
mkdir "$lock" || fail "could not lock $lock. If no installer is running, remove the lock directory and retry."
work=""
stage="" previous="" settings_backup="" next_settings=""
bundle_placed=false installing=false settings_changed=false
paused_existing=false resume_started=false enabled_globally=false
settings_folder="$PASEO_HOME/plugin-settings/$PLUGIN_ID"
settings="$settings_folder/$SETTINGS_ID.json"

configured_path() {
  local installed
  installed="$(paseo_local plugin ls --json)" || return 1
  jq -er --arg id "$PLUGIN_ID" 'map(select(.id == $id)) | first.path // ""' <<< "$installed"
}

undo_registration() {
  local registered removed=false
  registered="$(configured_path)" || return 1
  [ -n "$registered" ] || return 0
  [ "$registered" = "$dir" ] || return 1

  # Paseo removes the settings folder on uninstall. Keep any pre-existing settings.
  if [ -d "$settings_folder" ]; then
    mv "$settings_folder" "$lock/settings" || return 1
  fi
  if paseo_local plugin remove "$PLUGIN_ID" >/dev/null; then removed=true; fi
  if [ -d "$lock/settings" ]; then
    if [ -e "$settings_folder" ] || ! mv "$lock/settings" "$settings_folder"; then
      say "Could not restore the settings folder. The backup is at $lock/settings"
      return 1
    fi
  fi
  [ "$removed" = true ]
}

cleanup() {
  local status=$?
  if [ "$status" -ne 0 ]; then
    local registration_removed=true
    if [ "$installing" = true ] && ! undo_registration; then
      registration_removed=false
      say "Could not undo the registration. Rerun the installer with the bundle at $dir."
    fi

    local settings_paused=true
    if [ "$resume_started" = true ] && ! paseo_local plugin disable "$PLUGIN_ID" >/dev/null; then
      settings_paused=false
    fi
    if [ "$settings_changed" = true ] && [ "$registration_removed" = true ] \
        && [ "$settings_paused" = true ] && [ -f "$settings" ] \
        && [ "$(cat "$settings")" = "$new_settings" ]; then
      if [ -n "$settings_backup" ]; then
        mv -f "$settings_backup" "$settings" || {
          say "Could not restore the settings. The backup is at $settings_backup"
          settings_backup=""
        }
      else
        rm -f "$settings"
      fi
    fi

    if [ "$registration_removed" = false ] || [ "$settings_paused" = false ]; then
      if [ -n "$previous" ]; then
        say "The previous bundle is at $previous"
        stage=""
      fi
    else
      if [ "$bundle_placed" = true ] && ! mv "$dir" "$stage/failed"; then
        say "Could not move the failed bundle at $dir"
      fi
      if [ -n "$previous" ] && [ -d "$previous" ]; then
        if [ -e "$dir" ] || ! mv "$previous" "$dir"; then
          say "Could not restore the bundle. The backup is at $previous"
          stage=""
        elif [ "$installing" = false ] && [ "$paused_existing" = false ]; then
          paseo_local plugin reload "$PLUGIN_ID" >/dev/null \
            || say "Reload Ghost Kitchen Setup in Paseo after restoring the backup."
        fi
      fi
      if [ "$paused_existing" = true ] && [ -n "$stage" ]; then
        paseo_local plugin enable "$PLUGIN_ID" >/dev/null \
          || say "Enable Ghost Kitchen Setup in Paseo after restoring the backup."
      fi
    fi
    if [ "$enabled_globally" = true ]; then
      if [ "$plugins_configured" = true ]; then
        paseo_local daemon config set pluginsEnabled false >/dev/null \
          || say "Could not restore the Paseo plugins switch."
      else
        paseo_local daemon config unset pluginsEnabled >/dev/null \
          || say "Could not restore the Paseo plugins switch."
      fi
    fi
  fi
  if [ -n "$work" ]; then rm -rf "$work"; fi
  if [ -n "$stage" ]; then rm -rf "$stage"; fi
  if [ -n "$settings_backup" ]; then rm -f "$settings_backup"; fi
  if [ -n "$next_settings" ]; then rm -f "$next_settings"; fi
  if [ ! -d "$lock/settings" ]; then rmdir "$lock"; fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
work="$(mktemp -d)"

if [ -z "$archive" ]; then
  command -v gh >/dev/null || fail "GitHub CLI 'gh' is required to download the Setup bundle (or pass --archive)."
  gh auth status >/dev/null 2>&1 || fail "run 'gh auth login' with an account that can read $REPO, then run this again."
  if [ -z "$tag" ]; then
    # CLI releases are prereleases, so `gh release download` without a tag
    # cannot select them. Take the newest one that carries this asset.
    candidates="$(gh release list -R "$REPO" --exclude-drafts --limit 30 --json tagName \
        --jq '.[].tagName | select(startswith("buzz-cli-"))')" || fail "could not list releases for $REPO"
    while IFS= read -r candidate; do
      [ -n "$candidate" ] || continue
      assets="$(gh release view "$candidate" -R "$REPO" --json assets --jq '.assets[].name')" \
        || fail "could not inspect release $candidate"
      if grep -Fxq "$asset" <<< "$assets"; then
        tag="$candidate"; break
      fi
    done <<< "$candidates"
    [ -n "$tag" ] || fail "no $REPO release carries $asset"
  fi
  say "Downloading $asset from $tag"
  gh release download "$tag" -R "$REPO" -D "$work" -p "$asset" -p "$asset.sha256"
  archive="$work/$asset"
fi
[ -f "$archive" ] || fail "archive not found: $archive"
[ -f "$archive.sha256" ] || fail "checksum file not found: $archive.sha256"

if command -v sha256sum >/dev/null; then actual="$(sha256sum "$archive" | cut -d' ' -f1)"
else actual="$(shasum -a 256 "$archive" | cut -d' ' -f1)"; fi
expected="$(cut -d' ' -f1 "$archive.sha256" | head -n1)"
[ -n "$expected" ] && [ "$actual" = "$expected" ] \
  || fail "SHA-256 mismatch for $(basename "$archive"): expected ${expected:-nothing}, got $actual"

config="$(paseo_local daemon config get pluginsEnabled)"
plugins_enabled="$(jq -r '.value == true' <<< "$config")"
plugins_configured="$(jq -r '.set == true' <<< "$config")"
installed_path="$(configured_path)"
if [ -n "$installed_path" ]; then
  [ -z "$dir" ] || [ "${dir%/}" = "$installed_path" ] \
    || fail "Ghost Kitchen Setup is already installed at $installed_path. Omit --dir to update it there."
  dir="$installed_path"
elif [ -z "$dir" ]; then
  if [ "$platform" = macos-arm64 ]; then
    dir="$HOME/Library/Application Support/buzz-setup"
  else
    dir="${XDG_DATA_HOME:-$HOME/.local/share}/buzz-setup"
  fi
fi
dir="${dir%/}"
case "$dir" in /*) ;; *) fail "--dir must be an absolute path to a bundle folder" ;; esac
case "${dir##*/}" in ""|.|..) fail "--dir must name a bundle folder" ;; esac
parent="$(dirname "$dir")"
mkdir -p "$parent"
if [ -z "$installed_path" ]; then
  # Paseo normalizes the source path before persisting the registration.
  parent="$(cd -P -- "$parent" && pwd -P)"
  dir="${parent%/}/${dir##*/}"
fi

is_bundle() {
  [ -f "$1/SOURCE_REVISION" ] && [ -x "$1/bin/buzz" ] \
    && jq -e --arg id "$PLUGIN_ID" '.id == $id' "$1/paseo-plugin.json" >/dev/null 2>&1
}
if [ -e "$dir" ] || [ -L "$dir" ]; then
  if [ -L "$dir" ] || ! is_bundle "$dir"; then
    fail "destination is not a Ghost Kitchen Setup release bundle: $dir"
  fi
fi

# Stage beside the destination so the swap uses one filesystem.
stage="$(mktemp -d "$parent/.buzz-setup-stage.XXXXXX")"
tar -xzf "$archive" -C "$stage"
bundle="$stage/buzz-setup"
is_bundle "$bundle" || fail "the archive does not contain a Ghost Kitchen Setup release bundle"
jq -e --arg os "$bundle_os" --arg arch "$bundle_arch" \
  '.platform == $os and .arch == $arch' "$bundle/shared/release.json" >/dev/null \
  || fail "the archive does not match this host ($platform)"
if [ -n "$revision" ]; then
  [ "$(cat "$bundle/SOURCE_REVISION")" = "$revision" ] &&
    jq -e --arg revision "$revision" '.sourceRevision == $revision' "$bundle/shared/release.json" >/dev/null \
    || fail "the archive does not match the checked release revision"
fi

# Connection target: option, then saved setting, then the bundle's default.
read_settings() {
  if [ -f "$settings" ]; then
    jq -ec 'select(.version == 1 and (.values | type == "object"))' "$settings"
  else
    printf '%s\n' '{"version":1,"values":{}}'
  fi
}
saved="$(read_settings)" || fail "could not read Ghost Kitchen Setup settings at $settings"
relay_option="$relay" manager_option="$manager"
resolve_settings() {
  relay="$relay_option" manager="$manager_option"
  [ -n "$relay" ] || relay="$(jq -r '.values.relay // ""' <<< "$saved")"
  [ -n "$manager" ] || manager="$(jq -r '.values.manager // ""' <<< "$saved")"
  [ -n "$relay" ] || relay="$(jq -er .relay "$bundle/shared/chatgpt-target.json")"
  [ -n "$manager" ] || manager="$(jq -er .manager "$bundle/shared/chatgpt-target.json")"
  [[ "$relay" =~ ^wss?://[^[:space:]]+$ ]] || fail "invalid relay URL"
  [[ "$manager" =~ ^[a-f0-9]{64}$ ]] || fail "invalid manager public key"
  new_settings="$(jq -c --arg dir "$dir" --arg relay "$relay" --arg manager "$manager" \
    '.values += {enabled: true, bundleDirectory: $dir, relay: $relay, manager: $manager}' \
    <<< "$saved")"
}
resolve_settings

if [ "$plugins_enabled" != true ]; then
  say "Enabling Paseo plugins"
  enabled_globally=true
  paseo_local daemon config set pluginsEnabled true >/dev/null
  paseo_local daemon reload >/dev/null
  [ "$(configured_path)" = "$installed_path" ] \
    || fail "The Ghost Kitchen Setup registration changed during installation. Run the installer again."
fi

if [ -n "$installed_path" ]; then
  installed="$(paseo_local plugin ls "$PLUGIN_ID" --json)"
  jq -e 'first.enabled == true' <<< "$installed" >/dev/null \
    || fail "Enable Ghost Kitchen Setup in Paseo before updating it."
  if [ "$new_settings" != "$saved" ]; then
    # Stop the plugin before reading and writing its settings. The running
    # plugin owns settings writes until Paseo has stopped its process.
    paused_existing=true
    paseo_local plugin disable "$PLUGIN_ID" >/dev/null
    saved="$(read_settings)" || fail "could not read Ghost Kitchen Setup settings at $settings"
    resolve_settings
  fi
fi

if [ "$new_settings" != "$saved" ]; then
  (umask 077; mkdir -p "$settings_folder")
  if [ -f "$settings" ]; then
    settings_backup="$(mktemp "$settings.previous.XXXXXX")"
    cat "$settings" > "$settings_backup"
  fi
  next_settings="$(mktemp "$settings.XXXXXX")"
  printf '%s\n' "$new_settings" > "$next_settings"
  mv -f "$next_settings" "$settings"
  settings_changed=true
fi

say "Installing the bundle in $dir"
if [ -e "$dir" ]; then
  previous="$stage/previous"
  mv "$dir" "$previous"
fi
mv "$bundle" "$dir"
bundle_placed=true

if [ -z "$installed_path" ]; then
  installing=true
  paseo_local plugin install "$dir" >/dev/null
elif [ "$paused_existing" = true ]; then
  resume_started=true
  paseo_local plugin enable "$PLUGIN_ID" >/dev/null
elif ! paseo_local plugin reload "$PLUGIN_ID" >/dev/null; then
  fail "Ghost Kitchen Setup did not reload"
fi
installed="$(paseo_local plugin ls "$PLUGIN_ID" --json)"
jq -e 'first.status == "running"' <<< "$installed" >/dev/null \
  || fail "Ghost Kitchen Setup did not start. Open Settings → Plugins → Ghost Kitchen Setup to see the error."
say "Ghost Kitchen Setup $(cut -c1-12 "$dir/SOURCE_REVISION") is running against $relay"
say "Open Ghost Kitchen Setup in Paseo, then choose Check Ghost Kitchen access."
}

main "$@"

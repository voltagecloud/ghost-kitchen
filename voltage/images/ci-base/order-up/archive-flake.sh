#!/usr/bin/env bash
# Save a flake's locked inputs and Nix's runtime closure for offline use.
set -euo pipefail
flake=${1:?} out=${2:?}
export NIX_CONFIG='experimental-features = nix-command flakes'

mkdir -p "$out/runner/flake-inputs" "$out/nix-closure" "$out/bin"
cp "$flake/flake.lock" "$out/runner/flake.lock"
nix flake archive --json --no-update-lock-file "path:$flake" > /tmp/archive.json
# The flake's own source is first. Verification supplies the candidate instead.
nix eval --raw --impure --expr '
  let
    inputs = node: builtins.concatMap (i: [ i.path ] ++ inputs i) (builtins.attrValues (node.inputs or { }));
    paths = inputs (builtins.fromJSON (builtins.readFile /tmp/archive.json));
  in builtins.concatStringsSep "\n" (builtins.attrNames (builtins.listToAttrs (map (p: { name = builtins.unsafeDiscardStringContext p; value = 1; }) paths))) + "\n"
' > "$out/runner/flake-inputs.paths"
test -s "$out/runner/flake-inputs.paths"
mapfile -t paths < "$out/runner/flake-inputs.paths"
nix copy --to "file://$out/runner/flake-inputs?compression=zstd" "${paths[@]}"

nix=$(readlink -f "$(command -v nix)")
nix-store --query --requisites "$nix" | while read -r path; do
  cp -a "$path" "$out/nix-closure/"
done
ln -s "$nix" "$out/bin/nix"
chmod -R a+rX "$out"

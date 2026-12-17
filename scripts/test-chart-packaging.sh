#!/usr/bin/env bash
set -euo pipefail
chart="${1:?chart directory is required}"
test_dir="$(mktemp -d)"
trap 'rm -rf "$test_dir"' EXIT
cp "$chart/values.yaml" "$test_dir/source-values.yaml"

# Order Up receives a source-only checkout. Helm requires subcharts even
# when checking only the packaged parent values. Keep the real parent and
# give it metadata-only dependencies in a throwaway copy. GitHub builds
# and tests the complete chart with the downloaded dependencies.
package_input="$chart"
if [[ -n ${KITCHEN_BASE:-} && ! -e "$chart/charts" && ! -L "$chart/charts" ]]; then
  package_input="$test_dir/parent"
  cp -R "$chart" "$package_input"
  env -u GEM_HOME -u GEM_PATH -u RUBYLIB -u RUBYOPT ruby -ryaml - "$package_input" <<'RUBY'
Dir.chdir(ARGV.fetch(0))
Dir.mkdir('charts')
YAML.load_file('Chart.lock').fetch('dependencies').each do |dep|
  name = dep.fetch('name')
  raise 'invalid dependency name' unless /\A[a-z0-9][a-z0-9-]*\z/.match?(name)
  Dir.mkdir("charts/#{name}")
  metadata = { 'apiVersion' => 'v2', 'name' => name, 'version' => dep.fetch('version') }
  File.write("charts/#{name}/Chart.yaml", YAML.dump(metadata))
end
RUBY
fi

for scenario in upstream fork override; do
  case "$scenario" in
    upstream) repository=ghcr.io/voltagecloud/ghost-kitchen; tag='' ;;
    fork) repository=GHCR.IO/VoltageCloud/Ghost-Kitchen; tag=main ;;
    override) repository=GHCR.IO/Custom/Relay; tag=release-123 ;;
  esac
  destination="$test_dir/$scenario"
  mkdir -p "$destination"
  scripts/package-chart.sh "$package_input" "$repository" "$tag" "$destination"
  helm show values "$destination"/*.tgz > "$destination/values.yaml"
  env -u GEM_HOME -u GEM_PATH -u RUBYLIB -u RUBYOPT ruby -ryaml - \
    "$test_dir/source-values.yaml" "$destination/values.yaml" "$repository" "$tag" <<'RUBY'
source = YAML.load_file(ARGV.fetch(0))
packaged = YAML.load_file(ARGV.fetch(1))
expected = source.dup
expected['image'] = source.fetch('image').merge('repository' => ARGV.fetch(2).downcase)
expected['image']['tag'] = ARGV.fetch(3) unless ARGV.fetch(3).empty?
raise 'packaged values do not match the selected image' unless packaged == expected
RUBY
done
cmp "$package_input/values.yaml" "$test_dir/source-values.yaml"

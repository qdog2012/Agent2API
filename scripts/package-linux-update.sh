#!/usr/bin/env bash
set -euo pipefail

arch=${1:-}
case "$arch" in
  amd64|arm64) ;;
  *) echo 'Usage: bash scripts/package-linux-update.sh <amd64|arm64> [output directory]' >&2; exit 2 ;;
esac

output=${2:-target/linux-update}
mkdir -p -- "$output"
output=$(cd -- "$output" && pwd)
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT

docker buildx build --platform "linux/$arch" --target bundle \
  --output "type=local,dest=$stage" "$repo"

bundle="$stage/bundle"
test -x "$bundle/agent2api-server"
test -f "$bundle/ui/index.html"
for entry in install.sh agent2api.service agent2api.env.example; do
  sed 's/\r$//' "$repo/packaging/linux/$entry" > "$bundle/$entry"
done
chmod 755 "$bundle/install.sh"

name="agent2api-server-linux-$arch.tar.gz"
tar -C "$bundle" -czf "$stage/$name" \
  agent2api-server ui LICENSE licenses install.sh agent2api.service agent2api.env.example
(cd -- "$stage" && sha256sum "$name" > "$name.sha256")
mv -- "$stage/$name" "$stage/$name.sha256" "$output/"
echo "$output/$name"
echo "$output/$name.sha256"

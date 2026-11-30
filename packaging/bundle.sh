#!/bin/bash
# MCPB selects the OS. The launch scripts in the bundle select the CPU.
set -euo pipefail

version=${GITHUB_REF_NAME#v}
root=$(cd -- "$(dirname "$0")/.." >/dev/null && pwd)
cd "$root"
mcpb=${MCPB:-mcpb}
out=$root/release
stage=$(mktemp -d)
server=$stage/server
mkdir -p "$server" "$out"

python3 packaging/release.py stage-manifest "$stage/manifest.json" "$version"

targets=(
  x86_64-unknown-linux-gnu
  aarch64-unknown-linux-gnu
  x86_64-apple-darwin
  aarch64-apple-darwin
  x86_64-pc-windows-msvc
)
for target in "${targets[@]}"; do
  src=$root/artifacts/bin-$target
  archive=
  for candidate in "$src"/*.tar.gz "$src"/*.zip; do
    if [[ -f "$candidate" ]]; then
      archive=$candidate
      break
    fi
  done
  if [[ -z "$archive" || ! -f "$archive.sha256" ]]; then
    printf 'missing archive for %s\n' "$target" >&2
    exit 1
  fi
  cp "$archive" "$archive.sha256" "$out/"
  if [[ "$target" == *windows* ]]; then
    cp "$src/whatsapp-mcp.exe" "$server/whatsapp-mcp-$target.exe"
  else
    cp "$src/whatsapp-mcp" "$server/whatsapp-mcp-$target"
    chmod +x "$server/whatsapp-mcp-$target"
  fi
done

cp mcpb/launch-linux.sh "$server/whatsapp-mcp-linux"
cp mcpb/launch-darwin.sh "$server/whatsapp-mcp-darwin"
chmod +x "$server/whatsapp-mcp-linux" "$server/whatsapp-mcp-darwin"

"$mcpb" validate "$stage/manifest.json"
"$mcpb" pack "$stage" "$out/whatsapp-mcp-$version.mcpb"
python3 packaging/release.py fill-server-json \
  "$out/whatsapp-mcp-$version.mcpb" \
  "$out/server.json" \
  "$version"
# HEAD is the tag that started the workflow. --current is that tag, not the highest one.
git-cliff --current --strip header --output "$root/notes.md"
rm -rf "$stage"

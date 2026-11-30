#!/bin/bash
# Archive the release binary, the readme, and the license. Writes into dist/.
set -euo pipefail

target=$1
version=${2#v}
root=$(cd -- "$(dirname "$0")/.." >/dev/null && pwd)
bin="$root/target/$target/release/whatsapp-mcp"
if [[ ! -f "$bin" ]]; then
  printf 'missing %s\n' "$bin" >&2
  exit 1
fi

stage=$(mktemp -d)
cp "$bin" "$stage/whatsapp-mcp"
chmod +x "$stage/whatsapp-mcp"
if [[ -f "$root/README.md" ]]; then
  cp "$root/README.md" "$stage/README.md"
else
  cp "$root/crates/whatsapp-mcp/README.md" "$stage/README.md"
fi
cp "$root/LICENSE" "$stage/LICENSE"

out="$root/dist"
mkdir -p "$out"
name="whatsapp-mcp-${version}-${target}.tar.gz"
tar -C "$stage" -czf "$out/$name" whatsapp-mcp README.md LICENSE
(
  cd "$out"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$name"
  else
    shasum -a 256 "$name"
  fi
) > "$out/$name.sha256"
cp "$stage/whatsapp-mcp" "$out/whatsapp-mcp"
rm -rf "$stage"

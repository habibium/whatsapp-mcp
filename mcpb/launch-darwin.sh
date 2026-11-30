#!/bin/sh
# MCPB selects the OS. This picks the macOS CPU it was packed with.
set -eu
dir=$(cd -- "$(dirname "$0")" >/dev/null && pwd)
case $(uname -m) in
  aarch64 | arm64)
    exec "$dir/whatsapp-mcp-aarch64-apple-darwin" "$@"
    ;;
  x86_64 | amd64)
    exec "$dir/whatsapp-mcp-x86_64-apple-darwin" "$@"
    ;;
  *)
    printf 'whatsapp-mcp: no macOS binary for %s\n' "$(uname -m)" >&2
    exit 1
    ;;
esac

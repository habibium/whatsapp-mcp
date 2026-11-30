#!/bin/bash
set -euo pipefail

: "${TAP_TOKEN:?HOMEBREW_TAP_TOKEN is empty}"
version=${GITHUB_REF_NAME#v}
root=$(cd -- "$(dirname "$0")/.." >/dev/null && pwd)
cd "$root"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

gh release download "$GITHUB_REF_NAME" --pattern '*.tar.gz.sha256' --dir "$work"
python3 packaging/release.py render-formula "$version" "$work" "$work/whatsapp-mcp.rb"

repo=habibium/homebrew-tap
path=Formula/whatsapp-mcp.rb
branch=$(GH_TOKEN="$TAP_TOKEN" gh api "repos/$repo" --jq .default_branch)
branch=${branch//$'\n'/}
sha=""
if sha=$(GH_TOKEN="$TAP_TOKEN" gh api "repos/$repo/contents/${path}?ref=${branch}" --jq .sha); then
  sha=${sha//$'\n'/}
else
  sha=""
fi
if [[ -z "$sha" || "$sha" == "null" ]]; then
  sha=""
fi
python3 packaging/release.py tap-body "$work/whatsapp-mcp.rb" "$version" "$branch" "$sha" "$work/tap.json"
GH_TOKEN="$TAP_TOKEN" gh api --method PUT "repos/$repo/contents/$path" --input "$work/tap.json"

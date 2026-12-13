# Checks the workspace the way CI will
check:
    cargo fmt --all --check
    cargo +stable clippy --workspace --all-targets --all-features -- -D warnings
    cargo test --workspace

# Commit and tag v<version> on a clean main. Does not push.
release version:
    #!/usr/bin/env bash
    set -euo pipefail
    version={{quote(version)}}
    if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
        printf 'version must look like 0.1.0\n' >&2
        exit 1
    fi
    branch=$(git branch --show-current)
    if [[ "$branch" != "main" ]]; then
        printf 'release runs from main (this is %s)\n' "$branch" >&2
        exit 1
    fi
    if [[ -n "$(git status --porcelain)" ]]; then
        printf 'working tree is not clean\n' >&2
        exit 1
    fi
    if git rev-parse --verify --quiet "refs/tags/v${version}" >/dev/null; then
        printf 'tag v%s already exists\n' "$version" >&2
        exit 1
    fi
    python3 packaging/release.py set-version "$version"
    cargo +stable check --workspace --offline
    git-cliff --tag "v${version}" --output CHANGELOG.md
    # the template leaves blank lines at the end
    printf '%s\n' "$(cat CHANGELOG.md)" > CHANGELOG.md
    git add Cargo.toml Cargo.lock crates/whatsapp-mcp/Cargo.toml mcpb/manifest.json server.json CHANGELOG.md
    git commit -m "chore: release v${version}"
    git tag "v${version}"

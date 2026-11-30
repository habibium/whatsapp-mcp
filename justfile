# Checks the workspace the way CI will
check:
    cargo fmt --all --check
    cargo +stable clippy --workspace --all-targets --all-features -- -D warnings
    cargo test --workspace --all-features

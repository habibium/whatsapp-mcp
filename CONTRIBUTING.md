# Contributing

## Build

Install a current stable Rust. From the repository root:

```sh
cargo build --release -p whatsapp-mcp
```

The binary is `target/release/whatsapp-mcp`.

## Checks

```sh
just check
```

That runs the same three checks as CI:

```sh
cargo fmt --all --check
cargo +stable clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
```

## Commits

One line, in the [conventional](https://www.conventionalcommits.org/en/v1.0.0/) style, with no body. `feat:` adds something, `fix:` repairs something, `docs:` is documentation, and the other usual types cover the rest. Stage the files you mean to commit by path.

## whatsapp-core

`crates/whatsapp-core` is the WhatsApp layer Whatomato uses as well. A change there changes both programs. Keep a database, a web server, and anything only one of the two needs out of that crate, and try the change in Whatomato before you call it done.

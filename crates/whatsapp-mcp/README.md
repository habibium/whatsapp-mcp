# whatsapp-mcp

A WhatsApp MCP server in a single Rust binary. It links to your own WhatsApp as a device, so your AI apps can read, search and send your messages, on your own computer.

## Install

```sh
cargo install whatsapp-mcp
```

Homebrew, prebuilt binaries and a Claude Desktop extension are in the [repository README](https://github.com/habibium/whatsapp-mcp#install).

## Link WhatsApp

```sh
whatsapp-mcp login
```

A QR code is printed in the terminal. On the phone, open WhatsApp, then **Linked devices**, **Link a device**, and scan it. The phone lists the device as `whatsapp-mcp`. WhatsApp allows four linked devices, and this uses one of them until you log it out.

## Claude Code

```sh
claude mcp add --scope user --transport stdio whatsapp-mcp -- whatsapp-mcp
```

`--scope user` makes it available in every project. Sending asks you to confirm unless you change that.

Cursor, Codex, Claude Desktop, the tools and the safety defaults are in the [repository README](https://github.com/habibium/whatsapp-mcp#readme).

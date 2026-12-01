# Changelog

## [0.1.0] - 2026-12-01

### Features

- whatsapp-core, the WhatsApp layer shared with Whatomato (e0c0d2f)
- whatsapp-mcp links WhatsApp and shares one connection between AI apps (b7c0ff9)
- whatsapp-core records contacts and history that spans chunks (18130dd)
- whatsapp-mcp keeps messages and history, and reads them with lharries' tools (a225bb0)
- whatsapp-core sends voice notes, locations, contacts, edits, and a late acknowledgement (8608d97)
- whatsapp-mcp asks before sending, and adds the rest of the WhatsApp actions (14408f2)
- whatsapp-mcp asks clients on MCP 2026-07-28 to confirm through MRTR (eb05619)
- Choose send mode with --send (df7ed73)

### Bug Fixes

- Exit promptly, unlink the socket, and list groups once WhatsApp can send (d7e447c)
- Wait while connecting, name senders, and search through punctuation (b169f32)
- Keep library warnings off the login progress line (6e453fc)
- Status shows the history window requested at link (9f0c6ca)
- whatsapp-mcp exits promptly while connected (e55586d)
- whatsapp-mcp syncs its database on Windows (151da12)
- whatsapp-mcp works from a long data directory path on macOS (da0884b)

### Documentation

- A README for people searching for a WhatsApp MCP server (e0d9302)

### Maintenance

- Tests on Linux, macOS and Windows (491605c)
- Release binaries, a Claude Desktop extension and a Homebrew formula on each tag (0be6219)
- Prepare both crates for cargo publish (ad754b7)
- The changelog keeps crate names in lower case (cf31fd6)


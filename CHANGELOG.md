# Changelog

## [0.3.0] - 2026-12-22

### Features

- whatsapp-core sends a file in parts, up to 2 GB, and can upload one before its message (389de5d)
- whatsapp-mcp sends files of up to 2 GB from disk or a link, and follows a link that redirects (a4434a6)

### Bug Fixes

- The Homebrew formula reads its version from the download URL (e2a1bff)
- whatsapp-mcp sends a PDF, an Office file or a ZIP under its own type (45bfb34)

### Maintenance

- Seeding waits for the server's database lock (46f8a91)

## [0.2.0] - 2026-12-13

### Features

- Prepare a square JPEG for group and profile pictures (070f73e)
- Accept common image formats in update_group (2bf291d)
- Block and unblock contacts, with block behind the destructive switch (7adb1b3)
- Add get_blocklist (bf3258c)
- Promote and demote group admins, always confirmed (0d7a59e)

### Bug Fixes

- update_group changes nothing when one of its parts would fail (3607381)
- Name an unstored group from WhatsApp, or by its jid (565deca)
- Store the owner's phone jid on their own reaction (c8b35d4)
- Show a location's name and address in the confirmation (c7db0ab)
- Read the account's about text from text status (122194f)
- Read the account's about text when text status is blank (766b305)
- Show the invite link when the account is a group admin (06948e6)
- The Homebrew tap job signs gh in to download the release checksums (fb48428)
- Name the people in the create, add and remove dialogs (43060dd)

### Documentation

- Link the Glama listing (33b796d)
- Describe blocking, admins and group pictures (ecc1faa)

### Maintenance

- A flat group picture is re-encoded as a baseline jpeg (eb19511)
- The changelog spaces its versions and keeps tool names in lower case (dec2af9)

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

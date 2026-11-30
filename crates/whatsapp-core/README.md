# whatsapp-core

The WhatsApp layer shared by [whatsapp-mcp](https://github.com/habibium/whatsapp-mcp) and [Whatomato](https://github.com/habibium/whatomato). It reads messages, history and files, and it sends them, through [whatsapp-rust](https://github.com/oxidezap/whatsapp-rust).

It has no database and no web server. whatsapp-mcp and Whatomato each store what this crate handles, and each serves it in its own way.

This is not a stable public API yet. Types and functions can change as whatsapp-mcp changes. To use WhatsApp from an AI app, install the `whatsapp-mcp` binary.

Licence: [AGPL-3.0-only](LICENSE).

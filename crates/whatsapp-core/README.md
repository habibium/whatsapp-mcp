# whatsapp-core

The WhatsApp layer shared by whatsapp-mcp and Whatomato. It reads messages, history chunks and files, and it sends them, through [whatsapp-rust](https://crates.io/crates/whatsapp-rust).

It has no database and no web server. whatsapp-mcp and Whatomato each store and serve what this crate handles.

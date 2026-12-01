//! The WhatsApp layer shared by whatsapp-mcp and Whatomato.
//!
//! Messages, history chunks, files, profile pictures and sending. No database and no web: each app
//! stores what this reads and sends.

pub mod contacts;
pub mod device;
pub mod history;
pub mod media;
pub mod message;
pub mod picture;
pub mod send;
pub mod tags;

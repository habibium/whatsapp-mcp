//! What this phase does with the phone's history sync.
//!
//! Phase 4 replaces [`install`].

use whatsapp_rust::prelude::BotBuilder;

/// The name shown on the phone under Linked devices.
pub const DEVICE_NAME: &str = "whatsapp-mcp";

/// Messages stored so far. Phase 4 counts them; until then a link keeps none.
pub const KEPT: u64 = 0;

/// Acknowledges history sync without downloading it.
///
/// `skip_history_sync` tells WhatsApp the chunk was delivered, so a link made now will not have
/// that initial history resent. Phase 4 replaces this with a capture hook that returns `Ok` only
/// after the bytes are durable. Returning `Err`, or dropping the chunk, does not make the phone
/// send it again.
pub fn install<B, T, H, R>(builder: BotBuilder<B, T, H, R>) -> BotBuilder<B, T, H, R> {
    builder.skip_history_sync()
}

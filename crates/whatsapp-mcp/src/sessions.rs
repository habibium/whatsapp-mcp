//! How many relay sessions the holder still has open.

use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::Notify;

/// Counts socket sessions and whether this process's own stdio has closed.
///
/// The holder exits when its stdio has closed and the count is zero. `serve` never sets
/// `stdio_done`; it sets `closing` and stops.
#[derive(Debug)]
pub struct Sessions {
    gate: Mutex<Gate>,
    notify: Notify,
}

#[derive(Debug)]
struct Gate {
    relays: usize,
    stdio_done: bool,
    closing: bool,
}

/// Decrements the relay count when the socket session ends, including on cancel.
pub struct RelayGuard {
    sessions: Arc<Sessions>,
}

impl Sessions {
    /// No sessions, still accepting.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            gate: Mutex::new(Gate {
                relays: 0,
                stdio_done: false,
                closing: false,
            }),
            notify: Notify::new(),
        })
    }

    /// Records that this process's own stdio session has ended.
    pub fn mark_stdio_done(&self) {
        self.lock().stdio_done = true;
        self.notify.notify_waiters();
    }

    /// Stops admitting sessions. In-flight ones keep their guards.
    pub fn begin_close(&self) {
        self.lock().closing = true;
        self.notify.notify_waiters();
    }

    /// Admits one relay, or `None` once the holder is closing.
    #[must_use]
    pub fn admit(self: &Arc<Self>) -> Option<RelayGuard> {
        let mut gate = self.lock();
        if gate.closing {
            return None;
        }
        gate.relays += 1;
        drop(gate);
        Some(RelayGuard {
            sessions: Arc::clone(self),
        })
    }

    /// Resolves when stdio has closed and no relay is open, and then refuses new ones.
    ///
    /// The wait is subscribed before the check, so a relay that ends between the two still wakes it.
    pub async fn wait_until_quiet(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            let quiet = {
                let mut gate = self.lock();
                if gate.stdio_done && gate.relays == 0 {
                    gate.closing = true;
                    true
                } else {
                    false
                }
            };
            if quiet {
                return;
            }
            notified.await;
        }
    }

    fn release(&self) {
        let mut gate = self.lock();
        gate.relays = gate.relays.saturating_sub(1);
        drop(gate);
        self.notify.notify_waiters();
    }

    fn lock(&self) -> MutexGuard<'_, Gate> {
        self.gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for RelayGuard {
    fn drop(&mut self) {
        self.sessions.release();
    }
}

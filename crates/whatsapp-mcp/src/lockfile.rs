//! The exclusive lock that decides who holds the WhatsApp connection.

use std::{
    fs::{File, OpenOptions},
    path::Path,
};

use crate::paths;

/// Held for the life of the process that owns the WhatsApp connection.
///
/// Dropping it releases the lock. Every command that needs the connection takes this; `status`
/// and a relay do not keep it.
#[must_use = "dropping the lock releases the WhatsApp connection"]
pub struct InstanceLock {
    _file: File,
}

/// Tries to take `path`. `Ok(None)` means another process holds it.
pub fn try_acquire(path: &Path) -> std::io::Result<Option<InstanceLock>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    paths::owner_only(path)?;
    // `File::try_lock` is inherent and would hide the crate's method. Call it by path.
    match fs4::FileExt::try_lock(&file) {
        Ok(()) => Ok(Some(InstanceLock { _file: file })),
        Err(fs4::TryLockError::WouldBlock) => Ok(None),
        Err(fs4::TryLockError::Error(error)) => Err(error),
    }
}

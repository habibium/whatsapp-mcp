//! `connection.json`, written by the holder so `status` in another process can see it.
//!
//! A process that takes the lock ignores the file: the holder that wrote it has exited, so the
//! connection is down even if the file still says otherwise.

use std::{io::Write as _, path::Path};

use serde::{Deserialize, Serialize};

use crate::paths::{self, Paths};

/// The holder's last view of the link, as another process can read it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Snapshot {
    /// A device is stored and WhatsApp still has it.
    pub linked: bool,
    /// The socket to WhatsApp is up.
    pub connected: bool,
    /// The linked phone number, when known.
    pub number: Option<String>,
    /// One line for a person or a tool.
    pub detail: String,
}

/// Writes `snapshot` atomically. On Windows, an existing file is removed first.
pub fn write(paths: &Paths, snapshot: &Snapshot) -> std::io::Result<()> {
    let path = paths.connection();
    let bytes = serde_json::to_vec(snapshot).map_err(std::io::Error::other)?;
    atomic(&path, &bytes)
}

/// Reads the file. `None` if it is missing or not the shape we write.
#[must_use]
pub fn read(paths: &Paths) -> Option<Snapshot> {
    let bytes = std::fs::read(paths.connection()).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Removes the file. A missing file is fine.
pub fn remove(paths: &Paths) -> std::io::Result<()> {
    match std::fs::remove_file(paths.connection()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = Path::new(&temporary).to_path_buf();
    {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    paths::owner_only(&temporary)?;
    #[cfg(windows)]
    {
        // rename does not replace an existing file on Windows.
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&temporary, path)?;
    paths::owner_only(path)?;
    Ok(())
}

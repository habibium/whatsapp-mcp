//! The data directory and the files that live in it.

use std::path::{Path, PathBuf};

use anyhow::anyhow;

/// Platform data directory for this program, or `WHATSAPP_MCP_HOME`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    root: PathBuf,
}

impl Paths {
    /// Resolves the directory from an override or the platform data directory.
    ///
    /// An empty override is treated as unset. This does not create the directory and does not
    /// read the process environment, so tests can pass the two inputs in.
    pub fn resolve(home: Option<PathBuf>, platform_data: Option<PathBuf>) -> anyhow::Result<Self> {
        let root = match home {
            Some(path) => path,
            None => platform_data
                .ok_or_else(|| {
                    anyhow!("couldn't find the platform data directory; set WHATSAPP_MCP_HOME")
                })?
                .join("whatsapp-mcp"),
        };
        Ok(Self { root })
    }

    /// The directory named by `WHATSAPP_MCP_HOME`, or the platform data directory.
    pub fn from_env() -> anyhow::Result<Self> {
        let home = std::env::var_os("WHATSAPP_MCP_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        Self::resolve(home, dirs::data_dir())
    }

    /// Creates the directory, restricts it to the owner on Unix, and stores its canonical path.
    pub fn prepare(&mut self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&self.root, std::fs::Permissions::from_mode(0o700))?;
        }
        self.root = self.root.canonicalize()?;
        Ok(())
    }

    /// The data directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `config.toml` in the data directory.
    #[must_use]
    pub fn config(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    /// The one SQLite file, shared by the WhatsApp store and this program's tables.
    #[must_use]
    pub fn database(&self) -> PathBuf {
        self.root.join("whatsapp.db")
    }

    /// The log file. Stdio mode never logs to stdout.
    #[must_use]
    pub fn log(&self) -> PathBuf {
        self.root.join("whatsapp-mcp.log")
    }

    /// Exclusive lock that decides which process holds the WhatsApp connection.
    #[must_use]
    pub fn lock(&self) -> PathBuf {
        self.root.join("instance.lock")
    }

    /// Unix socket the holder listens on. Unused on Windows.
    #[must_use]
    pub fn socket(&self) -> PathBuf {
        self.root.join("instance.sock")
    }

    /// The holder's last published connection state, for `status` in another process.
    #[must_use]
    pub fn connection(&self) -> PathBuf {
        self.root.join("connection.json")
    }

    /// Files opened from messages.
    #[must_use]
    pub fn media(&self) -> PathBuf {
        self.root.join("media")
    }
}

/// Restricts `path` to the owner on Unix. No-op on Windows.
pub fn owner_only(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_replaces_the_platform_directory() {
        let paths = Paths::resolve(Some(PathBuf::from("/tmp/wa-mcp-home")), None).unwrap();
        assert_eq!(paths.root(), Path::new("/tmp/wa-mcp-home"));
    }

    #[test]
    fn platform_directory_is_the_data_dir() {
        let data = PathBuf::from("/tmp/platform-data");
        let paths = Paths::resolve(None, Some(data.clone())).unwrap();
        assert_eq!(paths.root(), data.join("whatsapp-mcp"));
    }

    #[cfg(unix)]
    #[test]
    fn prepare_is_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let path = std::env::temp_dir().join(format!(
            "whatsapp-mcp-paths-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        let mut paths = Paths { root: path };
        paths.prepare().unwrap();
        let mode = std::fs::metadata(paths.root())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
        assert!(paths.root().is_absolute());
        let _ = std::fs::remove_dir_all(paths.root());
    }
}

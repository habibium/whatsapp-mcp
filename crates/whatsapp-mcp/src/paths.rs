//! The data directory and the files that live in it.
//!
//! The Unix socket is `instance.sock` in that directory when the path fits in `sun_path`. A long
//! data directory (a macOS temporary directory, or a long `WHATSAPP_MCP_HOME`) uses a short file
//! under `/tmp/whatsapp-mcp-<uid>/` instead. Holder and relays both derive that path.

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
    ///
    /// `instance.sock` in the data directory when that path fits. Otherwise
    /// `/tmp/whatsapp-mcp-<uid>/<16 hex chars>.sock`, from a hash of the data directory's
    /// canonical path. The same directory always produces the same path.
    #[must_use]
    pub fn socket(&self) -> PathBuf {
        let inside = self.root.join("instance.sock");
        #[cfg(unix)]
        if !unix_socket_fits(&inside) {
            return short_socket_path(&self.root);
        }
        inside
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

/// `sun_path` is 108 bytes on Linux and 104 on macOS, including the trailing NUL.
#[cfg(unix)]
#[must_use]
pub const fn unix_socket_limit() -> usize {
    if cfg!(target_os = "macos") { 103 } else { 107 }
}

/// Whether `path` can be passed to `bind` on this platform.
#[cfg(unix)]
#[must_use]
pub fn unix_socket_fits(path: &Path) -> bool {
    path.as_os_str().len() < unix_socket_limit()
}

/// The Unix socket the holder binds for this data directory.
///
/// Creates the directory. When `instance.sock` there would be too long for `sun_path`, also
/// creates `/tmp/whatsapp-mcp-<uid>` and refuses it unless this user owns that real directory
/// with no group or other permissions.
///
/// # Errors
///
/// Returns an error when the data directory cannot be created, or when the private socket
/// directory was planted by someone else.
#[cfg(unix)]
pub fn socket_path(home: &Path) -> anyhow::Result<PathBuf> {
    let mut paths = Paths::resolve(Some(home.to_path_buf()), None)?;
    paths.prepare()?;
    let socket = paths.socket();
    prepare_socket_dir(&socket)?;
    Ok(socket)
}

/// Creates the private socket directory when `socket` lives there, and refuses a planted one.
///
/// A socket inside the data directory is left alone. `/tmp/whatsapp-mcp-<uid>` must be a real
/// directory, owned by this user, with no group or other permissions. Another user can create
/// that path first; using it anyway would listen on or connect to their socket.
#[cfg(unix)]
pub fn prepare_socket_dir(socket: &Path) -> anyhow::Result<()> {
    let Some(dir) = socket.parent() else {
        return Ok(());
    };
    if dir == private_socket_dir() {
        ensure_private_dir(dir)?;
    }
    Ok(())
}

/// 64-bit FNV-1a. Sixteen hex digits, short enough for a socket file name.
#[must_use]
pub fn fnv64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(unix)]
fn short_socket_path(root: &Path) -> PathBuf {
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let hash = fnv64(canonical.as_os_str().as_encoded_bytes());
    private_socket_dir().join(format!("{hash:016x}.sock"))
}

/// The effective user id. A directory this process creates is owned by it.
#[cfg(unix)]
fn current_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

#[cfg(unix)]
fn private_socket_dir() -> PathBuf {
    PathBuf::from(format!("/tmp/whatsapp-mcp-{}", current_uid()))
}

#[cfg(unix)]
fn ensure_private_dir(dir: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    let mut builder = std::fs::DirBuilder::new();
    // `mkdir` masks with the umask, which can only clear bits. `0700` already has no group or
    // other permissions, so the directory is never briefly world-accessible. `chmod` puts the
    // owner bits back when the umask cleared them.
    builder.mode(0o700);
    match builder.create(dir) {
        Ok(()) => {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(
                |error| anyhow!("couldn't restrict {} to its owner: {error}", dir.display()),
            )?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(anyhow!("couldn't create {}: {error}", dir.display())),
    }
    private_dir(dir)
}

#[cfg(unix)]
fn private_dir(dir: &Path) -> anyhow::Result<()> {
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|error| anyhow!("couldn't inspect {}: {error}", dir.display()))?;
    judge_private_dir(dir, &meta, current_uid())
}

#[cfg(unix)]
fn judge_private_dir(dir: &Path, meta: &std::fs::Metadata, uid: u32) -> anyhow::Result<()> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    if meta.file_type().is_symlink() {
        anyhow::bail!(
            "{} is a symlink, not a directory; another user could have created it",
            dir.display()
        );
    }
    if !meta.file_type().is_dir() {
        anyhow::bail!(
            "{} is not a directory; another user could have created it",
            dir.display()
        );
    }
    if meta.uid() != uid {
        anyhow::bail!(
            "{} is owned by uid {}, not {uid}; another user could have created it",
            dir.display(),
            meta.uid()
        );
    }
    let mode = meta.permissions().mode();
    if mode & 0o077 != 0 {
        let shown = mode & 0o777;
        anyhow::bail!(
            "{} allows group or other access (mode {shown:o}); another user could have created it",
            dir.display()
        );
    }
    Ok(())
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

    #[cfg(unix)]
    fn root_with_socket_len(socket_len: usize, fill: u8) -> PathBuf {
        let tail = "/instance.sock";
        let root_len = socket_len - tail.len();
        let mut root = String::new();
        root.push('/');
        for _ in 1..root_len {
            root.push(char::from(fill));
        }
        let root = PathBuf::from(root);
        assert_eq!(
            root.join("instance.sock").as_os_str().len(),
            socket_len,
            "constructed socket length"
        );
        root
    }

    #[cfg(unix)]
    fn scratch(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "whatsapp-mcp-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[cfg(unix)]
    #[test]
    fn the_socket_stays_put_until_the_path_no_longer_fits() {
        let limit = unix_socket_limit();
        let fitting = Paths {
            root: root_with_socket_len(limit - 1, b'a'),
        };
        assert_eq!(fitting.socket(), fitting.root().join("instance.sock"));

        let longer = Paths {
            root: root_with_socket_len(limit, b'a'),
        };
        let chosen = longer.socket();
        assert_eq!(chosen, longer.socket());
        assert_ne!(chosen, longer.root().join("instance.sock"));
        assert_eq!(chosen.parent(), Some(private_socket_dir().as_path()));
        let name = chosen.file_name().unwrap().to_str().unwrap();
        let hex = name.strip_suffix(".sock").unwrap();
        assert_eq!(hex.len(), 16);
        assert!(
            hex.chars()
                .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()),
            "{name}"
        );
        let other = Paths {
            root: root_with_socket_len(limit, b'b'),
        };
        assert_ne!(chosen, other.socket());
    }

    #[cfg(unix)]
    #[test]
    fn the_private_socket_follows_the_canonical_directory() {
        let base = scratch("canon");
        let _ = std::fs::remove_dir_all(&base);
        let real = base.join("d".repeat(unix_socket_limit()));
        std::fs::create_dir_all(&real).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let mut via_real = Paths { root: real };
        via_real.prepare().unwrap();
        let mut via_link = Paths { root: link };
        via_link.prepare().unwrap();
        assert_eq!(via_real.root(), via_link.root());
        assert_eq!(via_real.socket(), via_link.socket());
        assert_ne!(via_real.socket(), via_real.root().join("instance.sock"));
        assert_eq!(
            via_real.socket().parent(),
            Some(private_socket_dir().as_path())
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn the_private_socket_directory_is_created_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let parent = scratch("mkdir");
        let _ = std::fs::remove_dir_all(&parent);
        std::fs::create_dir(&parent).unwrap();
        let dir = parent.join("sockdir");
        ensure_private_dir(&dir).unwrap();
        let meta = std::fs::symlink_metadata(&dir).unwrap();
        assert!(meta.file_type().is_dir());
        assert!(!meta.file_type().is_symlink());
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[cfg(unix)]
    #[test]
    fn the_private_socket_directory_must_be_ours_alone() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let dir = scratch("priv");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        private_dir(&dir).unwrap();

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750)).unwrap();
        let error = private_dir(&dir).unwrap_err().to_string();
        assert!(error.contains("group or other"), "{error}");
        assert!(error.contains("another user"), "{error}");

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let meta = std::fs::symlink_metadata(&dir).unwrap();
        let error = judge_private_dir(&dir, &meta, meta.uid().wrapping_add(1))
            .unwrap_err()
            .to_string();
        assert!(error.contains("owned by uid"), "{error}");
        assert!(error.contains("another user"), "{error}");

        let link = scratch("symlink");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        let error = ensure_private_dir(&link).unwrap_err().to_string();
        assert!(error.contains("symlink"), "{error}");
        assert!(error.contains("another user"), "{error}");

        let file = scratch("file");
        std::fs::write(&file, b"x").unwrap();
        let error = private_dir(&file).unwrap_err().to_string();
        assert!(error.contains("not a directory"), "{error}");
        assert!(error.contains("another user"), "{error}");

        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn prepare_socket_dir_checks_only_the_short_path() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        prepare_socket_dir(Path::new("/tmp/wa-mcp-home/instance.sock")).unwrap();

        let socket = Paths {
            root: root_with_socket_len(unix_socket_limit(), b'c'),
        }
        .socket();
        prepare_socket_dir(&socket).unwrap();
        let dir = socket.parent().unwrap();
        let meta = std::fs::symlink_metadata(dir).unwrap();
        assert!(meta.file_type().is_dir());
        assert!(!meta.file_type().is_symlink());
        assert_eq!(meta.uid(), current_uid());
        assert_eq!(meta.permissions().mode() & 0o077, 0);
    }
}

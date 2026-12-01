//! The one SQLite file. The WhatsApp store and this program's tables share its pool.
//!
//! A second pool in this process would fight the store for the write lock. Queries go through
//! [`SqliteDatabase::shared`].

use std::path::{Path, PathBuf};

use anyhow::anyhow;
use diesel::{RunQueryDsl as _, sql_query};
use diesel_migrations::{EmbeddedMigrations, MigrationHarness as _, embed_migrations};
use whatsapp_rust::wacore::store::error::{Result as StoreResult, StoreError};
use whatsapp_rust_sqlite_storage::{SqliteDatabase, SqliteDatabaseConfig};

use crate::paths::{self, Paths};

/// The account this process uses. The store's `open` path is the same id.
pub const DEVICE_ID: i32 = 1;

const MIGRATIONS: EmbeddedMigrations = embed_migrations!("migrations");

/// Whether a device row is paired, and the phone number when it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registration {
    /// `pn` is set, which is what the store calls registered.
    pub linked: bool,
    /// The linked number, digits only.
    pub number: Option<String>,
}

/// Opens `whatsapp.db`, runs both migration sets, and restricts the file to the owner.
pub async fn open(paths: &Paths) -> anyhow::Result<SqliteDatabase> {
    let path = paths.database();
    let url = path
        .to_str()
        .ok_or_else(|| anyhow!("the database path must be valid UTF-8"))?
        .to_owned();
    let database = SqliteDatabase::open(&url, sqlite_config()).await?;
    restrict(&path);
    database.shared().run(apply_migrations).await?;
    Ok(database)
}

/// The stored device, if the row exists and the phone has paired it.
pub async fn registration(database: &SqliteDatabase) -> anyhow::Result<Registration> {
    let devices = database.list_devices().await?;
    let Some(device) = devices.into_iter().find(|device| device.id == DEVICE_ID) else {
        return Ok(Registration {
            linked: false,
            number: None,
        });
    };
    Ok(Registration {
        linked: device.linked,
        number: device.pn.map(|jid| jid.user.to_string()),
    })
}

/// Removes the device row after the client has released the store.
///
/// A missing row is fine. The rest of the file stays, so later message tables survive a logout
/// that came from the phone. The `logout` command deletes the file itself.
pub async fn forget(database: &SqliteDatabase) -> anyhow::Result<()> {
    match database.remove_device(DEVICE_ID).await {
        Ok(()) | Err(StoreError::DeviceNotFound(_)) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Makes committed writes durable, then returns.
///
/// The store commits in WAL mode with `synchronous = NORMAL`, so a commit reaches the WAL
/// without an fsync. A `PASSIVE` checkpoint copies what it can without waiting on a reader,
/// and `sync_all` on the database and the WAL pushes those pages out. Those files are opened
/// for writing and neither created nor truncated: on Windows `FlushFileBuffers` rejects a
/// read-only handle, and a missing WAL is not an error. A `FULL` or `TRUNCATE` checkpoint
/// can sit for the pool's busy timeout inside a blocking thread, and dropping that wait
/// does not cancel it.
pub async fn sync_writes(database: &SqliteDatabase, path: &Path) -> anyhow::Result<()> {
    database
        .shared()
        .run(|connection| {
            sql_query("PRAGMA wal_checkpoint(PASSIVE)")
                .execute(connection)
                .map_err(|error| StoreError::Database(Box::new(error)))?;
            Ok(())
        })
        .await?;
    let [database_file, wal, _] = sidecars(path);
    sync_file(&database_file)?;
    sync_file(&wal)?;
    Ok(())
}

/// Deletes the database and its WAL sidecars. A missing file is fine.
pub fn delete_files(paths: &Paths) -> anyhow::Result<()> {
    let mut failures = Vec::new();
    for path in sidecars(&paths.database()) {
        if let Err(error) = std::fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            failures.push(format!("{}: {error}", path.display()));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(failures.join("; "))
    }
}

fn apply_migrations(connection: &mut diesel::sqlite::SqliteConnection) -> StoreResult<()> {
    connection
        .run_pending_migrations(MIGRATIONS)
        .map(|_| ())
        .map_err(StoreError::Migration)
}

fn sqlite_config() -> SqliteDatabaseConfig {
    // One long-lived session: the profile SqliteDatabaseConfig documents against its low-memory default.
    SqliteDatabaseConfig {
        cache_size_kib: 16 * 1024,
        read_pool_size: 2,
        ..SqliteDatabaseConfig::default()
    }
    .with_mmap_size(256 * 1024 * 1024)
}

fn sync_file(path: &Path) -> anyhow::Result<()> {
    // `File::open` is read-only. Windows `FlushFileBuffers` (what `sync_all` calls) then
    // returns access denied, including for the shutdown flush. A missing WAL is normal.
    match std::fs::OpenOptions::new()
        .write(true)
        .create(false)
        .truncate(false)
        .open(path)
    {
        Ok(file) => file.sync_all().map_err(Into::into),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn restrict(path: &Path) {
    for file in sidecars(path) {
        let _ = paths::owner_only(&file);
    }
}

fn sidecars(database: &Path) -> [PathBuf; 3] {
    let mut wal = database.as_os_str().to_owned();
    wal.push("-wal");
    let mut shm = database.as_os_str().to_owned();
    shm.push("-shm");
    [
        database.to_path_buf(),
        PathBuf::from(wal),
        PathBuf::from(shm),
    ]
}

#[cfg(test)]
mod tests {
    use diesel::{sql_query, sql_types::Text};

    use super::*;

    #[derive(diesel::QueryableByName)]
    struct Version {
        #[diesel(sql_type = Text)]
        version: String,
    }

    #[tokio::test]
    async fn app_migrations_share_the_store_file() {
        let root = std::env::temp_dir().join(format!(
            "whatsapp-mcp-db-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut paths = Paths::resolve(Some(root), None).unwrap();
        paths.prepare().unwrap();
        let database = open(&paths).await.unwrap();
        let versions = database
            .shared()
            .run(|connection| {
                sql_query("SELECT version FROM __diesel_schema_migrations")
                    .load::<Version>(connection)
                    .map(|rows| rows.into_iter().map(|row| row.version).collect::<Vec<_>>())
                    .map_err(|error| StoreError::Database(Box::new(error)))
            })
            .await
            .unwrap();
        drop(database);
        assert!(
            versions.iter().any(|version| version == "20261130153000"),
            "{versions:?}"
        );
        assert!(
            versions.len() > 1,
            "the store's migrations should be in the same file: {versions:?}"
        );
        let _ = std::fs::remove_dir_all(paths.root());
    }

    #[tokio::test]
    async fn sync_writes_checkpoints_a_fresh_database() {
        let root = std::env::temp_dir().join(format!(
            "whatsapp-mcp-sync-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut paths = Paths::resolve(Some(root), None).unwrap();
        paths.prepare().unwrap();
        let database = open(&paths).await.unwrap();
        let database_path = paths.database();
        sync_writes(&database, &database_path).await.unwrap();
        assert!(
            std::fs::metadata(&database_path).unwrap().len() > 0,
            "syncing truncated the database"
        );
        drop(database);
        let _ = std::fs::remove_dir_all(paths.root());
    }

    #[test]
    fn a_missing_wal_is_not_an_error() {
        let path = std::env::temp_dir().join(format!(
            "whatsapp-mcp-missing-wal-{}-{}.db-wal",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&path);
        sync_file(&path).unwrap();
    }

    #[test]
    fn sync_file_does_not_truncate() {
        let path = std::env::temp_dir().join(format!(
            "whatsapp-mcp-sync-file-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, b"pages").unwrap();
        sync_file(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"pages");
        let _ = std::fs::remove_file(&path);
    }
}

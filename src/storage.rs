//! Quota-enforced local blob store backed by `iroh-blobs` `FsStore`.

#![allow(dead_code)]

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use crate::sync::MutexExt;
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use iroh_blobs::{Hash, store::fs::FsStore};
use rusqlite::Connection;

/// Disk-backed BLAKE3 blob storage with a hard quota on pinned bytes.
#[derive(Debug)]
pub struct BlobStorage {
    store: FsStore,
    quota_bytes: u64,
    meta: Mutex<Connection>,
    meta_path: PathBuf,
    /// Simulation-only: blobs whose stored bytes a corruptor has silently destroyed.
    #[cfg(feature = "sim")]
    corrupted: Mutex<std::collections::HashSet<Hash>>,
}

impl BlobStorage {
    /// Open (or create) an FsStore under `{data_dir}/blobs` and a pin ledger DB.
    pub async fn open(data_dir: &Path, quota_mb: u64) -> Result<Self> {
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("create data dir {}", data_dir.display()))?;

        let blobs_dir = data_dir.join("blobs");
        let store = FsStore::load(&blobs_dir)
            .await
            .with_context(|| format!("open FsStore at {}", blobs_dir.display()))?;

        let meta_path = data_dir.join("storage-meta.sqlite");
        let meta = Connection::open(&meta_path)
            .with_context(|| format!("open storage meta db {}", meta_path.display()))?;
        meta.execute_batch(
            "CREATE TABLE IF NOT EXISTS pins (
                hash TEXT PRIMARY KEY NOT NULL,
                size INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY NOT NULL,
                value INTEGER NOT NULL
             );
             INSERT OR IGNORE INTO meta(key, value) VALUES ('used_bytes', 0);",
        )?;

        Ok(Self {
            store,
            quota_bytes: quota_mb.saturating_mul(1024 * 1024),
            meta: Mutex::new(meta),
            meta_path,
            #[cfg(feature = "sim")]
            corrupted: Mutex::new(std::collections::HashSet::new()),
        })
    }

    pub fn store(&self) -> &FsStore {
        &self.store
    }

    pub fn quota_bytes(&self) -> u64 {
        self.quota_bytes
    }

    pub fn used_bytes(&self) -> Result<u64> {
        let conn = self.meta.lock_safe();
        let used: i64 = conn.query_row(
            "SELECT value FROM meta WHERE key = 'used_bytes'",
            [],
            |row| row.get(0),
        )?;
        Ok(used as u64)
    }

    pub fn meta_path(&self) -> &Path {
        &self.meta_path
    }

    fn ensure_quota(&self, additional: u64) -> Result<()> {
        let used = self.used_bytes()?;
        let Some(total) = used.checked_add(additional) else {
            bail!("quota arithmetic overflow");
        };
        if total > self.quota_bytes {
            bail!(
                "quota exceeded: need {additional} more bytes, used {used}/{}",
                self.quota_bytes
            );
        }
        Ok(())
    }

    /// Import a file from disk, pin it, and return its BLAKE3 hash.
    pub async fn import_path(&self, path: &Path) -> Result<Hash> {
        let meta = std::fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
        let size = meta.len();
        self.ensure_quota(size)?;

        let abs = std::path::absolute(path)
            .with_context(|| format!("absolute path for {}", path.display()))?;
        let tag = self
            .store
            .blobs()
            .add_path(abs)
            .await
            .map_err(|e| anyhow::anyhow!("import path failed: {e}"))?;

        self.record_pin(tag.hash, size)?;
        Ok(tag.hash)
    }

    /// Import raw bytes, pin them, and return their BLAKE3 hash.
    pub async fn import_bytes(&self, data: impl AsRef<[u8]>) -> Result<Hash> {
        let bytes = data.as_ref();
        let size = bytes.len() as u64;
        self.ensure_quota(size)?;

        let tag = self
            .store
            .blobs()
            .add_slice(bytes)
            .await
            .map_err(|e| anyhow::anyhow!("import bytes failed: {e}"))?;

        self.record_pin(tag.hash, size)?;
        Ok(tag.hash)
    }

    /// Record a pin for a blob already present in the store (e.g. after fetch).
    pub fn pin(&self, hash: Hash, size: u64) -> Result<()> {
        let conn = self.meta.lock_safe();
        let hash_hex = hash.to_hex();
        let existing: Option<i64> = conn
            .query_row(
                "SELECT size FROM pins WHERE hash = ?1",
                [&hash_hex],
                |row| row.get(0),
            )
            .ok();
        if existing.is_some() {
            return Ok(());
        }

        let used: i64 = conn.query_row(
            "SELECT value FROM meta WHERE key = 'used_bytes'",
            [],
            |row| row.get(0),
        )?;
        let new_used = (used as u64)
            .checked_add(size)
            .context("quota arithmetic overflow")?;
        if new_used > self.quota_bytes {
            bail!(
                "quota exceeded while pinning: need {size} more bytes, used {used}/{}",
                self.quota_bytes
            );
        }

        conn.execute(
            "INSERT INTO pins(hash, size) VALUES (?1, ?2)",
            rusqlite::params![hash_hex, size as i64],
        )?;
        conn.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'used_bytes'",
            [new_used as i64],
        )?;
        Ok(())
    }

    fn record_pin(&self, hash: Hash, size: u64) -> Result<()> {
        self.pin(hash, size)
    }

    /// Fetch full blob bytes from the local store (errors if missing).
    pub async fn get_bytes(&self, hash: Hash) -> Result<Bytes> {
        self.store
            .blobs()
            .get_bytes(hash)
            .await
            .map_err(|e| anyhow::anyhow!("get_bytes failed for {hash}: {e}"))
    }

    /// Read an exact byte range, classifying failures so audits can tell "I do not have this
    /// blob" from "the store failed".
    pub async fn read_range_classified(
        &self,
        hash: Hash,
        offset: u64,
        length: u64,
    ) -> Result<Bytes, RangeError> {
        match self.read_range(hash, offset, length).await {
            Ok(b) => Ok(b),
            Err(err) => {
                let unexpected_eof = err.chain().any(|c| {
                    c.downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::UnexpectedEof)
                });
                let io_not_found = err.chain().any(|c| {
                    c.downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                });
                if self.pinned_size(hash).ok().flatten().is_none() || io_not_found {
                    Err(RangeError::NotFound)
                } else if unexpected_eof {
                    Err(RangeError::ShortRead)
                } else {
                    Err(RangeError::Io(err))
                }
            }
        }
    }

    /// Simulation-only: the bytes of `hash` are now garbage as far as this node can tell.
    ///
    /// Small blobs live inline in the store's metadata database, so a corruptor cannot
    /// damage them by overwriting payload files; this makes every ranged read of the blob
    /// return zeros regardless of how the store keeps it.
    #[cfg(feature = "sim")]
    pub fn sim_corrupt(&self, hash: Hash) {
        self.corrupted.lock_safe().insert(hash);
    }

    /// Re-hash the local copy and compare it with its content address.
    ///
    /// An auditor derives the expected answer from its own copy, so a copy that has rotted
    /// would make it accuse honest peers. Streams the blob, so memory use stays constant.
    pub async fn verify_local(&self, hash: Hash) -> Result<bool> {
        #[cfg(feature = "sim")]
        if self.corrupted.lock_safe().contains(&hash) {
            return Ok(false);
        }
        use tokio::io::AsyncReadExt;
        let mut reader = self.store.blobs().reader(hash);
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = reader
                .read(&mut buf)
                .await
                .with_context(|| format!("read {hash} for verification"))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hasher.finalize().as_bytes() == hash.as_bytes())
    }

    /// Read an exact byte range from a local blob.
    pub async fn read_range(&self, hash: Hash, offset: u64, length: u64) -> Result<Bytes> {
        if length == 0 {
            return Ok(Bytes::new());
        }
        let end = offset.checked_add(length).context("range end overflow")?;
        #[cfg(feature = "sim")]
        if self.corrupted.lock_safe().contains(&hash) {
            return Ok(Bytes::from(vec![0u8; length as usize]));
        }
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let mut reader = self.store.blobs().reader(hash);
        reader
            .seek(std::io::SeekFrom::Start(offset))
            .await
            .with_context(|| format!("seek {hash} offset={offset}"))?;
        let mut buf = vec![0u8; length as usize];
        reader
            .read_exact(&mut buf)
            .await
            .with_context(|| format!("read_exact {hash} [{offset},{end})"))?;
        Ok(Bytes::from(buf))
    }

    /// True if the blob is complete locally.
    pub async fn contains(&self, hash: Hash) -> Result<bool> {
        match self.store.blobs().get_bytes(hash).await {
            Ok(_) => Ok(true),
            Err(_) => Ok(false),
        }
    }

    /// Size of a pinned blob from the pin ledger, if known.
    pub fn pinned_size(&self, hash: Hash) -> Result<Option<u64>> {
        let conn = self.meta.lock_safe();
        let hash_hex = hash.to_hex();
        match conn.query_row(
            "SELECT size FROM pins WHERE hash = ?1",
            [&hash_hex],
            |row| row.get::<_, i64>(0),
        ) {
            Ok(size) => Ok(Some(size as u64)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// List all pinned hashes and sizes.
    pub fn list_pins(&self) -> Result<Vec<PinInfo>> {
        let conn = self.meta.lock_safe();
        let mut stmt = conn.prepare("SELECT hash, size FROM pins ORDER BY hash")?;
        let rows = stmt.query_map([], |row| {
            Ok(PinInfo {
                hash: row.get(0)?,
                size: row.get::<_, i64>(1)? as u64,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// True if the pin ledger contains this hash.
    pub fn is_pinned(&self, hash: Hash) -> Result<bool> {
        Ok(self.pinned_size(hash)?.is_some())
    }

    /// Export blob bytes to a filesystem path.
    pub async fn export_to_path(&self, hash: Hash, path: &Path) -> Result<u64> {
        let bytes = self.get_bytes(hash).await?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, &bytes).with_context(|| format!("write export {}", path.display()))?;
        Ok(bytes.len() as u64)
    }

    /// Unpin a blob from the ledger (decrements used_bytes). Does not require blob presence.
    pub fn unpin(&self, hash: Hash) -> Result<()> {
        let conn = self.meta.lock_safe();
        let hash_hex = hash.to_hex();
        let size: Option<i64> = conn
            .query_row(
                "SELECT size FROM pins WHERE hash = ?1",
                [&hash_hex],
                |row| row.get(0),
            )
            .ok();
        let Some(size) = size else {
            return Ok(());
        };
        conn.execute("DELETE FROM pins WHERE hash = ?1", [&hash_hex])?;
        let used: i64 = conn.query_row(
            "SELECT value FROM meta WHERE key = 'used_bytes'",
            [],
            |row| row.get(0),
        )?;
        let new_used = (used - size).max(0);
        conn.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'used_bytes'",
            [new_used],
        )?;
        Ok(())
    }

    /// Unpin and best-effort delete the on-disk blob payload under `blobs/data/`.
    pub async fn delete_blob(&self, hash: Hash) -> Result<()> {
        self.unpin(hash)?;
        // Best-effort GC of FsStore payload files (Shadow-friendly).
        let hex = hash.to_hex();
        let data_root = self
            .meta_path
            .parent()
            .map(|p| p.join("blobs").join("data"));
        if let Some(root) = data_root
            && let Ok(entries) = std::fs::read_dir(&root)
        {
            for ent in entries.flatten() {
                let name = ent.file_name();
                let name = name.to_string_lossy();
                if name.contains(hex.as_str()) || name.starts_with(&hex[..16.min(hex.len())]) {
                    let _ = std::fs::remove_file(ent.path());
                }
            }
        }
        Ok(())
    }
}

/// Why a ranged read failed.
#[derive(Debug)]
pub enum RangeError {
    /// The blob is not held locally.
    NotFound,
    /// The blob is held but shorter than the requested range.
    ShortRead,
    /// The store or filesystem failed.
    Io(anyhow::Error),
}

/// Pin ledger entry.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PinInfo {
    pub hash: String,
    pub size: u64,
}

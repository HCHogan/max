//! Content-addressed media store.
//!
//! Blobs are staged in `tmp/`, marked read-only (`0444`), and atomically
//! renamed to `objects/<first two hex digits>/<sha256>`.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use max_core::message::Sha256;
use sha2::Digest;
use tokio::fs;
use tokio::io::AsyncWriteExt;

/// Content-addressed on-disk blob store.
#[derive(Debug)]
pub struct Store {
    objects: PathBuf,
    tmp: PathBuf,
}

impl Store {
    /// Opens the store rooted at `dir`, clearing any incomplete staging files
    /// left in `tmp/` from previous runs.
    ///
    /// # Errors
    ///
    /// Returns an error if `tmp/` cannot be recreated.
    pub async fn open(dir: &Path) -> io::Result<Self> {
        let tmp = dir.join("tmp");
        match fs::remove_dir_all(&tmp).await {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        fs::create_dir_all(&tmp).await?;
        Ok(Self {
            objects: dir.join("objects"),
            tmp,
        })
    }

    /// Returns the canonical object path for `sha256`.
    #[must_use]
    pub fn path(&self, sha256: &Sha256) -> PathBuf {
        let name = sha256.as_str();
        self.objects.join(name.get(..2).unwrap_or("00")).join(name)
    }

    /// Stores `bytes` atomically and returns their SHA-256 digest. No-op if an
    /// object with the same hash already exists.
    ///
    /// # Errors
    ///
    /// Returns an error if writing the temporary file or renaming it fails.
    pub async fn put(&self, bytes: Vec<u8>) -> io::Result<Sha256> {
        let (sha256, bytes) = named(bytes).await?;
        let path = self.path(&sha256);
        if fs::try_exists(&path).await? {
            return Ok(sha256);
        }
        let partial = self
            .tmp
            .join(format!("{sha256}.{:016x}", rand::random::<u64>()));
        let written = async {
            fs::write(&partial, bytes).await?;
            self.place(&partial, &path).await
        }
        .await;
        if written.is_err() {
            let _ = fs::remove_file(&partial).await;
        }
        written.map(|()| sha256)
    }

    /// Opens a streaming staging file in `tmp/` for hashing and storing large
    /// blobs incrementally.
    ///
    /// # Errors
    ///
    /// Returns an error if the staging file cannot be created.
    pub async fn partial(&self) -> io::Result<Partial<'_>> {
        let path = self.tmp.join(format!("{:016x}", rand::random::<u64>()));
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await?;
        Ok(Partial {
            store: self,
            file,
            path,
            hasher: sha2::Sha256::new(),
            size: 0,
            placed: false,
        })
    }

    /// Marks `written` read-only (`0444`) and atomically renames it to `path`.
    async fn place(&self, written: &Path, path: &Path) -> io::Result<()> {
        fs::create_dir_all(path.parent().unwrap_or(&self.objects)).await?;
        fs::set_permissions(written, std::fs::Permissions::from_mode(0o444)).await?;
        fs::rename(written, path).await
    }
}

/// Streaming writer for staging a blob in `tmp/`. Unlinks the staging file on
/// drop if it was not moved into `objects/` (e.g., on abort or duplicate hash).
#[derive(Debug)]
pub struct Partial<'a> {
    store: &'a Store,
    file: fs::File,
    path: PathBuf,
    hasher: sha2::Sha256,
    size: u64,
    placed: bool,
}

impl Partial<'_> {
    /// Appends `bytes` to the staging file and updates the running SHA-256 hash.
    ///
    /// # Errors
    ///
    /// Returns an error if writing to disk fails.
    pub async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.hasher.update(bytes);
        self.size += bytes.len() as u64;
        self.file.write_all(bytes).await
    }

    /// Flushes and commits the staging file into `objects/`, returning its
    /// `(sha256, size)`.
    ///
    /// # Errors
    ///
    /// Returns an error if flushing, statting, or renaming the file fails.
    pub async fn finish(mut self) -> io::Result<(Sha256, u64)> {
        self.file.flush().await?;
        let sha256 = Sha256::of(std::mem::take(&mut self.hasher).finalize().into());
        let path = self.store.path(&sha256);
        if !fs::try_exists(&path).await? {
            self.store.place(&self.path, &path).await?;
            self.placed = true;
        }
        Ok((sha256, self.size))
    }
}

impl Drop for Partial<'_> {
    fn drop(&mut self) {
        // Single unlink is fast enough to run synchronously on drop.
        if !self.placed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Computes the SHA-256 digest of `bytes` on a blocking thread and returns
/// `(sha256, bytes)` without writing to disk.
///
/// # Errors
///
/// Returns an error if the blocking task fails to join.
pub async fn named(bytes: Vec<u8>) -> io::Result<(Sha256, Vec<u8>)> {
    // Offload hashing of large media blobs (e.g., videos) from async worker threads.
    let hashed = move || (Sha256::of(sha2::Sha256::digest(&bytes).into()), bytes);
    tokio::task::spawn_blocking(hashed)
        .await
        .map_err(io::Error::other)
}

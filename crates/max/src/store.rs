//! The content store: each file under `objects/<first two hex digits>/<sha256>`,
//! read-only, written to `tmp/` first and renamed into place whole.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use sha2::Digest;
use tokio::fs;
use tokio::io::AsyncWriteExt;

#[derive(Debug)]
pub struct Store {
    objects: PathBuf,
    tmp: PathBuf,
}

impl Store {
    /// Opens the store at `dir`, throwing away what an earlier run left
    /// half-written.
    ///
    /// # Errors
    ///
    /// Returns an error if `tmp/` can't be made again.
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

    /// Where the file named `sha256` is.
    #[must_use]
    pub fn path(&self, sha256: &str) -> PathBuf {
        self.objects
            .join(sha256.get(..2).unwrap_or("00"))
            .join(sha256)
    }

    /// A file to write a new object to, which is named by what it holds.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be made.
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

    /// Stores `bytes` and returns their SHA-256 and size.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be written.
    pub async fn put(&self, bytes: &[u8]) -> io::Result<(String, u64)> {
        let mut partial = self.partial().await?;
        partial.write(bytes).await?;
        partial.finish().await
    }
}

/// An object being written; removed when dropped unfinished.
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
    /// # Errors
    ///
    /// Returns an error if the file can't be written.
    pub async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.hasher.update(bytes);
        self.size += bytes.len() as u64;
        self.file.write_all(bytes).await
    }

    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Puts the file in its place and returns its SHA-256 and size.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be flushed or renamed.
    pub async fn finish(mut self) -> io::Result<(String, u64)> {
        self.file.flush().await?;
        let digest = std::mem::take(&mut self.hasher).finalize();
        let sha256: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        let path = self.store.path(&sha256);
        if !fs::try_exists(&path).await? {
            fs::create_dir_all(path.parent().unwrap_or(&self.store.objects)).await?;
            fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o444)).await?;
            fs::rename(&self.path, &path).await?;
            self.placed = true;
        }
        Ok((sha256, self.size))
    }
}

impl Drop for Partial<'_> {
    fn drop(&mut self) {
        if !self.placed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

//! Safe host-side file access into a conversation VM's `/work` directory.
//!
//! Because the guest controls `/work` and may create arbitrary symlinks, all
//! host reads traverse paths component-by-component with `openat` and
//! `O_NOFOLLOW` so symlinks cannot escape into the host filesystem. What a
//! guest's tools send and fetch doesn't come this way: see `service/media.rs`.

use std::fs::{File, Metadata};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use super::Failure;

/// Normalizes a guest `path` (absolute under `/work` or relative to it) into a
/// relative path within `/work`, rejecting `..`, root escapes, and empty paths.
pub(crate) fn beneath_work(path: &str) -> Result<PathBuf, Failure> {
    let path = Path::new(path);
    let path = path.strip_prefix("/work").unwrap_or(path);
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => relative.push(name),
            Component::CurDir => {}
            _ => {
                return Err(Failure::new(
                    "bad_path",
                    "only files under /work, and no .. in the path",
                ));
            }
        }
    }
    if relative.as_os_str().is_empty() {
        return Err(Failure::new("bad_path", "path must name a file"));
    }
    Ok(relative)
}

/// Reads `relative` under `work` (up to `most` bytes), opening each path
/// component with `O_NOFOLLOW` to block symlink escapes. Blocking.
pub(crate) fn read(work: &Path, relative: &Path, most: u64) -> Result<Vec<u8>, Failure> {
    let (mut file, metadata) = open(work, relative, most)?;
    let shown = shown(relative);
    let unreadable =
        |error: std::io::Error| Failure::new("unreadable", format!("can't read {shown}: {error}"));
    // Pre-allocate from `metadata.len()`; `Take::read_to_end` does not size from the file.
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    (&mut file)
        .take(most + 1)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    if bytes.len() as u64 > most {
        return Err(too_big(relative, most));
    }
    Ok(bytes)
}

/// Opens regular file `relative` under `work` without following symlinks,
/// verifying its initial size is at most `most` bytes (callers must still cap
/// reads since the guest can append concurrently). Blocking.
pub(super) fn open(work: &Path, relative: &Path, most: u64) -> Result<(File, Metadata), Failure> {
    let shown = shown(relative);
    let failed = |errno: Errno| match errno {
        Errno::NOENT => Failure::new("not_found", format!("{shown} doesn't exist")),
        Errno::LOOP | Errno::NOTDIR | Errno::MLINK => Failure::new(
            "bad_path",
            format!("{shown}: a symlink is on the path, or part of it isn't a directory"),
        ),
        errno => Failure::new("unreadable", format!("can't read {shown}: {errno}")),
    };
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir =
        rustix::fs::open(work, flags | OFlags::DIRECTORY, Mode::empty()).map_err(failed)?;
    let names: Vec<_> = relative.iter().collect();
    let Some((last, parents)) = names.split_last() else {
        return Err(Failure::new("bad_path", "path must name a file"));
    };
    for name in parents {
        dir = rustix::fs::openat(&dir, *name, flags | OFlags::DIRECTORY, Mode::empty())
            .map_err(failed)?;
    }
    // Use `O_NONBLOCK` so opening a guest-created FIFO cannot hang the host.
    let file =
        rustix::fs::openat(&dir, *last, flags | OFlags::NONBLOCK, Mode::empty()).map_err(failed)?;
    let file = File::from(file);
    let metadata = file
        .metadata()
        .map_err(|error| Failure::new("unreadable", format!("can't read {shown}: {error}")))?;
    if !metadata.is_file() {
        return Err(Failure::new(
            "bad_path",
            format!("{shown} isn't a regular file"),
        ));
    }
    if metadata.len() > most {
        return Err(too_big(relative, most));
    }
    Ok((file, metadata))
}

/// Formats `relative` as its guest-visible `/work/...` path.
pub(super) fn shown(relative: &Path) -> String {
    Path::new("/work").join(relative).display().to_string()
}

/// Builds a `too_big` failure reporting the `most` MiB limit.
pub(super) fn too_big(relative: &Path, most: u64) -> Failure {
    Failure::new(
        "too_big",
        format!("{} is over {} MiB", shown(relative), most >> 20),
    )
}

#[cfg(test)]
mod tests;

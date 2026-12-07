//! Safe host-side file access into a conversation VM's `/work` directory.
//!
//! Because the guest controls `/work` and may create arbitrary symlinks, all
//! host reads and writes traverse paths component-by-component with `openat`
//! and `O_NOFOLLOW` so symlinks cannot escape into the host filesystem.

use std::fs::{File, Metadata};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use rustix::fd::OwnedFd;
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

/// Copies host file `from` into `<work>/<dir>/<name>`, creating `dir` if
/// needed and atomically replacing any existing file at `name`. Blocking.
pub(super) fn put(work: &Path, dir: &str, name: &str, from: &Path) -> Result<(), Failure> {
    place(work, dir, name, |file| {
        File::open(from).and_then(|mut source| std::io::copy(&mut source, file))?;
        Ok(())
    })
}

const CREATED: OFlags = OFlags::WRONLY
    .union(OFlags::CREATE)
    .union(OFlags::EXCL)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// Creates and opens `dir` under `work` one component at a time with
/// `O_NOFOLLOW`, rejecting `..` and symlinks.
fn make_dir(work: &Path, dir: &str) -> Result<OwnedFd, Errno> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::DIRECTORY;
    let mut at = rustix::fs::open(work, flags, Mode::empty())?;
    for name in dir
        .split('/')
        .filter(|name| !name.is_empty() && *name != ".")
    {
        if name == ".." {
            return Err(Errno::INVAL);
        }
        match rustix::fs::mkdirat(&at, name, Mode::from_raw_mode(0o755)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(errno) => return Err(errno),
        }
        at = rustix::fs::openat(&at, name, flags, Mode::empty())?;
    }
    Ok(at)
}

/// Maps filesystem errors writing `/work/<dir>/<name>` to a [`Failure`].
fn written<'a>(dir: &'a str, name: &'a str) -> impl Fn(Errno) -> Failure + 'a {
    move |errno| {
        let shown = format!("/work/{dir}/{name}");
        match errno {
            Errno::LOOP | Errno::NOTDIR | Errno::MLINK | Errno::INVAL => Failure::new(
                "bad_path",
                format!("/work/{dir} isn't a directory, or is a symlink"),
            ),
            Errno::ISDIR | Errno::NOTEMPTY => {
                Failure::new("bad_path", format!("{shown} is a directory"))
            }
            Errno::EXIST => Failure::new("bad_path", format!("{shown} exists already")),
            errno => Failure::new("unwritable", format!("can't write {shown}: {errno}")),
        }
    }
}

/// Atomically writes a file at `<work>/<dir>/<name>` via a temp file and
/// `renameat`, keeping all directory and file operations `O_NOFOLLOW`-safe.
fn place(
    work: &Path,
    dir: &str,
    name: &str,
    fill: impl FnOnce(&mut File) -> std::io::Result<()>,
) -> Result<(), Failure> {
    let shown = format!("/work/{dir}/{name}");
    let failed = written(dir, name);
    let dir = make_dir(work, dir).map_err(&failed)?;
    let temporary = format!(".{:016x}.part", rand::random::<u64>());
    let file = rustix::fs::openat(&dir, &temporary, CREATED, Mode::from_raw_mode(0o644))
        .map_err(&failed)?;
    let renamed = match fill(&mut File::from(file)) {
        // Renaming a file over a directory yields `EISDIR`, `EEXIST`, or `ENOTEMPTY`.
        Ok(_) => rustix::fs::renameat(&dir, &temporary, &dir, name).map_err(|errno| match errno {
            Errno::EXIST => failed(Errno::ISDIR),
            errno => failed(errno),
        }),
        Err(error) => Err(Failure::new(
            "unwritable",
            format!("can't write {shown}: {error}"),
        )),
    };
    if renamed.is_err() {
        let _ = rustix::fs::unlinkat(&dir, &temporary, rustix::fs::AtFlags::empty());
    }
    renamed
}

#[cfg(test)]
mod tests;

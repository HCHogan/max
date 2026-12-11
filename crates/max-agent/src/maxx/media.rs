//! A file's bytes between `/work` and the host: a file a tool sends goes
//! to the host first (`POST /media`), which then knows it by its hash, and
//! a file of the chat's records comes by its handle (`GET
//! /media/<handle>`). The host reads and writes nothing under `/work`.

use std::path::{Path, PathBuf};

use futures_util::StreamExt as _;
use max_core::message::Sha256;
use serde::Deserialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{Context, Failure};

/// What the host answers a `/media` request with.
#[derive(Deserialize)]
struct Outcome {
    #[serde(default)]
    value: Option<Uploaded>,
    #[serde(default)]
    error: Option<Refused>,
}

#[derive(Deserialize)]
struct Uploaded {
    sha256: Sha256,
}

#[derive(Deserialize)]
struct Refused {
    code: String,
    message: String,
}

impl Context {
    /// Where the guest's `path` is: under the conversation's directory if
    /// relative, and `/work` itself is that directory.
    pub(super) fn local(&self, path: &str) -> PathBuf {
        match path.strip_prefix('/') {
            None => self.work.join(path),
            Some(absolute) => match absolute.strip_prefix("work") {
                Some("") => self.work.clone(),
                Some(under) if under.starts_with('/') => self.work.join(&under[1..]),
                _ => PathBuf::from(path),
            },
        }
    }

    /// Gives the host the bytes of the file at `path`, at most `most` of
    /// them, and returns the hash it knows them by.
    pub(super) async fn upload(&self, path: &str, most: u64) -> Result<Sha256, Failure> {
        let file = self.local(path);
        let about = tokio::fs::metadata(&file).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Failure::new("not_found", format!("{path} doesn't exist"))
            } else {
                Failure::new("unreadable", format!("can't read {path}: {error}"))
            }
        })?;
        if !about.is_file() {
            return Err(Failure::new(
                "bad_path",
                format!("{path} isn't a regular file"),
            ));
        }
        if about.len() > most {
            return Err(too_big(path, most));
        }
        if about.len() == 0 {
            return Err(Failure::new("empty", format!("{path} is empty")));
        }
        let opened = tokio::fs::File::open(&file).await;
        let opened = opened
            .map_err(|error| Failure::new("unreadable", format!("can't read {path}: {error}")))?;
        let lost = |error: reqwest::Error| {
            Failure::new("unreachable", format!("{path} didn't reach max ({error})"))
        };
        let body = reqwest::Body::wrap_stream(pieces(opened));
        let url = format!("{}/media", self.host);
        let request = reqwest::Client::new()
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .header(reqwest::header::CONTENT_LENGTH, about.len());
        let answer = request.body(body).send().await.map_err(lost)?;
        let status = answer.status();
        let text = answer.text().await.map_err(lost)?;
        match serde_json::from_str(&text) {
            Ok(Outcome {
                value: Some(uploaded),
                ..
            }) => Ok(uploaded.sha256),
            Ok(Outcome {
                error: Some(refused),
                ..
            }) => Err(Failure::new(refused.code, refused.message)),
            _ => Err(strange(status, &text)),
        }
    }

    /// Asks the host for the stored file `handle` names: its kind as the
    /// host knows it, its size, and its bytes still to come.
    pub(super) async fn fetch(&self, handle: &str) -> Result<Fetched, Failure> {
        let url = format!("{}/media/{}", self.host, encoded(handle));
        let answer = reqwest::get(url).await;
        let answer = answer.map_err(|error| lost(handle, &error))?;
        let status = answer.status();
        if !status.is_success() {
            let text = answer.text().await.map_err(|error| lost(handle, &error))?;
            return Err(match serde_json::from_str(&text) {
                Ok(Outcome {
                    error: Some(refused),
                    ..
                }) => Failure::new(refused.code, refused.message),
                _ => strange(status, &text),
            });
        }
        let kind = answer.headers().get(reqwest::header::CONTENT_TYPE);
        let mime = kind.and_then(|kind| Some(kind.to_str().ok()?.to_owned()));
        Ok(Fetched {
            handle: handle.to_owned(),
            mime,
            size: answer.content_length().unwrap_or_default(),
            answer,
        })
    }
}

/// A stored file on its way from the host.
pub(super) struct Fetched {
    handle: String,
    pub mime: Option<String>,
    pub size: u64,
    answer: reqwest::Response,
}

impl Fetched {
    /// Writes the bytes to `path`, in place of what was there.
    pub(super) async fn save(self, path: &Path) -> Result<(), Failure> {
        // Written beside it and moved over it, so that a reader of the
        // path never has half a file.
        let mut partial = path.as_os_str().to_owned();
        partial.push(format!(".{}.part", std::process::id()));
        let partial = PathBuf::from(partial);
        let written = async {
            if let Some(dir) = path.parent() {
                tokio::fs::create_dir_all(dir).await?;
            }
            let mut file = tokio::fs::File::create(&partial).await?;
            let mut pieces = self.answer.bytes_stream();
            while let Some(piece) = pieces.next().await {
                file.write_all(&piece.map_err(std::io::Error::other)?)
                    .await?;
            }
            file.flush().await?;
            tokio::fs::rename(&partial, path).await
        };
        if let Err(error) = written.await {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(lost(&self.handle, &error));
        }
        Ok(())
    }
}

fn lost(handle: &str, why: &dyn std::fmt::Display) -> Failure {
    let message = format!("{handle} didn't come from max ({why})");
    Failure::new("unreachable", message)
}

/// A file's bytes, a piece at a time.
fn pieces(file: tokio::fs::File) -> impl futures_util::Stream<Item = std::io::Result<Vec<u8>>> {
    futures_util::stream::unfold(Some(file), |file| async move {
        let mut file = file?;
        let mut piece = vec![0; 1 << 16];
        match file.read(&mut piece).await {
            Ok(0) => None,
            Ok(read) => {
                piece.truncate(read);
                Some((Ok(piece), Some(file)))
            }
            Err(error) => Some((Err(error), None)),
        }
    })
}

/// A `too_big` failure for the file at `path`, over `most` bytes.
pub(super) fn too_big(path: &str, most: u64) -> Failure {
    Failure::new("too_big", format!("{path} is over {} MiB", most >> 20))
}

/// An answer of max's that is no outcome.
fn strange(status: reqwest::StatusCode, text: &str) -> Failure {
    let head: String = text.chars().take(200).collect();
    Failure::new("refused", format!("max answered {status}: {head}"))
}

/// `handle` as a segment of a URL's path.
fn encoded(handle: &str) -> String {
    let mut out = String::new();
    for byte in handle.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

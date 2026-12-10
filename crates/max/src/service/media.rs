//! `/media`: how a VM's programs give Max a file and take one of the chat's.
//!
//! The host reads nothing in a VM's `/work` to send a file and writes nothing
//! there to fetch one. A program that sends a file uploads its bytes
//! (`POST /media`) and names them by their hash in the tool call; a program
//! that wants a file of the chat's records downloads it by its handle
//! (`GET /media/{handle}`). The guest's client does both under the tools'
//! names (`nix/tools.js`), so a tool takes and gives paths as before. Both
//! stream, so a file's size is not held in memory. See `docs/design/tools.md`.
//!
//! An agent in the VM gets what its model looks at here too: the model's
//! copy of a picture of the chat's (`GET /media/{handle}?variant=model`),
//! and of a picture or a video a tool call left for the model
//! (`POST /media/shown`), which the host checks and stores as it does for the
//! agent inside `max`.

use std::io;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, RawQuery, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::Utc;
use futures_util::{Stream, StreamExt};
use image::ImageFormat;
use max_core::limits::{PICTURE_BYTES, SENT_FILE_BYTES, VIDEO_BYTES};
use max_db::Db;
use max_db::media::{self, Blob};
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::task::spawn_blocking;
use tracing::warn;

use super::http::{Calling, answer, outcome};
use super::{Failure, chat_file, internal};
use crate::media::mp4;
use crate::media::pictures::Pictures;
use crate::media::prepare::prepare;
use crate::media::store::Store;

#[derive(Clone)]
struct Media {
    db: Db,
    store: Option<Arc<Store>>,
}

/// Builds the `/media` routes over the content store, if there is one.
pub fn router(db: Db, store: Option<Arc<Store>>) -> Router {
    Router::new()
        .route("/media", post(upload))
        .route("/media/shown", post(shown))
        .route("/media/{handle}", get(download))
        .with_state(Media { db, store })
}

fn refuse(status: StatusCode, failure: Failure) -> Response {
    answer(status, &outcome(Err(failure)))
}

/// The MIME type of a picture Max sends, by the bytes it begins with.
pub(super) fn picture(bytes: &[u8]) -> Option<&'static str> {
    match image::guess_format(bytes).ok()? {
        ImageFormat::Png => Some("image/png"),
        ImageFormat::Jpeg => Some("image/jpeg"),
        ImageFormat::Gif => Some("image/gif"),
        ImageFormat::WebP => Some("image/webp"),
        _ => None,
    }
}

/// The stored blob a tool call names with the hash its file was uploaded
/// as: `path` is the file's, for what is said of it.
///
/// # Errors
///
/// `not_uploaded` if the call brings no hash, or one of nothing stored: it
/// came by another way than the guest's client, which uploads the file.
pub(super) async fn uploaded(
    context: &super::Context,
    hash: Option<&str>,
    path: &str,
) -> Result<Blob, Failure> {
    let missing = || {
        let how = "tools.<name> and maxx upload a file before the call; another caller does it with POST /media and gives the hash as uploaded";
        Failure::new("not_uploaded", format!("{path} wasn't uploaded: {how}"))
    };
    let sha256 = hash
        .and_then(|hash| hash.parse().ok())
        .ok_or_else(missing)?;
    let mut conn = context.services.db.read().await?;
    let blob = media::blob(&mut conn, &sha256).await?;
    blob.ok_or_else(missing)
}

/// A `too_big` failure for the file at `path`, over `most` bytes.
pub(super) fn too_big(path: &str, most: u64) -> Failure {
    Failure::new("too_big", format!("{path} is over {} MiB", most >> 20))
}

/// Stores the request's body and answers `{sha256, mime, size}`. A picture
/// is decoded and gets its copy for the model here, so that what names the
/// hash later finds it ready.
async fn upload(Calling(_): Calling, State(media): State<Media>, body: Body) -> Response {
    let Some(store) = &media.store else {
        let none = Failure::new("unavailable", "files can't be sent from here");
        return refuse(StatusCode::NOT_FOUND, none);
    };
    match kept(&media.db, store, body).await {
        Ok(blob) => {
            let value = json!({ "sha256": blob.sha256, "mime": blob.mime, "size": blob.size });
            answer(StatusCode::OK, &outcome(Ok(value)))
        }
        Err(failure) => {
            let status = match failure.code {
                "too_big" => StatusCode::PAYLOAD_TOO_LARGE,
                "internal" => StatusCode::INTERNAL_SERVER_ERROR,
                _ => StatusCode::BAD_REQUEST,
            };
            refuse(status, failure)
        }
    }
}

async fn kept(db: &Db, store: &Store, body: Body) -> Result<Blob, Failure> {
    let failed = |error: io::Error| {
        warn!(%error, "couldn't store an upload");
        internal()
    };
    let mut partial = store.partial().await.map_err(failed)?;
    let mut pieces = body.into_data_stream();
    let mut size = 0;
    while let Some(piece) = pieces.next().await {
        let piece = piece.map_err(|error| {
            Failure::new("unreadable", format!("the upload broke off: {error}"))
        })?;
        size += piece.len() as u64;
        if size > SENT_FILE_BYTES {
            let most = SENT_FILE_BYTES >> 20;
            return Err(Failure::new(
                "too_big",
                format!("the file is over {most} MiB"),
            ));
        }
        partial.write(&piece).await.map_err(failed)?;
    }
    if size == 0 {
        return Err(Failure::new("empty", "the file is empty"));
    }
    let (sha256, size) = partial.finish().await.map_err(failed)?;
    let mut blob = Blob {
        sha256,
        mime: None,
        size,
        width: None,
        height: None,
        model_sha256: None,
    };
    if size <= PICTURE_BYTES {
        let bytes = tokio::fs::read(store.path(&blob.sha256)).await;
        let bytes = bytes.map_err(failed)?;
        if let Some(mime) = picture(&bytes) {
            let prepared = spawn_blocking(move || prepare(&bytes));
            // One that doesn't decode stays a file: it can't be sent as a picture.
            if let Ok(Some(prepared)) = prepared.await.map_err(|_| internal())? {
                let model = match prepared.copy {
                    Some(copy) => store.put(copy).await.map_err(failed)?,
                    None => blob.sha256.clone(),
                };
                blob.mime = Some(mime.to_owned());
                blob.width = Some(prepared.width);
                blob.height = Some(prepared.height);
                blob.model_sha256 = Some(model);
            }
        }
    }
    let mut conn = db.write().await?;
    media::remember(&mut conn, &blob, Utc::now()).await?;
    Ok(blob)
}

/// The header that carries the hash of what `POST /media/shown` answers
/// with: the name a tool's output gives the picture.
const SHA256: &str = "x-max-sha256";

/// The request's body, if it is within `most` bytes.
async fn whole(body: Body, most: u64) -> Result<Vec<u8>, Failure> {
    let mut bytes = Vec::new();
    let mut pieces = body.into_data_stream();
    while let Some(piece) = pieces.next().await {
        let piece = piece.map_err(|error| {
            Failure::new("unreadable", format!("the upload broke off: {error}"))
        })?;
        if (bytes.len() + piece.len()) as u64 > most {
            let most = most >> 20;
            return Err(Failure::new(
                "too_big",
                format!("the file is over {most} MiB"),
            ));
        }
        bytes.extend_from_slice(&piece);
    }
    Ok(bytes)
}

/// Takes a picture or a video a tool call left for the model, checks it as
/// the model's and stores it. A picture is answered with its copy for the
/// model, named by [`SHA256`]; a video with `{sha256, seconds}`, its bytes
/// being the caller's own.
async fn shown(
    Calling(_): Calling,
    State(media): State<Media>,
    RawQuery(left): RawQuery,
    body: Body,
) -> Response {
    let Some(store) = &media.store else {
        let none = Failure::new("unavailable", "nothing can be shown here");
        return refuse(StatusCode::NOT_FOUND, none);
    };
    let failed = |error: io::Error| {
        warn!(%error, "couldn't store what a call showed");
        internal()
    };
    let taken = async {
        // The query is the kind and nothing else: `?kind=image`.
        match left.as_deref().and_then(|left| left.strip_prefix("kind=")) {
            Some("image") => {
                let bytes = whole(body, PICTURE_BYTES).await?;
                let prepared = spawn_blocking(move || (prepare(&bytes), bytes));
                let (prepared, bytes) = prepared.await.map_err(|_| internal())?;
                let Ok(Some(prepared)) = prepared else {
                    return Err(Failure::new(
                        "not_a_picture",
                        "it isn't a PNG, JPEG, GIF or WebP that decodes",
                    ));
                };
                let copy = prepared.copy.unwrap_or(bytes);
                let kind = picture(&copy).unwrap_or("image/jpeg");
                let sha256 = store.put(copy.clone()).await.map_err(failed)?;
                let answer = Response::builder()
                    .header(header::CONTENT_TYPE, kind)
                    .header(SHA256, sha256.as_str())
                    .body(Body::from(copy));
                answer.map_err(|_| internal())
            }
            Some("video") => {
                let bytes = whole(body, VIDEO_BYTES).await?;
                let Some(length) = mp4::length(&bytes) else {
                    return Err(Failure::new("not_a_video", "it isn't an MP4 that decodes"));
                };
                // Whole seconds, one at least. The header's length is the
                // guest's word: one that is absurd fails the caller's budget.
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "`as` saturates, and a header's length is never negative"
                )]
                let seconds = u32::try_from(length.round() as u64)
                    .unwrap_or(u32::MAX)
                    .max(1);
                let sha256 = store.put(bytes).await.map_err(failed)?;
                let value = json!({ "sha256": sha256, "seconds": seconds });
                Ok(answer(StatusCode::OK, &outcome(Ok(value))))
            }
            kind => {
                let kind = kind.unwrap_or_default();
                Err(Failure::new("unknown", format!("nothing shows a {kind:?}")))
            }
        }
    };
    match taken.await {
        Ok(answer) => answer,
        Err(failure) => {
            let status = match failure.code {
                "too_big" => StatusCode::PAYLOAD_TOO_LARGE,
                "internal" => StatusCode::INTERNAL_SERVER_ERROR,
                _ => StatusCode::BAD_REQUEST,
            };
            refuse(status, failure)
        }
    }
}

/// The model's copy of the picture `handle` names in the caller's
/// conversation, waited for as a model call waits for one still on its way.
async fn for_model(
    media: &Media,
    store: &Arc<Store>,
    conversation: max_core::ids::ConversationId,
    handle: &str,
) -> Result<Response, Failure> {
    let (message, ordinal) =
        chat_file::parse(handle).ok_or_else(|| chat_file::bad_handle(handle))?;
    let pictures = Pictures {
        db: media.db.clone(),
        store: Arc::clone(store),
    };
    let copy = pictures.row(message, ordinal).await;
    // Whose the row is is asked of the stored file: a picture that has a
    // copy has one.
    let mut conn = media.db.read().await?;
    let stored = media::stored(&mut conn, message, ordinal).await?;
    drop(conn);
    let ours = stored.is_some_and(|stored| stored.conversation == conversation);
    let Some(copy) = copy.filter(|_| ours) else {
        return Err(chat_file::not_stored(handle));
    };
    let answer = Response::builder()
        .header(header::CONTENT_TYPE, copy.mime)
        .body(Body::from(copy.data.to_vec()));
    answer.map_err(|_| internal())
}

/// Streams the stored file `handle` names in the caller's conversation, or
/// answers with its copy for a model (`?variant=model`).
async fn download(
    Calling(conversation): Calling,
    State(media): State<Media>,
    Path(handle): Path<String>,
    RawQuery(wanted): RawQuery,
) -> Response {
    let Some(store) = &media.store else {
        let none = Failure::new("unavailable", "files can't be fetched here");
        return refuse(StatusCode::NOT_FOUND, none);
    };
    // The query is the variant and nothing else: `?variant=model`.
    match wanted.as_deref() {
        None => {}
        Some("variant=model") => {
            return match for_model(&media, store, conversation, &handle).await {
                Ok(answer) => answer,
                Err(failure) => {
                    let status = match failure.code {
                        "not_found" => StatusCode::NOT_FOUND,
                        "internal" => StatusCode::INTERNAL_SERVER_ERROR,
                        _ => StatusCode::BAD_REQUEST,
                    };
                    refuse(status, failure)
                }
            };
        }
        Some(query) => {
            let unknown = Failure::new("bad_request", format!("nothing is asked with ?{query}"));
            return refuse(StatusCode::BAD_REQUEST, unknown);
        }
    }
    let stored = async {
        let (message, ordinal) =
            chat_file::parse(&handle).ok_or_else(|| chat_file::bad_handle(&handle))?;
        let mut conn = media.db.read().await?;
        let stored = media::stored(&mut conn, message, ordinal).await?;
        stored
            .filter(|stored| stored.conversation == conversation)
            .ok_or_else(|| chat_file::not_stored(&handle))
    };
    let stored = match stored.await {
        Ok(stored) => stored,
        Err(failure) => {
            let status = match failure.code {
                "not_found" => StatusCode::NOT_FOUND,
                "internal" => StatusCode::INTERNAL_SERVER_ERROR,
                _ => StatusCode::BAD_REQUEST,
            };
            return refuse(status, failure);
        }
    };
    let file = match tokio::fs::File::open(store.path(&stored.sha256)).await {
        Ok(file) => file,
        Err(error) => {
            warn!(%error, sha256 = %stored.sha256, "a stored file can't be opened");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, internal());
        }
    };
    let kind = stored.mime.as_deref().unwrap_or("application/octet-stream");
    Response::builder()
        .header(header::CONTENT_TYPE, kind)
        .header(header::CONTENT_LENGTH, stored.size)
        .body(Body::from_stream(pieces(file)))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// A file's bytes, a piece at a time.
fn pieces(file: tokio::fs::File) -> impl Stream<Item = io::Result<Bytes>> {
    futures_util::stream::unfold(Some(file), |file| async move {
        let mut file = file?;
        let mut piece = vec![0; 1 << 16];
        match file.read(&mut piece).await {
            Ok(0) => None,
            Ok(read) => {
                piece.truncate(read);
                Some((Ok(Bytes::from(piece)), Some(file)))
            }
            Err(error) => Some((Err(error), None)),
        }
    })
}

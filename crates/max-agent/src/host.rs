//! The host, as its HTTP API at `MAX_URL` has it: `max-wire`'s bodies over
//! reqwest. Every answer that isn't a success is an [`ApiError`].

use futures_util::StreamExt;
use max_wire::{
    ApiError, Done, EditMessage, ErrorCode, Event, EventId, Info, Platform, PostMessage, Posted,
    Reaction, Stored, UploadKind,
};
use reqwest::{Method, RequestBuilder, Response};
use serde::de::DeserializeOwned;

/// Where the host is when `MAX_URL` doesn't say: its socket's forward in
/// the VM.
pub const DEFAULT_URL: &str = "http://127.0.0.1:7777";

/// What went wrong with a call of the host's.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The host answered with an error.
    #[error("{} ({:?}): {}", .0.error.code.status(), .0.error.code, .0.error.message)]
    Api(ApiError),
    /// The host couldn't be reached, or its answer broke off.
    #[error("the host is unreachable: {0}")]
    Http(#[from] reqwest::Error),
    #[error("the host's answer isn't what was expected: {0}")]
    Json(#[from] serde_json::Error),
}

impl Error {
    /// The error's code, as the host's errors have one.
    #[must_use]
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Api(error) => error.error.code,
            Self::Http(_) => ErrorCode::Unavailable,
            Self::Json(_) => ErrorCode::Internal,
        }
    }
}

/// Why not all of what [`Host::send`] was given was sent.
#[derive(Debug, thiserror::Error)]
#[error("{}{error}", self.before())]
pub struct Unsent {
    /// The messages that were sent before the one that wasn't.
    pub sent: Vec<Posted>,
    /// How many messages there were to send.
    pub of: usize,
    pub error: Error,
}

impl Unsent {
    /// What was sent, so that whoever tries again sends only the rest.
    fn before(&self) -> String {
        if self.sent.is_empty() {
            return String::new();
        }
        let ids: Vec<String> = self.sent.iter().map(|one| format!("#{}", one.id)).collect();
        format!(
            "it goes as {} messages, and the first {} were sent ({}); the next wasn't: ",
            self.of,
            ids.len(),
            ids.join(", ")
        )
    }
}

/// `message` as the messages `platform` takes it in, in order. QQ takes a
/// file a message, with text only under a picture: the text goes under the
/// first file if that is a picture, or else ahead of the files. The first
/// message is the reply.
fn split(platform: Platform, mut message: PostMessage) -> Vec<PostMessage> {
    if platform != Platform::Qq || message.attachments.is_empty() {
        return vec![message];
    }
    let mut files = std::mem::take(&mut message.attachments).into_iter();
    let silent = message.silent;
    let mut messages = vec![message];
    if messages[0].text.trim().is_empty()
        || (files.as_slice().first()).is_some_and(|file| file.kind == UploadKind::Image)
    {
        messages[0].attachments.extend(files.next());
    }
    messages.extend(files.map(|file| PostMessage {
        attachments: vec![file],
        silent,
        ..PostMessage::default()
    }));
    messages
}

/// A client of the host's.
#[derive(Clone, Debug)]
pub struct Host {
    http: reqwest::Client,
    base: String,
}

impl Host {
    /// The host at `base`, such as [`DEFAULT_URL`].
    #[must_use]
    pub fn new(base: &str) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: base.trim_end_matches('/').to_owned(),
        }
    }

    /// The host at `MAX_URL`, or [`DEFAULT_URL`].
    #[must_use]
    pub fn from_env() -> Self {
        Self::new(&std::env::var("MAX_URL").unwrap_or_else(|_| DEFAULT_URL.to_owned()))
    }

    #[must_use]
    pub fn base(&self) -> &str {
        &self.base
    }

    /// A request of `path`, which begins with `/`.
    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.http.request(method, format!("{}{path}", self.base))
    }

    /// # Errors
    ///
    /// [`Error`] when the call fails.
    pub async fn info(&self) -> Result<Info, Error> {
        json(self.request(Method::GET, "/info")).await
    }

    /// The sandbox's events after `after`: those there are, then each as
    /// it comes.
    ///
    /// # Errors
    ///
    /// [`Error`] when the stream can't begin.
    pub async fn events(&self, after: EventId) -> Result<Events, Error> {
        let path = format!("/events?after={after}");
        let response = checked(self.request(Method::GET, &path).send().await?).await?;
        Ok(Events {
            stream: Box::pin(
                response
                    .bytes_stream()
                    .map(|chunk| chunk.map(|bytes| bytes.to_vec())),
            ),
            buf: Vec::new(),
        })
    }

    /// # Errors
    ///
    /// [`Error`] when the platform refused it or the call failed.
    pub async fn post(&self, source: &str, message: &PostMessage) -> Result<Posted, Error> {
        let path = format!("/sources/{source}/messages");
        json(self.request(Method::POST, &path).json(message)).await
    }

    /// Sends `message` to `source`, as several messages where its platform
    /// doesn't take it as one; gives each that was sent, in order, one at
    /// least.
    ///
    /// # Errors
    ///
    /// [`Unsent`] at the first that isn't sent: the rest aren't tried.
    pub async fn send(&self, source: &str, message: PostMessage) -> Result<Vec<Posted>, Unsent> {
        let mut sent = Vec::new();
        let messages = if message.attachments.is_empty() {
            vec![message]
        } else {
            let info = self.info().await.map_err(|error| Unsent {
                sent: Vec::new(),
                of: 1,
                error,
            })?;
            match info.sources.iter().find(|known| known.id == source) {
                Some(to) => split(to.platform, message),
                None => vec![message],
            }
        };
        for message in &messages {
            match self.post(source, message).await {
                Ok(posted) => sent.push(posted),
                Err(error) => {
                    let of = messages.len();
                    return Err(Unsent { sent, of, error });
                }
            }
        }
        Ok(sent)
    }

    /// # Errors
    ///
    /// [`Error`] when the platform refused it or the call failed.
    pub async fn edit(&self, source: &str, id: EventId, text: String) -> Result<Done, Error> {
        let path = format!("/sources/{source}/messages/{id}");
        json(
            self.request(Method::PATCH, &path)
                .json(&EditMessage { text }),
        )
        .await
    }

    /// # Errors
    ///
    /// [`Error`] when the platform refused it or the call failed.
    pub async fn delete(&self, source: &str, id: EventId) -> Result<Done, Error> {
        let path = format!("/sources/{source}/messages/{id}");
        json(self.request(Method::DELETE, &path)).await
    }

    /// # Errors
    ///
    /// [`Error`] when the platform refused it or the call failed.
    pub async fn react(&self, source: &str, id: EventId, emoji: String) -> Result<Done, Error> {
        let path = format!("/sources/{source}/messages/{id}/reactions");
        json(self.request(Method::POST, &path).json(&Reaction { emoji })).await
    }

    /// Shows that Max is typing in `source`.
    ///
    /// # Errors
    ///
    /// [`Error`] when the call fails.
    pub async fn typing(&self, source: &str) -> Result<(), Error> {
        let path = format!("/sources/{source}/typing");
        checked(self.request(Method::POST, &path).send().await?).await?;
        Ok(())
    }

    /// Stores `bytes` as a file of the sandbox's, of type `mime` if it is
    /// known.
    ///
    /// # Errors
    ///
    /// [`Error`] when it is too big or the call fails.
    pub async fn put_media(&self, bytes: Vec<u8>, mime: Option<&str>) -> Result<Stored, Error> {
        let mut request = self.request(Method::POST, "/media");
        if let Some(mime) = mime {
            request = request.header(reqwest::header::CONTENT_TYPE, mime);
        }
        json(request.body(bytes)).await
    }

    /// The bytes of the file whose SHA-256 is or begins with `sha256`.
    ///
    /// # Errors
    ///
    /// [`Error`] when there is no such file of the sandbox's.
    pub async fn media(&self, sha256: &str) -> Result<Vec<u8>, Error> {
        self.media_with_mime(sha256).await.map(|(bytes, _)| bytes)
    }

    /// The bytes and `Content-Type` MIME of the file whose SHA-256 is or begins
    /// with `sha256`.
    ///
    /// # Errors
    ///
    /// [`Error`] when there is no such file of the sandbox's.
    pub async fn media_with_mime(&self, sha256: &str) -> Result<(Vec<u8>, Option<String>), Error> {
        let path = format!("/media/{sha256}");
        let response = checked(self.request(Method::GET, &path).send().await?).await?;
        let mime = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|mime| !mime.is_empty() && mime != "application/octet-stream");
        Ok((response.bytes().await?.to_vec(), mime))
    }
}

/// The answer to `request`, read as JSON.
///
/// # Errors
///
/// [`Error`] when the call fails or the host answers with an error.
pub async fn json<T: DeserializeOwned>(request: RequestBuilder) -> Result<T, Error> {
    let response = checked(request.send().await?).await?;
    Ok(serde_json::from_slice(&response.bytes().await?)?)
}

/// `response`, if it is a success; its [`ApiError`] otherwise.
///
/// # Errors
///
/// [`Error::Api`] when the host answered with an error.
pub async fn checked(response: Response) -> Result<Response, Error> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.bytes().await?;
    let error = serde_json::from_slice(&body).unwrap_or_else(|_| {
        let code = match status.as_u16() {
            400 => ErrorCode::BadRequest,
            403 => ErrorCode::Forbidden,
            404 => ErrorCode::NotFound,
            413 => ErrorCode::TooBig,
            429 => ErrorCode::RateLimited,
            502 => ErrorCode::UpstreamFailed,
            503 => ErrorCode::Unavailable,
            504 => ErrorCode::DeliveryUnknown,
            _ => ErrorCode::Internal,
        };
        let text = String::from_utf8_lossy(&body);
        ApiError::new(code, format!("{status}: {}", text.trim()))
    });
    Err(Error::Api(error))
}

type Bytes =
    std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Vec<u8>, reqwest::Error>> + Send>>;

/// The stream of `GET /events`: an event a line.
pub struct Events {
    stream: Bytes,
    buf: Vec<u8>,
}

impl std::fmt::Debug for Events {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Events").finish_non_exhaustive()
    }
}

impl Events {
    /// The next event; `None` when the host ended the stream. Cancel safe:
    /// a line read in part stays read.
    ///
    /// # Errors
    ///
    /// [`Error`] when the stream breaks off or a line isn't an event.
    pub async fn next(&mut self) -> Result<Option<Event>, Error> {
        loop {
            if let Some(end) = self.buf.iter().position(|&byte| byte == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=end).collect();
                if line.trim_ascii().is_empty() {
                    continue;
                }
                return Ok(Some(serde_json::from_slice(&line)?));
            }
            match self.stream.next().await {
                Some(chunk) => self.buf.extend_from_slice(&chunk?),
                None => return Ok(None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use max_wire::Upload;

    use super::*;

    /// Each message as its reply, its text and its files.
    fn told(messages: &[PostMessage]) -> Vec<String> {
        let one = |message: &PostMessage| {
            let files = message.attachments.iter().map(|file| file.sha256.as_str());
            let files = files.collect::<Vec<_>>().join("+");
            format!("{:?} {:?} {files}", message.reply_to, message.text)
        };
        messages.iter().map(one).collect()
    }

    fn message(text: &str, files: &[(&str, UploadKind)]) -> PostMessage {
        let upload = |&(name, kind): &(&str, UploadKind)| Upload {
            sha256: name.to_owned(),
            kind,
            name: None,
            spoiler: false,
        };
        PostMessage {
            text: text.to_owned(),
            reply_to: Some(7),
            attachments: files.iter().map(upload).collect(),
            silent: false,
        }
    }

    #[test]
    fn qq_takes_a_file_a_message() {
        use UploadKind::{File, Image};
        let qq = |text, files: &[_]| told(&split(Platform::Qq, message(text, files)));
        assert_eq!(qq("只有字", &[]), [r#"Some(7) "只有字" "#]);
        assert_eq!(
            qq("看图", &[("a", Image), ("b", Image), ("c", File)]),
            [r#"Some(7) "看图" a"#, r#"None "" b"#, r#"None "" c"#]
        );
        assert_eq!(
            qq("报告", &[("a", File), ("b", Image)]),
            [r#"Some(7) "报告" "#, r#"None "" a"#, r#"None "" b"#]
        );
        assert_eq!(
            qq("", &[("a", File), ("b", File)]),
            [r#"Some(7) "" a"#, r#"None "" b"#]
        );
        let whole = message("看图", &[("a", Image), ("b", File)]);
        assert_eq!(split(Platform::Discord, whole.clone()), [whole]);
    }
}

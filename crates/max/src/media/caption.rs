//! Image and sticker captioning worker.
//!
//! Generates a single text caption per unique file hash (`sha256`). Captions
//! appear in rendered history when original images are unavailable and are
//! indexed by the sticker library. See `docs/design/platforms.md`.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use color_eyre::eyre::{Result, bail};
use max_core::item::{Image, Item, ItemKind};
use max_core::message::Sha256;
use max_core::run::Request;
use max_db::captions::{self, Caption, Kind};
use max_db::{Db, usage};
use tokio::sync::Semaphore;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::pictures::Pictures;
use crate::llm::Chosen;
use crate::scope::Scope;
use crate::worker::Busy;

/// Timeout for a single captioning model call.
const CALL: Duration = Duration::from_secs(120);
/// Maximum concurrent captioning requests.
const AT_ONCE: usize = 2;
/// Backoff before the single retry. If the retry also fails, an empty caption
/// is stored to prevent repeated attempts.
const RETRY: Duration = Duration::from_secs(60);

/// Lookback window for the startup backfill scan of uncaptioned media.
const SCAN: TimeDelta = TimeDelta::days(14);
/// Maximum length of a stored caption, in characters.
const MOST: usize = 300;

const IMAGE: &str = "你在给群聊记录里的图片写简介，给之后读记录、看不到原图的人用。看图写一到两句中文：\
画面主要是什么；是截图的话说明是什么内容（报错、代码、网页、聊天记录等），关键文字原样摘录。\
直接写简介，不要开场白，也不要加引号。";

const STICKER: &str = "你在给群聊里的表情包写简介，用来在表情包库里按意思搜，也给之后读记录、看不到图的人用。\
看图写一到两句中文：画面内容、图里的文字（原样引用）、表达的情绪，以及适合什么时候用\
（比如嘲讽、幸灾乐祸、无语、赞同、开心、贴贴、催促）。直接写简介，不要开场白，也不要加引号。\
这张图要是不适合拿来当表情包发（真人生活照、带个人信息的聊天截图、普通照片），在简介前面加上“SKIP：”。";

/// Dependencies for the media captioning worker.
#[derive(Debug)]
pub struct Captioner {
    pub db: Db,
    /// Vision-capable model used for captioning.
    pub chosen: Chosen,
    /// Reads a picture's bytes for the captioning call.
    pub pictures: Arc<Pictures>,
}

/// Image or sticker queued for captioning.
#[derive(Clone)]
pub struct Picture {
    /// Reference to a message media entry containing this blob.
    pub image: Image,
    /// Content hash identifying the file.
    pub sha256: Sha256,
}

// Deduplicate by content hash regardless of which message carried the file.
impl PartialEq for Picture {
    fn eq(&self, other: &Self) -> bool {
        self.sha256 == other.sha256
    }
}

impl Eq for Picture {}

impl fmt::Debug for Picture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.image.handle(), self.sha256)
    }
}

impl Captioner {
    /// Runs the captioning loop until `stop` is cancelled or `stored` closes.
    ///
    /// Performs a startup scan over the last 14 days for uncaptioned media,
    /// then captions newly stored pictures as they arrive. In-flight tasks are
    /// aborted on shutdown and retried on the next startup scan.
    pub async fn run(self, mut stored: UnboundedReceiver<Picture>, stop: CancellationToken) {
        let captioner = Arc::new(self);
        let slots = Arc::new(Semaphore::new(AT_ONCE));
        // Deduplicate in-flight hashes so repeated stickers are not captioned concurrently.
        let busy = Busy::default();
        let mut captioning = Scope::new();
        let mut start = |picture: Picture| {
            let Some(claim) = busy.claim(&picture.sha256) else {
                return;
            };
            let (captioner, slots) = (Arc::clone(&captioner), Arc::clone(&slots));
            captioning.spawn(move |_| async move {
                let _claim = claim;
                if let Err(error) = captioner.tries(&picture, &slots, RETRY).await {
                    warn!(unit = ?picture, "couldn't caption: {error:#}");
                }
            });
        };
        match captioner.scan().await {
            Ok(missed) => missed.into_iter().for_each(&mut start),
            Err(error) => warn!("the caption scan failed: {error:#}"),
        }
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                picture = stored.recv() => match picture {
                    Some(picture) => start(picture),
                    None => break,
                },
            }
        }
        captioning.close(Duration::ZERO).await;
    }

    async fn scan(&self) -> Result<Vec<Picture>> {
        let mut conn = self.db.write().await?;
        let missed = captions::uncaptioned(&mut conn, Utc::now() - SCAN).await?;
        Ok(missed
            .into_iter()
            .map(|missed| Picture {
                image: Image {
                    kind: missed.kind,
                    message: missed.message,
                    ordinal: missed.ordinal,
                },
                sha256: missed.sha256,
            })
            .collect())
    }

    /// Captions `picture` if not already captioned, retrying once after
    /// `retry` before recording an empty caption. Releases the concurrency
    /// semaphore between attempts.
    async fn tries(&self, picture: &Picture, slots: &Semaphore, retry: Duration) -> Result<()> {
        let Some(kind) = Kind::of(picture.image.kind) else {
            return Ok(());
        };
        let mut conn = self.db.read().await?;
        if captions::exists(&mut conn, &picture.sha256).await? {
            return Ok(());
        }
        drop(conn);
        let mut retry = Some(retry);
        let (text, skip) = loop {
            let said = {
                let _slot = slots.acquire().await?;
                self.caption(picture, kind).await
            };
            match (said, retry.take()) {
                (Ok(said), _) => break said,
                (Err(error), Some(wait)) => {
                    debug!(unit = ?picture, "a caption failed: {error:#}");
                    sleep(wait).await;
                }
                (Err(error), None) => {
                    warn!(unit = ?picture, "gave up a caption: {error:#}");
                    break (String::new(), false);
                }
            }
        };
        let model = self.chosen.reference();
        let caption = Caption {
            sha256: &picture.sha256,
            kind,
            text: &text,
            skip,
            model: Some(&model),
            at: Utc::now(),
        };
        let mut conn = self.db.write().await?;
        captions::write(&mut conn, &caption).await?;
        Ok(())
    }

    /// Calls the captioning model and returns `(caption_text, skip_flag)`.
    async fn caption(&self, picture: &Picture, kind: Kind) -> Result<(String, bool)> {
        let (system, lead) = match kind {
            Kind::Image => (IMAGE, "这张图："),
            Kind::Sticker => (STICKER, "这个表情包："),
        };
        let chosen = &self.chosen;
        let request = Request {
            model: chosen.tag.clone(),
            items: [
                Item::new(
                    ItemKind::System {
                        text: system.into(),
                    },
                    0,
                ),
                Item::new(
                    ItemKind::User {
                        text: lead.into(),
                        images: vec![picture.image],
                    },
                    0,
                ),
            ]
            .map(Arc::new)
            .into(),
            tools: &[],
            max_output: chosen.max_output,
            roster: BTreeSet::default(),
        };
        let Some(media) = self.pictures.read(picture.image).await else {
            bail!("the picture can't be read");
        };
        let mut pictures = max_llm::Pictures::default();
        pictures.add_row(picture.image, media);
        let purpose = usage::Purpose::Caption;
        let said = chosen
            .complete(&self.db, purpose, None, &request, &pictures, CALL)
            .await?;
        parse(&said, kind)
    }
}

/// Normalizes model output into a single-line, unquoted caption truncated to
/// [`MOST`] characters, and extracts any leading `SKIP` marker for stickers.
fn parse(said: &str, kind: Kind) -> Result<(String, bool)> {
    let mut text = said.trim();
    let mut skip = false;
    if kind == Kind::Sticker
        && let Some(rest) = text
            .get(..4)
            .filter(|word| word.eq_ignore_ascii_case("SKIP"))
            .and_then(|_| text.get(4..))
    {
        skip = true;
        text = rest.trim_start_matches([':', '：', ',', '，', ' ', '\n']);
    }
    let text = text.trim().trim_matches(['"', '“', '”', '「', '」']).trim();
    let text: String = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MOST)
        .collect();
    if text.is_empty() && !skip {
        bail!("the model wrote no caption");
    }
    Ok((text, skip))
}

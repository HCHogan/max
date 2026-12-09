//! Global sticker search index backing `find_stickers`, deduplicated by
//! content hash across all conversations. See `docs/design/platforms.md`.

use std::collections::HashMap;

use max_core::ids::MessageId;
use max_core::message::{MediaKind, Node, media};
use sqlx::types::Json;

use crate::Conn;
use crate::recall::{contained, pattern, ranked};

/// Sticker search hit pointing to the most recent message containing the blob.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sticker {
    pub message: MessageId,
    /// Zero-based media ordinal within `message`.
    pub ordinal: u16,
    /// Caption text describing the sticker.
    pub caption: String,
}

/// Returns up to `limit` distinct non-skipped stickers whose captions contain
/// any of `terms` (case-folded by [`crate::recall::fold`]), ordered by
/// contained term count descending, then most recently seen. Each points to
/// the latest message that sent the blob as a sticker.
pub async fn matching(conn: &mut Conn, terms: &[String], limit: u8) -> sqlx::Result<Vec<Sticker>> {
    let patterns: Vec<String> = terms.iter().map(|term| pattern(term)).collect();
    let captions = sqlx::query!(
        r"select sha256, text from media_captions
          where kind = 'sticker' and not skip and text <> ''
            and exists (select 1 from json_each($1) p where text like p.value escape '\')",
        Json(&patterns)
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut hits: HashMap<String, (String, Vec<usize>)> = HashMap::new();
    for caption in captions {
        let has = contained([caption.text.as_str()], terms);
        if !has.is_empty() {
            hits.insert(caption.sha256, (caption.text, has));
        }
    }
    let shas: Vec<String> = hits.keys().cloned().collect();
    // Every message that has one of the blobs, newest first: the first that
    // sent it as a sticker is the one a hit points to.
    let uses = sqlx::query!(
        r#"
        select mm.sha256, mm.message_id, mm.ordinal, m.nodes as "nodes: Json<Vec<Node>>"
        from message_media mm join messages m on m.id = mm.message_id
        where mm.sha256 in (select value from json_each($1))
        order by mm.message_id desc
        "#,
        Json(&shas)
    )
    .fetch_all(conn)
    .await?;
    let mut found = Vec::new();
    for used in uses {
        let Ok(ordinal) = u16::try_from(used.ordinal) else {
            continue;
        };
        let sticker = media(&used.nodes.0)
            .any(|(n, _, meta)| n == ordinal && meta.kind == MediaKind::Sticker);
        if !sticker {
            continue;
        }
        let Some((caption, has)) = hits.remove(&used.sha256) else {
            continue;
        };
        let sticker = Sticker {
            message: MessageId::new(used.message_id),
            ordinal,
            caption,
        };
        found.push((sticker, has));
    }
    let ranked = ranked(found, usize::from(limit), |sticker| sticker.message.get());
    Ok(ranked.into_iter().map(|(sticker, _)| sticker).collect())
}

//! Max's Markdown as Discord shows it, in messages Discord takes: see
//! "Outbound" in docs/design/discord.md.

/// The most characters a message of a bot's holds.
pub const LIMIT: usize = 2000;
/// The most characters a card's body takes in one message: Components V2
/// holds 4,000 in all of a message's text, and the card's title and its
/// unit's line take some.
pub const CARD_LIMIT: usize = 3600;

/// `text` as Discord renders it: it shows a table's pipes as they are, so
/// a table goes in a code block, its columns as written; it has headings
/// to `###`, so a deeper one is `###`.
#[must_use]
pub fn discord(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut fence: Option<String> = None;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(open) = &fence {
            if closes(open, line) {
                fence = None;
            }
            out.push(line.to_owned());
            i += 1;
            continue;
        }
        if let Some(open) = opens(line) {
            fence = Some(open);
            out.push(line.to_owned());
            i += 1;
            continue;
        }
        let table = lines[i..]
            .iter()
            .take_while(|line| line.trim_start().starts_with('|'))
            .count();
        if table >= 2 && is_rule(lines[i + 1]) {
            out.push("```".to_owned());
            out.extend(
                lines[i..i + table]
                    .iter()
                    .map(|line| line.trim().to_owned()),
            );
            out.push("```".to_owned());
            i += table;
            continue;
        }
        if is_hr(line) {
            out.push("-# ────────────────".to_owned());
            i += 1;
            continue;
        }
        out.push(shallow(line));
        i += 1;
    }
    out.join("\n")
}

/// A standalone Markdown horizontal rule (`---`, `***`, `___`), which
/// Discord doesn't render as a rule on its own.
fn is_hr(line: &str) -> bool {
    let trimmed = line.trim();
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    matches!(first, '-' | '*' | '_') && trimmed.len() >= 3 && trimmed.chars().all(|c| c == first)
}

/// A heading deeper than Discord's as its deepest.
fn shallow(line: &str) -> String {
    let hashes = line.chars().take_while(|&c| c == '#').count();
    match line[hashes..].strip_prefix(' ') {
        Some(rest) if (4..=6).contains(&hashes) => format!("### {rest}"),
        _ => line.to_owned(),
    }
}

/// A table's line under its head: `|---|:--:|`.
fn is_rule(line: &str) -> bool {
    let cells = line.trim().trim_matches('|');
    !cells.is_empty()
        && cells.split('|').all(|cell| {
            let cell = cell.trim().trim_start_matches(':').trim_end_matches(':');
            !cell.is_empty() && cell.chars().all(|c| c == '-')
        })
}

/// The fence `line` opens a code block with, if it does: its run of
/// backticks or tildes.
fn opens(line: &str) -> Option<String> {
    let line = line.trim_start();
    let mark = line.chars().next().filter(|&c| c == '`' || c == '~')?;
    let run: String = line.chars().take_while(|&c| c == mark).collect();
    (run.len() >= 3).then_some(run)
}

fn closes(open: &str, line: &str) -> bool {
    let line = line.trim();
    line.starts_with(open) && line.chars().all(|c| open.starts_with(c))
}

/// `text` as messages of at most [`LIMIT`] characters, cut where a line
/// ends, or within a line longer than a message. A code block that is cut
/// is closed at the cut and opened again, with its language, after it.
#[must_use]
pub fn parts(text: &str) -> Vec<String> {
    parts_within(text, LIMIT)
}

/// Like [`parts`], with a caller-chosen character limit (such as
/// [`CARD_LIMIT`] for a card's body).
#[must_use]
pub fn parts_within(text: &str, limit: usize) -> Vec<String> {
    if text.chars().count() <= limit {
        return vec![text.to_owned()];
    }
    let mut parts = Vec::new();
    let mut part = String::new();
    // The open code block's first line (used when reopening), and its fence.
    let mut fence: Option<(String, String)> = None;
    for line in text.split_inclusive('\n') {
        let bare = line.trim_end_matches('\n');
        let closes_fence = fence.as_ref().is_some_and(|(_, run)| closes(run, bare));
        let opens_fence = fence
            .is_none()
            .then(|| opens(bare))
            .flatten()
            .filter(|run| run.len() < limit / 4);
        // Reserve room for the closing fence (a newline plus the fence run)
        // when inside a code block or when this line opens one; a line that
        // closes the open block needs no extra closing fence.
        let closing = if closes_fence {
            0
        } else if let Some((_, run)) = &fence {
            run.len() + 1
        } else if let Some(run) = &opens_fence {
            run.len() + 1
        } else {
            0
        };
        let open_len = fence.as_ref().map_or(0, |(first, _)| len(first) + 1);
        let room = limit.saturating_sub(open_len + closing).max(1);
        for piece in pieces(line, room) {
            if !part.is_empty() && len(&part) + len(piece) + closing > limit {
                if let Some((_, run)) = &fence {
                    if !part.ends_with('\n') {
                        part.push('\n');
                    }
                    part.push_str(run);
                }
                parts.push(std::mem::take(&mut part).trim_end().to_owned());
                if let Some((first, _)) = &fence {
                    part.push_str(first);
                    part.push('\n');
                }
            }
            part.push_str(piece);
        }
        fence = if closes_fence {
            None
        } else if let Some(run) = opens_fence {
            let trimmed = bare.trim_start();
            let first = if len(trimmed) <= 100 {
                trimmed.to_owned()
            } else {
                run.clone()
            };
            Some((first, run))
        } else {
            fence
        };
    }
    if !part.trim().is_empty() {
        parts.push(part.trim_end().to_owned());
    }
    parts
}

fn len(text: &str) -> usize {
    text.chars().count()
}

/// `line` in pieces of at most `room` characters.
fn pieces(line: &str, room: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut rest = line;
    while len(rest) > room {
        let (cut, _) = rest.char_indices().nth(room).expect("longer than room");
        let (piece, after) = rest.split_at(cut);
        pieces.push(piece);
        rest = after;
    }
    pieces.push(rest);
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_go_in_code_blocks_and_deep_headings_up() {
        let text = "#### 对比\n| 名 | 价 |\n|:--|--:|\n| 苹果 | 3 |\n\n---\n\n```\n| 代码里 |\n|---|\n---\n```\n|只一行|";
        assert_eq!(
            discord(text),
            "### 对比\n```\n| 名 | 价 |\n|:--|--:|\n| 苹果 | 3 |\n```\n\n-# ────────────────\n\n```\n| 代码里 |\n|---|\n---\n```\n|只一行|"
        );
    }

    #[test]
    fn a_long_message_is_cut_at_lines_and_a_cut_code_block_reopens() {
        let prose = "字".repeat(1500);
        let code: String = (0..60)
            .map(|n| format!("let x{n} = {n}; // 注释注释注释\n"))
            .collect();
        let text = format!("{prose}\n```rust\n{code}```\n后记");
        let parts = parts(&text);
        assert!(parts.len() >= 2);
        for part in &parts {
            assert!(len(part) <= LIMIT, "{part}");
            let fences = part.lines().filter(|line| line.starts_with("```")).count();
            assert_eq!(fences % 2, 0, "{part}");
        }
        assert!(
            parts[1..]
                .iter()
                .any(|part| part.starts_with("```rust\nlet x"))
        );
        assert!(parts.last().unwrap().ends_with("```\n后记"));
        // Nothing lost but the fences added and the cut's line ends.
        let joined: String = parts.concat().replace("```rust\n", "").replace('\n', "");
        let expected = text.replace("```rust\n", "").replace('\n', "");
        assert_eq!(joined.replace("```", ""), expected.replace("```", ""));
    }

    #[test]
    fn a_line_longer_than_a_message_is_cut_within() {
        let line = "长".repeat(LIMIT * 2);
        let parts = parts(&line);
        assert_eq!(parts.concat(), line);
        assert!(parts.iter().all(|part| len(part) <= LIMIT));
    }

    #[test]
    fn a_code_block_opening_or_closing_near_the_limit_stays_within_it() {
        for pad in 1980..=LIMIT {
            let prose = "字".repeat(pad);
            let text = format!("{prose}\n```rust\nlet x = 1;\n```\n");
            let chunks = parts(&text);
            for chunk in &chunks {
                assert!(
                    len(chunk) <= LIMIT,
                    "pad={pad} produced {} chars",
                    len(chunk)
                );
                let fences = chunk.lines().filter(|line| line.starts_with("```")).count();
                assert_eq!(fences % 2, 0, "pad={pad}: {chunk}");
            }
        }
        // Closing fence right at the end of a full part shouldn't spawn an empty block.
        let code = "a".repeat(LIMIT - "```rust\n".len() - "\n```\n".len());
        let text = format!("```rust\n{code}\n```\n后记");
        let chunks = parts(&text);
        assert!(chunks.iter().all(|chunk| len(chunk) <= LIMIT));
        assert_eq!(chunks[0], format!("```rust\n{code}\n```"));
        assert_eq!(chunks[1], "后记");
    }
}

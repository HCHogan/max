//! What the model writes, cut into what is sent: messages and reactions.
//!
//! A blank line outside a fenced code block ends a message. Four tags are
//! read outside code: `<reply:42>` makes the message a reply to event 42,
//! `<react:42:👍>` reacts to it, `<media:…>` attaches a file by its SHA-256
//! prefix or local path, and `<silence>` says nothing. Mentions,
//! `<@12>` and `<@all>`, stay in the text, as the host reads them there;
//! anything else in angle brackets is text.
//!
//! The text comes as the model streams it, and a message is sent as soon
//! as the blank line after it comes: [`Splitter::push`] decides only on
//! whole lines, so however the text is cut into chunks, what comes out is
//! what [`split`] gives for the whole. The module depends on nothing and
//! is written in plain loops over bytes, so that Aeneas can translate it
//! for a proof; it cuts only at ASCII bytes, so every piece of valid UTF-8
//! it gives is valid UTF-8.

/// A message to send.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Message {
    pub text: Vec<u8>,
    pub reply_to: Option<i64>,
    /// The SHA-256 prefixes or local paths of the files to attach, in order.
    pub media: Vec<Vec<u8>>,
}

/// What a paragraph of the model's asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Out {
    Message(Message),
    React { target: i64, emoji: Vec<u8> },
}

/// The longest emoji a reaction takes, in bytes.
const EMOJI_BYTES: usize = 64;
/// The longest `<media:...>` target (a SHA-256 prefix or a file path), in bytes.
const MEDIA_BYTES: usize = 512;

/// Cuts a stream of text into what it says, a whole line at a time.
#[derive(Clone, Debug, Default)]
pub struct Splitter {
    /// The text not yet given out: the paragraph so far, then a partial line.
    buf: Vec<u8>,
    /// How many bytes of `buf` are whole lines already read.
    read: usize,
    /// The open fence's character and length; a length of 0 is no fence.
    fence_mark: u8,
    fence_len: usize,
    /// Whether the paragraph so far has anything but blank lines.
    content: bool,
}

impl Splitter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes the next chunk and gives what the paragraphs it ended say.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Out> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < chunk.len() {
            self.buf.push(chunk[i]);
            i += 1;
        }
        while let Some(end) = find_newline(&self.buf, self.read) {
            let start = self.read;
            self.read = end + 1;
            if self.fence_len > 0 {
                if let Some((mark, len, rest_blank)) = fence_line(&self.buf, start, end)
                    && mark == self.fence_mark
                    && len >= self.fence_len
                    && rest_blank
                {
                    self.fence_len = 0;
                }
                continue;
            }
            if let Some((mark, len, _)) = fence_line(&self.buf, start, end) {
                self.fence_mark = mark;
                self.fence_len = len;
                self.content = true;
                continue;
            }
            if !is_blank(&self.buf, start, end) {
                self.content = true;
                continue;
            }
            if self.content {
                paragraph(&self.buf, 0, start, &mut out);
            }
            self.buf = tail(&self.buf, end + 1);
            self.read = 0;
            self.content = false;
        }
        out
    }

    /// Gives what the rest says, at the end of the text.
    pub fn finish(&mut self) -> Vec<Out> {
        let mut out = Vec::new();
        paragraph(&self.buf, 0, self.buf.len(), &mut out);
        *self = Self::default();
        out
    }
}

/// What a whole text says.
#[must_use]
pub fn split(text: &[u8]) -> Vec<Out> {
    let mut splitter = Splitter::new();
    let mut out = splitter.push(text);
    let mut rest = splitter.finish();
    out.append(&mut rest);
    out
}

/// Whether a text says anything: sends a message or a reaction.
#[must_use]
pub fn speaks(text: &[u8]) -> bool {
    !split(text).is_empty()
}

fn find_newline(buf: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i < buf.len() {
        if buf[i] == b'\n' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn tail(buf: &[u8], from: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = from;
    while i < buf.len() {
        out.push(buf[i]);
        i += 1;
    }
    out
}

fn is_space(byte: u8) -> bool {
    byte == b' ' || byte == b'\t' || byte == b'\r' || byte == b'\n'
}

fn is_blank(buf: &[u8], start: usize, end: usize) -> bool {
    let mut i = start;
    while i < end {
        if !is_space(buf[i]) {
            return false;
        }
        i += 1;
    }
    true
}

/// The fence a line `buf[start..end]` is, if it is one: its character,
/// its length, and whether the rest of the line is blank.
fn fence_line(buf: &[u8], start: usize, end: usize) -> Option<(u8, usize, bool)> {
    let mut i = start;
    while i < end && i < start + 3 && buf[i] == b' ' {
        i += 1;
    }
    if i >= end || (buf[i] != b'`' && buf[i] != b'~') {
        return None;
    }
    let mark = buf[i];
    let mut len = 0;
    while i < end && buf[i] == mark {
        len += 1;
        i += 1;
    }
    if len < 3 {
        return None;
    }
    let rest_blank = is_blank(buf, i, end);
    if mark == b'`' {
        let mut j = i;
        while j < end {
            if buf[j] == b'`' {
                return None;
            }
            j += 1;
        }
    }
    Some((mark, len, rest_blank))
}

/// Reads the paragraph `buf[start..end]` and adds what it says to `out`:
/// its message, if anything is left of it once the tags are taken out,
/// and then its reactions.
fn paragraph(buf: &[u8], start: usize, end: usize, out: &mut Vec<Out>) {
    let mut message = Message::default();
    let mut reacts = Vec::new();
    let mut fence_mark = 0;
    let mut fence_len = 0;
    let mut i = start;
    while i < end {
        if i == start || buf[i - 1] == b'\n' {
            let line_end = match find_newline(buf, i) {
                Some(at) if at < end => at,
                _ => end,
            };
            let fence = fence_line(buf, i, line_end);
            let in_code = if fence_len > 0 {
                if let Some((mark, len, rest_blank)) = fence
                    && mark == fence_mark
                    && len >= fence_len
                    && rest_blank
                {
                    fence_len = 0;
                }
                true
            } else if let Some((mark, len, _)) = fence {
                fence_mark = mark;
                fence_len = len;
                true
            } else {
                false
            };
            if in_code {
                copy(buf, i, line_end, &mut message.text);
                if line_end < end {
                    message.text.push(b'\n');
                }
                i = line_end + 1;
                continue;
            }
        }
        let byte = buf[i];
        if byte == b'`' {
            i = code_span(buf, i, end, &mut message.text);
            continue;
        }
        if byte == b'<'
            && let Some(next) = tag(buf, i, end, &mut message, &mut reacts)
        {
            i = next;
            continue;
        }
        message.text.push(byte);
        i += 1;
    }
    message.text = trimmed(&message.text);
    if !message.text.is_empty() || !message.media.is_empty() {
        out.push(Out::Message(message));
    }
    out.append(&mut reacts);
}

fn copy(buf: &[u8], start: usize, end: usize, to: &mut Vec<u8>) {
    let mut i = start;
    while i < end {
        to.push(buf[i]);
        i += 1;
    }
}

/// Copies the code span at `buf[at]`, a run of backticks and what is up to
/// a run as long, and returns where it ends; a run that nothing closes is
/// copied alone.
fn code_span(buf: &[u8], at: usize, end: usize, to: &mut Vec<u8>) -> usize {
    let run = run_length(buf, at, end, b'`');
    let mut i = at + run;
    while i < end {
        if buf[i] == b'`' {
            let close = run_length(buf, i, end, b'`');
            if close == run {
                copy(buf, at, i + close, to);
                return i + close;
            }
            i += close;
        } else {
            i += 1;
        }
    }
    copy(buf, at, at + run, to);
    at + run
}

fn run_length(buf: &[u8], at: usize, end: usize, byte: u8) -> usize {
    let mut i = at;
    while i < end && buf[i] == byte {
        i += 1;
    }
    i - at
}

/// Reads the tag at `buf[at]`, a `<`, into `message` or `reacts`, and
/// returns where it ends; `None` if it is no tag and stays text.
fn tag(
    buf: &[u8],
    at: usize,
    end: usize,
    message: &mut Message,
    reacts: &mut Vec<Out>,
) -> Option<usize> {
    if let Some(i) = word(buf, at, end, b"<silence>") {
        return Some(i);
    }
    if let Some(i) = word(buf, at, end, b"<reply:") {
        let (target, i) = number(buf, i, end)?;
        let i = word(buf, i, end, b">")?;
        message.reply_to = Some(target);
        return Some(i);
    }
    if let Some(i) = word(buf, at, end, b"<react:") {
        let (target, i) = number(buf, i, end)?;
        let i = word(buf, i, end, b":")?;
        let mut j = i;
        while j < end && j < i + EMOJI_BYTES && buf[j] != b'>' && buf[j] != b'\n' {
            j += 1;
        }
        if j == i || j >= end || buf[j] != b'>' {
            return None;
        }
        let mut emoji = Vec::new();
        copy(buf, i, j, &mut emoji);
        reacts.push(Out::React { target, emoji });
        return Some(j + 1);
    }
    if let Some(i) = word(buf, at, end, b"<media:") {
        let mut j = i;
        while j < end
            && j < i + MEDIA_BYTES
            && buf[j] != b'>'
            && buf[j] != b'<'
            && buf[j] != b'\n'
            && buf[j] != b'\r'
        {
            j += 1;
        }
        let mut start = i;
        let mut finish = j;
        while start < finish && is_space(buf[start]) {
            start += 1;
        }
        while finish > start && is_space(buf[finish - 1]) {
            finish -= 1;
        }
        if start == finish {
            return None;
        }
        let close = word(buf, j, end, b">")?;
        let mut target = Vec::new();
        copy(buf, start, finish, &mut target);
        message.media.push(target);
        return Some(close);
    }
    None
}

/// Where `word` ends if `buf[at..end]` begins with it.
fn word(buf: &[u8], at: usize, end: usize, word: &[u8]) -> Option<usize> {
    if end < at || end - at < word.len() {
        return None;
    }
    let mut k = 0;
    while k < word.len() {
        if buf[at + k] != word[k] {
            return None;
        }
        k += 1;
    }
    Some(at + word.len())
}

/// The decimal number at `buf[at..end]`, at most 18 digits, and where it
/// ends.
fn number(buf: &[u8], at: usize, end: usize) -> Option<(i64, usize)> {
    let mut value: i64 = 0;
    let mut i = at;
    while i < end && i < at + 18 && buf[i].is_ascii_digit() {
        value = value * 10 + i64::from(buf[i] - b'0');
        i += 1;
    }
    if i == at { None } else { Some((value, i)) }
}

fn trimmed(text: &[u8]) -> Vec<u8> {
    let mut start = 0;
    let mut end = text.len();
    while start < end && is_space(text[start]) {
        start += 1;
    }
    while end > start && is_space(text[end - 1]) {
        end -= 1;
    }
    let mut out = Vec::new();
    copy(text, start, end, &mut out);
    out
}

#[cfg(test)]
mod tests;

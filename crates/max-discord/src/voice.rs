//! Duration and waveform extraction for Discord voice messages from raw Ogg
//! Opus containers without decoding audio.
//!
//! Approximates the waveform from variable-bitrate Opus packet sizes: louder
//! or denser speech produces larger packets while silence produces smaller
//! ones. See `docs/design/platforms.md`.

/// Opus granule positions are always measured in 48 kHz samples regardless of input rate.
const RATE: f64 = 48_000.0;
/// Maximum number of waveform bars accepted by Discord.
const BARS: usize = 256;

/// Metadata required by Discord to render an attachment as a voice message.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Voice {
    pub seconds: f64,
    /// Base64-encoded bar heights (one byte per bar, `0..=255`).
    pub waveform: String,
}

/// Extracts [`Voice`] metadata from an Ogg Opus byte slice, returning `None`
/// if `ogg` is malformed, not Opus, or contains no audio packets.
#[must_use]
pub(crate) fn voice(ogg: &[u8]) -> Option<Voice> {
    let mut packets: Vec<usize> = Vec::new();
    let mut packet = 0;
    let mut granule: i64 = 0;
    let mut at = 0;
    while at < ogg.len() {
        let page = ogg.get(at..)?;
        if page.get(..4)? != b"OggS" {
            return None;
        }
        granule = i64::from_le_bytes(page.get(6..14)?.try_into().ok()?).max(granule);
        let segments = usize::from(*page.get(26)?);
        let lacing = page.get(27..27 + segments)?;
        let mut body = 27 + segments;
        for &size in lacing {
            packet += usize::from(size);
            body += usize::from(size);
            if size < 255 {
                packets.push(packet);
                packet = 0;
            }
        }
        page.get(..body)?;
        at += body;
    }
    let mut packets = packets.into_iter();
    // Skip the two Opus header packets: `OpusHead` (bytes 10..12 hold pre-skip
    // samples) followed by `OpusTags`.
    let head_len = packets.next()?;
    let first = 27 + usize::from(*ogg.get(26)?);
    let head = ogg.get(first..first + head_len.min(19))?;
    if head.get(..8)? != b"OpusHead" {
        return None;
    }
    let skip = i64::from(u16::from_le_bytes(head.get(10..12)?.try_into().ok()?));
    packets.next()?;
    let audio: Vec<usize> = packets.collect();
    if audio.is_empty() {
        return None;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "exact below 2^53 samples, which are thousands of years"
    )]
    let seconds = (granule - skip).max(0) as f64 / RATE;
    Some(Voice {
        seconds,
        waveform: base64(&bars(&audio)),
    })
}

/// Downsamples packet `sizes` into at most [`BARS`] buckets by mean size and
/// normalizes them to `0..=255`.
fn bars(sizes: &[usize]) -> Vec<u8> {
    let count = sizes.len().min(BARS);
    let means: Vec<usize> = (0..count)
        .map(|bar| {
            let share = &sizes[bar * sizes.len() / count..(bar + 1) * sizes.len() / count];
            share.iter().sum::<usize>() / share.len().max(1)
        })
        .collect();
    let (low, high) = (
        means.iter().copied().min().unwrap_or(0),
        means.iter().copied().max().unwrap_or(0),
    );
    means
        .into_iter()
        .map(|mean| {
            let scaled = (mean - low) * 255 / (high - low).max(1);
            u8::try_from(scaled).unwrap_or(u8::MAX)
        })
        .collect()
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let word = chunk.iter().enumerate().fold(0u32, |word, (i, &byte)| {
            word | u32::from(byte) << (16 - 8 * i)
        });
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[(word >> (18 - 6 * i)) as usize & 63]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a minimal synthetic Ogg page containing `packets` at `granule`.
    fn page(granule: i64, packets: &[Vec<u8>]) -> Vec<u8> {
        let mut lacing = Vec::new();
        for packet in packets {
            lacing.extend(std::iter::repeat_n(255, packet.len() / 255));
            lacing.push(u8::try_from(packet.len() % 255).unwrap());
        }
        let mut page = b"OggS\0\0".to_vec();
        page.extend(granule.to_le_bytes());
        page.extend([0; 12]);
        page.push(u8::try_from(lacing.len()).unwrap());
        page.extend(lacing);
        for packet in packets {
            page.extend(packet);
        }
        page
    }

    fn head(skip: u16) -> Vec<u8> {
        let mut head = b"OpusHead\x01\x01".to_vec();
        head.extend(skip.to_le_bytes());
        head.extend([0x80, 0xbb, 0, 0, 0, 0, 0]);
        head
    }

    #[test]
    fn length_and_bars_come_from_the_pages() {
        let quiet = vec![0; 10];
        let loud = vec![0; 300];
        let mut ogg = page(0, &[head(312)]);
        ogg.extend(page(0, &[b"OpusTags".to_vec()]));
        ogg.extend(page(48_000, &[quiet.clone(), loud.clone()]));
        ogg.extend(page(96_312, &[loud, quiet]));
        let voice = voice(&ogg).unwrap();
        assert!((voice.seconds - 2.0).abs() < 1e-9, "{}", voice.seconds);
        assert_eq!(voice.waveform, base64(&[0, 255, 255, 0]));
    }

    #[test]
    fn not_opus_is_not_a_voice_message() {
        assert_eq!(voice(b"ID3\x04 not ogg"), None);
        let mut vorbis = page(0, &[b"\x01vorbis".to_vec()]);
        vorbis.extend(page(0, &[b"tags".to_vec()]));
        vorbis.extend(page(100, &[vec![0; 20]]));
        assert_eq!(voice(&vorbis), None);
    }

    #[test]
    fn base64_pads() {
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"M"), "TQ==");
    }
}

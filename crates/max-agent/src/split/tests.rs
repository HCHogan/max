use super::*;

fn message(text: &str) -> Out {
    Out::Message(Message {
        text: text.into(),
        ..Message::default()
    })
}

fn all(text: &str) -> Vec<Out> {
    split(text.as_bytes())
}

#[test]
fn blank_lines_cut_messages() {
    assert_eq!(
        all("第一条\n第二行\n\n  \n第二条\n\n\n"),
        [message("第一条\n第二行"), message("第二条")]
    );
    assert_eq!(all(""), []);
    assert_eq!(all("\n\n  \n"), []);
    assert_eq!(all("  只有一条  "), [message("只有一条")]);
}

#[test]
fn fences_keep_their_blank_lines() {
    let text = "看：\n```rust\nfn a() {}\n\nfn b() {}\n```\n\n完";
    assert_eq!(
        all(text),
        [
            message("看：\n```rust\nfn a() {}\n\nfn b() {}\n```"),
            message("完")
        ]
    );
    // A longer fence is closed only by one as long, with nothing after it.
    let text = "````\n```\n\n``` x\n````\n\nb";
    assert_eq!(
        all(text),
        [message("````\n```\n\n``` x\n````"), message("b")]
    );
    // One that never closes holds the rest.
    assert_eq!(all("~~~\na\n\nb"), [message("~~~\na\n\nb")]);
    // Not a fence: two backticks, or a backtick in the info string.
    assert_eq!(all("``\n\nb"), [message("``"), message("b")]);
}

#[test]
fn tags() {
    assert_eq!(
        all("<reply:42> 好的 <@12> <@all>"),
        [Out::Message(Message {
            text: "好的 <@12> <@all>".into(),
            reply_to: Some(42),
            media: Vec::new(),
        })]
    );
    assert_eq!(
        all("<react:42:👍>\n\n图来了<media:a1b2c3d4e5f6>\n\n<media:/work/chart.png>"),
        [
            Out::React {
                target: 42,
                emoji: "👍".into()
            },
            Out::Message(Message {
                text: "图来了".into(),
                reply_to: None,
                media: vec![b"a1b2c3d4e5f6".to_vec()],
            }),
            Out::Message(Message {
                text: Vec::new(),
                reply_to: None,
                media: vec![b"/work/chart.png".to_vec()],
            }),
        ]
    );
    // The message comes before the paragraph's reactions.
    assert_eq!(
        all("<react:7:🎉>恭喜"),
        [
            message("恭喜"),
            Out::React {
                target: 7,
                emoji: "🎉".into()
            }
        ]
    );
    assert_eq!(all("<silence>"), []);
    assert_eq!(all("<reply:3>"), []);
    assert_eq!(all("<silence>\n\n真要说"), [message("真要说")]);
}

#[test]
fn what_is_not_a_tag_is_text() {
    for text in [
        "a<b 且 c>d",
        "<div>html</div>",
        "<reply:>",
        "<reply:x>",
        "<reply:12",
        "<react:12:>",
        "<react:12>",
        "<media:>",
        "<media:   >",
        "<media:/work/a.png",
        "<@12>",
    ] {
        assert_eq!(all(text), [message(text)], "{text}");
    }
    let long = format!("<react:1:{}>", "x".repeat(EMOJI_BYTES + 1));
    assert_eq!(all(&long), [message(&long)]);
    let long = format!("<media:{}>", "a".repeat(MEDIA_BYTES + 1));
    assert_eq!(all(&long), [message(&long)]);
}

#[test]
fn code_keeps_its_tags() {
    assert_eq!(
        all("`<reply:1>` 和 ``<media:ab>``"),
        [message("`<reply:1>` 和 ``<media:ab>``")]
    );
    assert_eq!(
        all("```\n<react:1:👍>\n```"),
        [message("```\n<react:1:👍>\n```")]
    );
    // A backtick nothing closes is text, and what follows it is read.
    assert_eq!(
        all("`a <reply:5>b"),
        [Out::Message(Message {
            text: "`a b".into(),
            reply_to: Some(5),
            media: Vec::new(),
        })]
    );
}

/// However the text is cut into chunks, even inside a character, what
/// comes out is what the whole text says.
#[test]
fn streaming_is_splitting() {
    let texts = [
        "第一条\n\n<reply:42>第二条 <@12>\n```\nx\n\ny\n```\n\n<react:9:👍>\n\n尾巴",
        "\n\n```\n\n\n",
        "a\n \nb\n\t\nc<media:abc>\n\n",
        "`<reply:1>`\n\n<silence>",
    ];
    for text in texts {
        let whole = split(text.as_bytes());
        let bytes = text.as_bytes();
        for size in 1..=bytes.len() {
            let mut splitter = Splitter::new();
            let mut out = Vec::new();
            for chunk in bytes.chunks(size) {
                out.extend(splitter.push(chunk));
            }
            out.extend(splitter.finish());
            assert_eq!(out, whole, "{text:?} in chunks of {size}");
        }
    }
}

/// A paragraph goes out as soon as the blank line after it comes.
#[test]
fn a_message_goes_at_its_blank_line() {
    let mut splitter = Splitter::new();
    assert_eq!(splitter.push("一\n".as_bytes()), []);
    assert_eq!(splitter.push(b"\n"), [message("一")]);
    assert_eq!(splitter.push("二".as_bytes()), []);
    assert_eq!(splitter.finish(), [message("二")]);
    assert!(speaks("<react:1:👍>".as_bytes()));
    assert!(!speaks(b" <silence> \n\n"));
}

use super::*;

fn yes() -> Option<Verdict> {
    Some(Verdict {
        trigger: true,
        reason: "在问大家".into(),
    })
}

/// One batch at a time: what comes meanwhile is the next batch, and a
/// verdict wakes Max with the batch it was on.
#[test]
fn batches() {
    let mut intent = Intent::new();
    let now = Instant::now();
    assert_eq!(
        intent.observe(1),
        Some(Decision::Classify {
            id: 0,
            batch: vec![1]
        })
    );
    assert_eq!(intent.observe(2), None);
    assert_eq!(intent.observe(3), None);
    assert_eq!(
        intent.verdict(0, yes(), now),
        [
            Decision::Wake {
                ids: vec![1],
                note: "在问大家".into()
            },
            Decision::Classify {
                id: 1,
                batch: vec![2, 3]
            }
        ]
    );
    // A stale verdict, and a failed one.
    assert_eq!(intent.verdict(0, yes(), now), []);
    assert_eq!(intent.verdict(1, None, now), []);
    // A batch is at most the newest BATCH.
    let Some(Decision::Classify { batch, .. }) = intent.observe(100) else {
        panic!("expected a batch");
    };
    assert_eq!(batch, [100]);
    for id in 101..200 {
        intent.observe(id);
    }
    let decisions = intent.verdict(2, None, now);
    let [Decision::Classify { batch, .. }] = &decisions[..] else {
        panic!("expected a batch, got {decisions:?}");
    };
    assert_eq!(batch.len(), BATCH);
    assert_eq!(batch.last(), Some(&199));
}

/// Wakes are capped by the hour; `forget` drops the batch in flight.
#[test]
fn the_cap() {
    let mut intent = Intent::new();
    let start = Instant::now();
    for n in 0..=WAKES_PER_HOUR {
        let id = u64::try_from(n).unwrap();
        intent.observe(i64::try_from(n).unwrap());
        let woke = intent.verdict(id, yes(), start);
        assert_eq!(woke.len(), usize::from(n < WAKES_PER_HOUR), "{n}");
    }
    intent.observe(1000);
    let later = start + HOUR;
    let next = u64::try_from(WAKES_PER_HOUR).unwrap() + 1;
    assert_eq!(intent.verdict(next, yes(), later).len(), 1);
    intent.observe(1001);
    intent.forget();
    assert_eq!(intent.verdict(next + 1, yes(), later), []);
}

#[test]
fn parsing() {
    let fenced = "```json\n{\"trigger\": true, \"reason\": \" 在追问 \"}\n```";
    assert_eq!(
        parse(fenced),
        Some(Verdict {
            trigger: true,
            reason: "在追问".into(),
        })
    );
    let long = format!(r#"{{"trigger": true, "reason": "{}"}}"#, "长".repeat(100));
    assert_eq!(parse(&long).unwrap().reason.chars().count(), NOTE_CHARS);
    assert_eq!(parse("不接"), None);
    assert_eq!(parse(r#"{"reason": "在问"}"#), None);
    assert_eq!(parse("} {"), None);
    assert_eq!(user("", "a\n"), "[上下文]\n（无）\n\n[新消息]\na");
}

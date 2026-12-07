use std::time::Duration;

use super::*;

struct Clock(Instant);

impl Clock {
    fn at(&self, secs: u64) -> Instant {
        self.0 + Duration::from_secs(secs)
    }
}

fn entry(id: i64, kind: EntryKind) -> Entry {
    Entry {
        id: MessageId::new(id),
        kind,
    }
}

fn chat(id: i64) -> Entry {
    entry(id, EntryKind::Chatter)
}

fn direct(ids: &[i64]) -> Decision {
    Decision::Wake {
        ids: ids.iter().copied().map(MessageId::new).collect(),
        reason: Reason::Direct,
    }
}

fn verdict(trigger: bool) -> Option<Verdict> {
    Some(Verdict {
        trigger,
        reason: "在问 Max".into(),
    })
}

/// Feeds a chatter entry and returns the resulting classifier [`BatchId`].
fn classified(intent: &mut Intent, id: i64) -> BatchId {
    match intent.observe(&chat(id))[..] {
        [Decision::Classify { id, .. }] => id,
        ref other => panic!("{other:?}"),
    }
}

#[test]
fn a_direct_trigger_wakes_at_once() {
    let mut intent = Intent::new();
    let e = entry(1, EntryKind::Direct);
    assert_eq!(intent.observe(&e), [direct(&[1])]);
    // Commands do not wake the core; the actor handles them directly.
    assert!(intent.observe(&entry(2, EntryKind::Command)).is_empty());
}

#[test]
fn judged_wakes_are_capped() {
    let clock = Clock(Instant::now());
    let mut intent = Intent::new();
    let mut woken = 0;
    // Exceed the hourly cap by two, spaced a minute apart (all within one hour).
    let tries = i64::try_from(JUDGED_WAKES_PER_HOUR).unwrap() + 2;
    for i in 0..tries {
        let at = clock.at(i.unsigned_abs() * 60);
        let batch = classified(&mut intent, i);
        woken += intent.verdict(batch, verdict(true), at).len();
    }
    assert_eq!(woken, JUDGED_WAKES_PER_HOUR);
    // Once the oldest wake ages past an hour, another wake is allowed.
    let batch = classified(&mut intent, tries);
    let decisions = intent.verdict(batch, verdict(true), clock.at(3600));
    assert_eq!(decisions.len(), 1);
}

#[test]
fn proactive_off_leaves_only_direct_triggers() {
    let clock = Clock(Instant::now());
    let mut intent = Intent::new();
    let batch = classified(&mut intent, 1);
    intent.observe(&chat(2));
    intent.set_proactive(false);
    // Neither the in-flight verdict nor queued chatter should trigger a wake.
    let decisions = intent.verdict(batch, verdict(true), clock.at(20));
    assert!(decisions.is_empty());
    assert!(intent.observe(&chat(3)).is_empty());
    let e = entry(4, EntryKind::Direct);
    assert_eq!(intent.observe(&e), [direct(&[4])]);
}

/// Verifies that a late verdict for a batch dropped by `/stop` is ignored and
/// does not apply to a subsequent batch started after `/start`.
#[test]
fn a_verdict_for_a_dropped_batch_is_not_the_next_one_s() {
    let clock = Clock(Instant::now());
    let mut intent = Intent::new();
    let first = classified(&mut intent, 1);
    // Simulate `/stop`, then `/start`, followed by new chatter.
    intent.forget();
    let second = classified(&mut intent, 2);
    assert_ne!(first, second);
    // Late verdict for the dropped first batch is ignored.
    let stale = Some(Verdict {
        trigger: true,
        reason: "在说第一批".into(),
    });
    assert!(intent.verdict(first, stale, clock.at(1)).is_empty());
    // The second batch still receives its own verdict and consumes one wake slot.
    let decisions = intent.verdict(second, verdict(true), clock.at(2));
    let judged = Decision::Wake {
        ids: vec![MessageId::new(2)],
        reason: Reason::Judged {
            note: "在问 Max".into(),
        },
    };
    assert_eq!(decisions, [judged]);
    assert_eq!(intent.judged.len(), 1);
}

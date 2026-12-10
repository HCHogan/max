use std::time::Duration;

use super::*;

struct Clock(Instant);

impl Clock {
    fn at(&self, secs: u64) -> Instant {
        self.0 + Duration::from_secs(secs)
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
    match intent.observe(MessageId::new(id)) {
        Some(Decision::Classify { id, .. }) => id,
        other => panic!("{other:?}"),
    }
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
fn proactive_off_asks_and_wakes_no_more() {
    let clock = Clock(Instant::now());
    let mut intent = Intent::new();
    let batch = classified(&mut intent, 1);
    assert_eq!(intent.observe(MessageId::new(2)), None);
    intent.set_proactive(false);
    // Neither the in-flight verdict nor queued chatter should trigger a wake.
    let decisions = intent.verdict(batch, verdict(true), clock.at(20));
    assert!(decisions.is_empty());
    assert_eq!(intent.observe(MessageId::new(3)), None);
    // Turned on again, the next row is asked about by itself.
    intent.set_proactive(true);
    assert!(matches!(
        intent.observe(MessageId::new(4)),
        Some(Decision::Classify { ref batch, .. }) if batch[..] == [MessageId::new(4)]
    ));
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
        note: "在问 Max".into(),
    };
    assert_eq!(decisions, [judged]);
    assert_eq!(intent.judged.len(), 1);
}

//! Single-use in-memory verification codes shared between conversations (used
//! by `/bind` and `/link`). Codes do not survive restarts.

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const VALID: Duration = Duration::from_secs(600);

/// Active one-time codes and their associated payloads.
pub struct Codes<T> {
    codes: Mutex<HashMap<String, Issued<T>>>,
}

/// Logs only the active code count to avoid leaking secret codes.
impl<T> fmt::Debug for Codes<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let out = self.codes.lock().map_or(0, |codes| codes.len());
        f.debug_struct("Codes").field("out", &out).finish()
    }
}

/// Payload and issuance timestamp for an active code.
struct Issued<T> {
    what: T,
    at: Instant,
}

impl<T> Issued<T> {
    fn valid(&self, now: Instant) -> bool {
        now < self.at + VALID
    }
}

impl<T> Default for Codes<T> {
    fn default() -> Self {
        Self {
            codes: Mutex::default(),
        }
    }
}

impl<T: Clone> Codes<T> {
    /// Issues a random 10-digit code valid for 10 minutes.
    ///
    /// Redeeming a `/bind` code grants ownership in the target group without
    /// failed-attempt rate limiting; 10 digits limit 1 guess/sec over 10
    /// minutes to a 6e-8 probability of guessing.
    pub fn issue(&self, what: T, now: Instant) -> String {
        let mut codes = self
            .codes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        codes.retain(|_, issued| issued.valid(now));
        loop {
            // Use the OS-seeded CSPRNG (same generator as VM keys) since codes
            // grant cross-conversation access.
            let code = format!("{:010}", rand::random_range(0..10_000_000_000_u64));
            if !codes.contains_key(&code) {
                codes.insert(code.clone(), Issued { what, at: now });
                return code;
            }
        }
    }

    /// Consumes and returns the payload for `code` if it exists and has not expired.
    pub fn redeem(&self, code: &str, now: Instant) -> Option<T> {
        let mut codes = self
            .codes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let issued = codes.remove(code.trim())?;
        issued.valid(now).then_some(issued.what)
    }

    /// Returns a clone of the payload for `code` without consuming it, if valid.
    pub fn peek(&self, code: &str, now: Instant) -> Option<T> {
        let codes = self
            .codes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let issued = codes.get(code.trim())?;
        issued.valid(now).then(|| issued.what.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_works_once_and_not_for_long() {
        let codes = Codes::default();
        let now = Instant::now();
        let code = codes.issue(3, now);
        assert_eq!(code.len(), 10);
        assert!(code.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(codes.redeem("0000000000x", now), None);
        // Peeking does not consume the code.
        assert_eq!(codes.peek(&code, now), Some(3));
        assert_eq!(codes.redeem(&format!(" {code}\n"), now), Some(3));
        assert_eq!(codes.peek(&code, now), None);
        assert_eq!(codes.redeem(&code, now), None);

        let code = codes.issue(3, now);
        assert_eq!(codes.peek(&code, now + VALID), None);
        assert_eq!(codes.redeem(&code, now + VALID), None);
        let many: std::collections::HashSet<_> = (0..50).map(|_| codes.issue(3, now)).collect();
        assert_eq!(many.len(), 50);
    }
}

//! Inbound dedupe: a sender's transport retry (same idempotency key, same
//! text) is acknowledged as a duplicate instead of running twice, and the
//! same key with other text is a conflict.
//!
//! The window is bounded in time and size, and a full window evicts its
//! oldest entry rather than refusing: the map used to keep every key for the
//! life of the process, and after 10,000 messages the holder refused every
//! new one (`resource_limit`) until it was restarted. Retries come within
//! seconds; a key older than [`SEEN_TTL`] is no longer a retry, and Eve's own
//! idempotency key still drops a repeated turn it already ran.

use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

/// How long a message key counts as seen.
pub const SEEN_TTL: Duration = Duration::from_secs(10 * 60);
/// Most keys held at once; past it the oldest is evicted.
pub const MAX_SEEN_MESSAGES: usize = 10_000;

/// (sender peer id, idempotency key).
pub type SeenKey = (String, String);

#[derive(Debug, PartialEq, Eq)]
pub enum Seen {
    /// Not seen within the window: admitted and remembered.
    New,
    /// The same key and text again: a retry.
    Duplicate,
    /// The same key with other text.
    Conflict,
}

#[derive(Default)]
pub struct SeenMessages {
    /// Key → (wire text, when it was first seen).
    entries: HashMap<SeenKey, (String, Instant)>,
    /// Keys in arrival order: expiry and eviction take from the front.
    order: VecDeque<(SeenKey, Instant)>,
    /// Keys evicted while still inside the window, since the last report.
    evicted: usize,
}

impl SeenMessages {
    /// Checks `key` and remembers it when new.
    pub fn admit(&mut self, key: SeenKey, text: &str, now: Instant) -> Seen {
        self.expire(now);
        if let Some((existing, _)) = self.entries.get(&key) {
            return if existing == text {
                Seen::Duplicate
            } else {
                Seen::Conflict
            };
        }
        while self.entries.len() >= MAX_SEEN_MESSAGES {
            let Some((old, at)) = self.order.pop_front() else { break };
            // Only the entry this order slot belongs to (not a re-admitted
            // key with a newer slot).
            if self.entries.get(&old).is_some_and(|(_, seen_at)| *seen_at == at) {
                self.entries.remove(&old);
                self.evicted += 1;
            }
        }
        if self.evicted > 0 && self.evicted.is_power_of_two() {
            tracing::warn!(
                target: "idfon.holder",
                evicted = self.evicted,
                window_s = SEEN_TTL.as_secs(),
                "dedupe window full; evicted the oldest keys to keep admitting messages"
            );
        }
        self.order.push_back((key.clone(), now));
        self.entries.insert(key, (text.to_owned(), now));
        Seen::New
    }

    /// `key`'s message was not taken after all: its next copy is new.
    pub fn forget(&mut self, key: &SeenKey) {
        self.entries.remove(key);
    }

    fn expire(&mut self, now: Instant) {
        while let Some((key, at)) = self.order.front() {
            if now.saturating_duration_since(*at) < SEEN_TTL {
                break;
            }
            if self.entries.get(key).is_some_and(|(_, seen_at)| seen_at == at) {
                self.entries.remove(key);
            }
            self.order.pop_front();
        }
        if self.entries.is_empty() {
            self.evicted = 0;
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: usize) -> SeenKey {
        ("peer".into(), format!("key-{n}"))
    }

    #[test]
    fn a_retry_is_a_duplicate_and_other_text_a_conflict() {
        let mut seen = SeenMessages::default();
        let now = Instant::now();
        assert_eq!(seen.admit(key(1), "hello", now), Seen::New);
        assert_eq!(seen.admit(key(1), "hello", now), Seen::Duplicate);
        assert_eq!(seen.admit(key(1), "other", now), Seen::Conflict);
        // Keys are per sender.
        assert_eq!(seen.admit(("other-peer".into(), "key-1".into()), "x", now), Seen::New);
    }

    #[test]
    fn a_message_that_was_not_taken_can_come_again() {
        let mut seen = SeenMessages::default();
        let now = Instant::now();
        assert_eq!(seen.admit(key(1), "hello", now), Seen::New);
        // The turn could not be saved (a full disk): its sender tries again.
        seen.forget(&key(1));
        let later = now + Duration::from_secs(1);
        assert_eq!(seen.admit(key(1), "hello", later), Seen::New);
        assert_eq!(seen.admit(key(1), "hello", later), Seen::Duplicate);
        // The first copy's slot ends without taking the second one's with it.
        assert_eq!(seen.admit(key(1), "hello", now + SEEN_TTL), Seen::Duplicate);
    }

    #[test]
    fn a_full_window_evicts_the_oldest_instead_of_refusing() {
        let mut seen = SeenMessages::default();
        let now = Instant::now();
        for n in 0..MAX_SEEN_MESSAGES {
            assert_eq!(seen.admit(key(n), "t", now), Seen::New);
        }
        // The holder used to refuse every message from here on.
        for n in MAX_SEEN_MESSAGES..MAX_SEEN_MESSAGES + 100 {
            assert_eq!(seen.admit(key(n), "t", now), Seen::New);
        }
        assert_eq!(seen.len(), MAX_SEEN_MESSAGES);
        // The newest are still deduped; the oldest are gone.
        assert_eq!(seen.admit(key(MAX_SEEN_MESSAGES + 99), "t", now), Seen::Duplicate);
        assert_eq!(seen.admit(key(0), "t", now), Seen::New);
    }

    #[test]
    fn a_key_expires_after_the_window() {
        let mut seen = SeenMessages::default();
        let start = Instant::now();
        assert_eq!(seen.admit(key(1), "hello", start), Seen::New);
        let inside = start + SEEN_TTL - Duration::from_secs(1);
        assert_eq!(seen.admit(key(1), "hello", inside), Seen::Duplicate);
        let after = start + SEEN_TTL;
        assert_eq!(seen.admit(key(1), "changed", after), Seen::New);
        assert_eq!(seen.len(), 1);
    }
}

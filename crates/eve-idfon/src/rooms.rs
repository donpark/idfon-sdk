//! Room membership for the voice 1:1 gate (P2, epic #17).
//!
//! Voice is **1:1 only**. `conversation` alone cannot decide this: a threaded
//! 1:1 also sets it (`docs/chatrooms.md`), so the holder decides by
//! **membership** — a conversation with two or more distinct external senders
//! is a room. The holder sees every inbound envelope before Eve, so it can
//! track this without the channel.
//!
//! ponytail: membership is distinct *senders seen*, not the daemon's full
//! member list (unavailable here); a room whose second member has never posted
//! is treated as a thread. Tighten if a room-member signal reaches the holder.
//! A sender counts for [`MEMBER_IDLE`] after their last message (the reply
//! targets' window, `journal::MAX_TARGET_AGE`): one who left, or went quiet,
//! stops counting, and a conversation with nobody left is dropped.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

/// How long a sender counts as a member after their last message.
pub const MEMBER_IDLE: Duration = crate::journal::MAX_TARGET_AGE;

/// External senders observed per conversation, with when each last wrote.
#[derive(Default)]
pub struct RoomRegistry {
    // carried-state: scope=room, ends=a sender stops counting MEMBER_IDLE after their last message; observe drops idle senders and empty conversations
    members: Mutex<HashMap<String, HashMap<String, Instant>>>,
}

impl RoomRegistry {
    /// Record `sender` in `conversation`; returns whether it is now a room
    /// (two or more distinct senders).
    pub fn observe(&self, conversation: &str, sender: &str) -> bool {
        self.observe_at(conversation, sender, Instant::now())
    }

    fn observe_at(&self, conversation: &str, sender: &str, now: Instant) -> bool {
        if conversation.is_empty() {
            return false;
        }
        let mut members = self.members.lock().expect("room registry poisoned");
        members.retain(|_, senders| {
            senders.retain(|_, last| now.saturating_duration_since(*last) < MEMBER_IDLE);
            !senders.is_empty()
        });
        let senders = members.entry(conversation.to_string()).or_default();
        senders.insert(sender.to_string(), now);
        senders.len() >= 2
    }

    /// Whether this conversation is a room (>= 2 distinct recent senders).
    pub fn is_room(&self, conversation: Option<&str>) -> bool {
        self.is_room_at(conversation, Instant::now())
    }

    fn is_room_at(&self, conversation: Option<&str>, now: Instant) -> bool {
        let Some(conversation) = conversation.filter(|id| !id.is_empty()) else {
            return false;
        };
        self.members
            .lock()
            .expect("room registry poisoned")
            .get(conversation)
            .is_some_and(|senders| {
                senders
                    .values()
                    .filter(|last| now.saturating_duration_since(**last) < MEMBER_IDLE)
                    .count()
                    >= 2
            })
    }
}

/// The process-wide registry fed by [`crate::handle_message`].
pub fn registry() -> &'static RoomRegistry {
    // carried-state: scope=process, ends=process exit; one registry per holder process (its per-conversation sets are annotated on RoomRegistry::members)
    static REGISTRY: OnceLock<RoomRegistry> = OnceLock::new();
    REGISTRY.get_or_init(RoomRegistry::default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threaded_1to1_is_not_a_room_but_a_second_sender_makes_one() {
        let registry = RoomRegistry::default();
        assert!(!registry.is_room(None));
        assert!(!registry.is_room(Some("")));

        // One external sender in a threaded 1:1: still not a room.
        assert!(!registry.observe("thread-1", "peer-a"));
        assert!(!registry.is_room(Some("thread-1")));

        // A second distinct sender makes it a room.
        assert!(registry.observe("thread-1", "peer-b"));
        assert!(registry.is_room(Some("thread-1")));

        // A different conversation is unaffected.
        assert!(!registry.is_room(Some("thread-2")));
    }

    #[test]
    fn a_repeat_sender_does_not_make_a_room() {
        let registry = RoomRegistry::default();
        assert!(!registry.observe("conv", "peer-a"));
        assert!(!registry.observe("conv", "peer-a"));
        assert!(!registry.is_room(Some("conv")));
    }

    #[test]
    fn a_sender_who_went_quiet_stops_counting_and_empty_rooms_are_dropped() {
        let registry = RoomRegistry::default();
        let start = Instant::now();
        assert!(!registry.observe_at("room", "peer-a", start));
        assert!(registry.observe_at("room", "peer-b", start + Duration::from_secs(60)));
        // A week after peer-a's last message only peer-b still counts.
        let later = start + MEMBER_IDLE + Duration::from_secs(1);
        assert!(!registry.is_room_at(Some("room"), later));
        // peer-a writing again makes it a room again.
        assert!(registry.observe_at("room", "peer-a", later));
        // Another conversation's observe drops conversations nobody wrote in.
        assert!(!registry.observe_at("other", "peer-c", later + MEMBER_IDLE + Duration::from_secs(60)));
        let members = registry.members.lock().unwrap();
        assert_eq!(members.keys().collect::<Vec<_>>(), ["other"]);
    }
}

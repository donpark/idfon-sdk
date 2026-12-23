//! Room membership: the voice 1:1 gate (P2, epic #17) and which room reply
//! targets the holder keeps (journal.rs).
//!
//! Voice is **1:1 only**. `conversation` alone cannot decide this: a threaded
//! 1:1 also sets it (`docs/chatrooms.md`), so the holder decides by
//! **membership**: a conversation with two or more other members is a room.
//!
//! The authority is the room's roster as its members announce it: the
//! `IDFON-GROUP/1` invite (idfon-core `docs/chat-envelopes.md`) that a
//! member's app sends 1:1 to every member, the agent included, whenever the
//! group is created or changes. The agent has no daemon, so there is no
//! `room.get` to read and nothing to poll: a roster is refreshed when an
//! invite arrives, accepted for a known room only from a current member, and
//! saved in the holder's home (`rooms.json`) so a restart keeps it. Time never
//! trims a roster: a member stays until an invite takes them out
//! ([`GroupInvite::removed`]).
//!
//! Fallback, for a room whose invite the holder never got (made before this
//! build, or by a client that sends none): distinct senders seen, each for
//! [`MEMBER_IDLE`] after their last message. With a roster, a sender it does
//! not list still counts while recent (the roster may be behind), so the
//! gate errs toward "room".

use std::{
    collections::{BTreeSet, HashMap},
    fs::OpenOptions,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde::{Deserialize, Serialize};

/// How long a sender seen in a room without a roster counts as a member
/// after their last message.
pub const MEMBER_IDLE: Duration = crate::journal::MAX_TARGET_AGE;
/// Rosters kept; past it the one heard from longest ago is dropped (its
/// room falls back to senders seen).
pub const MAX_ROOMS: usize = 1024;
/// The largest roster accepted; a larger invite is ignored.
pub const MAX_ROSTER: usize = 1024;
const ROSTERS_FILE: &str = "rooms.json";
const ROSTERS_VERSION: u32 = 1;
const GROUP_HEADER: &str = "IDFON-GROUP/1";

/// A room's members as its latest accepted invite listed them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Roster {
    /// Every member but the holder.
    members: BTreeSet<String>,
    /// Whether the invite listed the holder (false: it was removed).
    listed: bool,
    /// When the invite arrived (Unix ms): the eviction order past
    /// [`MAX_ROOMS`].
    at_ms: u64,
}

#[derive(Serialize, Deserialize)]
struct RostersFile {
    version: u32,
    rooms: HashMap<String, Roster>,
}

#[derive(Default)]
struct Rosters {
    /// Where they are saved; `None` keeps them in memory (tests).
    path: Option<PathBuf>,
    rooms: HashMap<String, Roster>,
}

impl Rosters {
    /// Drops the rosters heard from longest ago past [`MAX_ROOMS`].
    fn evict(&mut self) -> usize {
        let mut evicted = 0;
        while self.rooms.len() > MAX_ROOMS {
            let Some(oldest) = self
                .rooms
                .iter()
                .min_by_key(|(_, roster)| roster.at_ms)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            self.rooms.remove(&oldest);
            evicted += 1;
        }
        evicted
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        let file = RostersFile {
            version: ROSTERS_VERSION,
            rooms: self.rooms.clone(),
        };
        let temp = path.with_extension("tmp");
        let written = serde_json::to_vec(&file)
            .map_err(std::io::Error::other)
            .and_then(|bytes| {
                let mut out = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&temp)?;
                out.write_all(&bytes)?;
                out.sync_all()
            })
            .and_then(|()| std::fs::rename(&temp, path));
        if let Err(error) = written {
            // Only costs the change until the room's next invite.
            tracing::warn!(target: "idfon.holder", error = %error, "room rosters not saved");
        }
    }
}

/// What an `IDFON-GROUP/1` invite did.
#[derive(Debug, PartialEq, Eq)]
pub enum Invite {
    /// The room's roster now says what the invite does.
    Applied {
        members: usize,
        listed: bool,
        /// The invite put the holder in the room: what the agent is told of it.
        joined: Option<String>,
    },
    /// Ignored: a known room changes only by a current member's invite.
    NotAMember,
    /// Ignored: its room id is not the conversation it came in.
    WrongRoom,
    /// Ignored: more than [`MAX_ROSTER`] members.
    TooLarge,
}

#[derive(Deserialize)]
struct GroupInvite {
    id: String,
    #[serde(default)]
    name: String,
    members: Vec<InviteMember>,
    /// Who was taken out. A member in neither list stays: the sender's app
    /// could not tell. Without it (an app from before 2026-12-23) a member
    /// left out of the list was removed.
    removed: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct InviteMember {
    id: String,
}

/// An `IDFON-GROUP/1` envelope's room id, name and member ids; the rest of
/// the payload (members' names, addresses, photo) is not read.
fn parse_invite(text: &str) -> Option<GroupInvite> {
    let mut lines = text.lines();
    if lines.next()?.trim_end() != GROUP_HEADER {
        return None;
    }
    let payload = lines.find_map(|line| line.trim_end().strip_prefix("payload="))?;
    serde_json::from_slice(&BASE64.decode(payload).ok()?).ok()
}

/// The turn for an invite that added the agent to a room, in the sender's
/// words: the message it stands for.
fn joined_note(name: &str, others: usize) -> String {
    let name: String = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = name.chars().filter(|c| !c.is_control()).take(80).collect();
    let group = if name.is_empty() {
        "a group".into()
    } else {
        format!("the group \"{name}\"")
    };
    let members = if others == 1 {
        "1 other member".into()
    } else {
        format!("{others} other members")
    };
    format!("I added you to {group} ({members}).")
}

fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// Room rosters from invites, and the senders seen per conversation.
#[derive(Default)]
pub struct RoomRegistry {
    // carried-state: scope=room, ends=a sender stops counting MEMBER_IDLE after their last message; observe drops idle senders and empty conversations
    members: Mutex<HashMap<String, HashMap<String, Instant>>>,
    // carried-state: scope=room, ends=the room's next IDFON-GROUP/1 invite from a current member replaces it; past MAX_ROOMS the roster heard from longest ago is dropped; saved with a version in rooms.json
    rosters: Mutex<Rosters>,
}

impl RoomRegistry {
    fn rosters(&self) -> MutexGuard<'_, Rosters> {
        self.rosters.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn senders(&self) -> MutexGuard<'_, HashMap<String, HashMap<String, Instant>>> {
        self.members.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Loads the rosters saved in `home` and saves there from now on. A
    /// file that does not parse, or that another build wrote, is not
    /// trusted: every room falls back to senders seen until its next invite.
    pub fn load(&self, home: &Path) {
        let path = home.join(ROSTERS_FILE);
        let mut rosters = self.rosters();
        rosters.path = Some(path.clone());
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        let (rooms, mut dropped) = match serde_json::from_slice::<RostersFile>(&bytes) {
            Ok(file) if file.version == ROSTERS_VERSION => {
                let total = file.rooms.len();
                let rooms: HashMap<String, Roster> = file
                    .rooms
                    .into_iter()
                    .filter(|(id, roster)| !id.is_empty() && roster.members.len() <= MAX_ROSTER)
                    .collect();
                let dropped = total - rooms.len();
                (rooms, dropped)
            }
            Ok(file) => {
                tracing::warn!(target: "idfon.holder", version = file.version, "room rosters from another build ignored");
                (HashMap::new(), 0)
            }
            Err(error) => {
                tracing::warn!(target: "idfon.holder", error = %error, "room rosters unreadable; dropped");
                (HashMap::new(), 1)
            }
        };
        rosters.rooms = rooms;
        dropped += rosters.evict();
        tracing::info!(target: "idfon.holder", rooms = rosters.rooms.len(), dropped, "room rosters loaded");
        if dropped > 0 {
            rosters.save();
        }
    }

    /// Reads `text` as an `IDFON-GROUP/1` invite from `sender`, which came
    /// in `conversation`; `own` is the holder's peer id. `None`: not an
    /// invite.
    pub fn apply_invite(&self, conversation: Option<&str>, sender: &str, own: &str, text: &str) -> Option<Invite> {
        let invite = parse_invite(text)?;
        Some(self.apply_at(conversation, sender, own, invite, wall_ms()))
    }

    fn apply_at(
        &self,
        conversation: Option<&str>,
        sender: &str,
        own: &str,
        invite: GroupInvite,
        now_ms: u64,
    ) -> Invite {
        // Sent scoped to the room (`conversation` = the room id).
        if invite.id.is_empty() || conversation != Some(invite.id.as_str()) {
            return Invite::WrongRoom;
        }
        if invite.members.len() > MAX_ROSTER {
            return Invite::TooLarge;
        }
        let mut rosters = self.rosters();
        // A change only from a current member (chat-envelopes.md); a new room
        // from anyone the holder admitted.
        let known = rosters.rooms.get(&invite.id);
        if known.is_some_and(|known| !known.members.contains(sender)) {
            return Invite::NotAMember;
        }
        let mut listed = invite.members.iter().any(|member| member.id == own);
        let mut members: BTreeSet<String> = invite
            .members
            .into_iter()
            .map(|member| member.id)
            .filter(|id| !id.is_empty() && id != own)
            .collect();
        if let (Some(removed), Some(known)) = (invite.removed, known) {
            // A sender who leaves sends the list without themselves.
            let kept = |id: &str| id != sender && !removed.iter().any(|gone| gone == id);
            listed = listed || (known.listed && kept(own));
            members.extend(known.members.iter().filter(|id| kept(id)).cloned());
            if members.len() > MAX_ROSTER {
                return Invite::TooLarge;
            }
        }
        let joins = listed && !known.is_some_and(|known| known.listed);
        let applied = Invite::Applied {
            members: members.len(),
            listed,
            joined: joins.then(|| joined_note(&invite.name, members.len())),
        };
        rosters.rooms.insert(
            invite.id,
            Roster {
                members,
                listed,
                at_ms: now_ms,
            },
        );
        rosters.evict();
        rosters.save();
        applied
    }

    /// Record `sender` in `conversation`; returns whether it is now a room.
    pub fn observe(&self, conversation: &str, sender: &str) -> bool {
        self.observe_at(conversation, sender, Instant::now())
    }

    fn observe_at(&self, conversation: &str, sender: &str, now: Instant) -> bool {
        if conversation.is_empty() {
            return false;
        }
        {
            let mut members = self.senders();
            members.retain(|_, senders| {
                senders.retain(|_, last| now.saturating_duration_since(*last) < MEMBER_IDLE);
                !senders.is_empty()
            });
            members
                .entry(conversation.to_string())
                .or_default()
                .insert(sender.to_string(), now);
        }
        self.is_room_at(Some(conversation), now)
    }

    /// Whether this conversation is a room (two or more other members).
    pub fn is_room(&self, conversation: Option<&str>) -> bool {
        self.is_room_at(conversation, Instant::now())
    }

    fn is_room_at(&self, conversation: Option<&str>, now: Instant) -> bool {
        let Some(conversation) = conversation.filter(|id| !id.is_empty()) else {
            return false;
        };
        let rosters = self.rosters();
        let listed = rosters.rooms.get(conversation).map(|roster| &roster.members);
        let senders = self.senders();
        let recent = senders
            .get(conversation)
            .into_iter()
            .flatten()
            .filter(|(_, last)| now.saturating_duration_since(**last) < MEMBER_IDLE)
            .map(|(peer, _)| peer);
        match listed {
            Some(listed) => listed.len() + recent.filter(|peer| !listed.contains(*peer)).count() >= 2,
            None => recent.count() >= 2,
        }
    }

    /// Whether `conversation` is a room whose roster lists both `peer` and
    /// the holder. Only a roster proves it: anyone can write under any
    /// `conversation`, so a sender merely seen in one is not a member.
    pub fn is_member(&self, conversation: &str, peer: &str) -> bool {
        self.rosters()
            .rooms
            .get(conversation)
            .is_some_and(|roster| roster.listed && roster.members.contains(peer))
    }

    /// Whether `peer`'s latest reply target in `conversation` outlives
    /// `journal::MAX_TARGET_AGE`: a room's reply goes to every member's
    /// latest turn, however long ago they wrote. With a roster, while it
    /// lists the holder and `peer`; without one, yes (nobody said they left;
    /// a later turn of theirs, the target cap or a roster ends it).
    pub fn holds_target(&self, conversation: &str, peer: &str) -> bool {
        match self.rosters().rooms.get(conversation) {
            Some(roster) => roster.listed && roster.members.contains(peer),
            None => true,
        }
    }
}

/// The process-wide registry fed by [`crate::handle_message`].
pub fn registry() -> &'static RoomRegistry {
    // carried-state: scope=process, ends=process exit; one registry per holder process (its per-conversation state is annotated on RoomRegistry's fields)
    static REGISTRY: OnceLock<RoomRegistry> = OnceLock::new();
    REGISTRY.get_or_init(RoomRegistry::default)
}

/// [`RoomRegistry::holds_target`] on the process-wide registry.
pub fn holds_target(conversation: &str, peer: &str) -> bool {
    registry().holds_target(conversation, peer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invite(room: &str, members: &[&str]) -> String {
        let members: Vec<_> = members
            .iter()
            .map(|id| serde_json::json!({"id": id, "name": "x"}))
            .collect();
        let payload = serde_json::json!({"id": room, "name": "Weekend", "kind": "group", "members": members});
        format!("{GROUP_HEADER}\npayload={}", BASE64.encode(payload.to_string()))
    }

    /// An invite is a contact's word: whatever it holds, it is read or not,
    /// and the note it makes is one short line.
    #[test]
    fn stress_an_invite() {
        let payload = r#"{"id":"r","name":"Weekend","kind":"group","members":[{"id":"a","name":"x"},{"id":"b"}],"removed":["c"]}"#;
        let check = |json: &str| {
            let text = format!("{GROUP_HEADER}\npayload={}", BASE64.encode(json));
            let Some(invite) = parse_invite(&text) else { return };
            let note = joined_note(&invite.name, invite.members.len());
            assert!(!note.contains(char::is_control) && note.chars().count() < 160, "{note}");
            RoomRegistry::default().apply_invite(Some(&invite.id), "a", "me", &text);
        };
        idfon_stress::text("holder_invite", &[payload], check);
        idfon_stress::large("holder_invite", &["[", "{\"a\":", "\"", "{\"id\":\"a\"},"], check);
        let sample = invite("r", &["a"]);
        idfon_stress::text("holder_invite_text", &[&sample], |text| {
            parse_invite(text);
        });
    }

    fn temp_home(name: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let home = std::env::temp_dir().join(format!("eve-idfon-rooms-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        home
    }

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
    fn without_a_roster_a_sender_who_went_quiet_stops_counting() {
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
        let members = registry.senders();
        assert_eq!(members.keys().collect::<Vec<_>>(), ["other"]);
    }

    #[test]
    fn a_roster_member_counts_and_keeps_their_target_however_long_they_are_silent() {
        let registry = RoomRegistry::default();
        let start = Instant::now();
        let applied = registry.apply_invite(
            Some("room"),
            "peer-a",
            "agent",
            &invite("room", &["peer-a", "peer-b", "agent"]),
        );
        assert_eq!(
            applied,
            Some(Invite::Applied {
                members: 2,
                listed: true,
                joined: Some("I added you to the group \"Weekend\" (2 other members).".into()),
            })
        );
        // peer-b never wrote: still a room, and a month later too.
        assert!(registry.is_room_at(Some("room"), start));
        assert!(registry.observe_at("room", "peer-a", start));
        assert!(registry.is_room_at(Some("room"), start + MEMBER_IDLE * 4));
        assert!(registry.holds_target("room", "peer-b"));
        // A sender the roster does not list counts while recent (the roster
        // may be behind) but has no held target.
        assert!(!registry.holds_target("room", "peer-x"));
        // Without a roster every member's latest target is held.
        assert!(registry.holds_target("unknown-room", "peer-x"));
        // Not an invite: nothing to apply.
        assert_eq!(registry.apply_invite(Some("room"), "peer-a", "agent", "hello"), None);
    }

    #[test]
    fn only_a_current_member_changes_a_roster_and_a_removed_member_lets_go() {
        let registry = RoomRegistry::default();
        let own = "agent";
        let first = invite("room", &["peer-a", "peer-b", own]);
        assert!(matches!(
            registry.apply_invite(Some("room"), "peer-a", own, &first),
            Some(Invite::Applied { .. })
        ));
        // Scoped to another conversation, or from a non-member: ignored.
        let forged = invite("room", &["peer-x", own]);
        assert_eq!(
            registry.apply_invite(Some("other"), "peer-a", own, &forged),
            Some(Invite::WrongRoom)
        );
        assert_eq!(
            registry.apply_invite(Some("room"), "peer-x", own, &forged),
            Some(Invite::NotAMember)
        );
        assert!(registry.holds_target("room", "peer-b"));
        // peer-a removes peer-b: the room is 1:1 now and peer-b's target ages.
        let second = invite("room", &["peer-a", own]);
        assert_eq!(
            registry.apply_invite(Some("room"), "peer-a", own, &second),
            Some(Invite::Applied {
                members: 1,
                listed: true,
                joined: None,
            })
        );
        assert!(!registry.is_room(Some("room")));
        assert!(!registry.holds_target("room", "peer-b"));
        // The agent removed: no target in the room is held.
        let third = invite("room", &["peer-a", "peer-c"]);
        assert_eq!(
            registry.apply_invite(Some("room"), "peer-a", own, &third),
            Some(Invite::Applied {
                members: 2,
                listed: false,
                joined: None,
            })
        );
        assert!(!registry.holds_target("room", "peer-a"));
        assert!(!registry.is_member("room", "peer-a"));
    }

    #[test]
    fn a_member_the_invite_does_not_mention_stays() {
        let registry = RoomRegistry::default();
        let send = |from: &str, members: &[&str], removed: &[&str]| {
            let members: Vec<_> = members.iter().map(|id| serde_json::json!({"id": id})).collect();
            let payload = serde_json::json!({"id": "room", "members": members, "removed": removed});
            let text = format!("{GROUP_HEADER}\npayload={}", BASE64.encode(payload.to_string()));
            registry.apply_invite(Some("room"), from, "agent", &text)
        };
        let applied = |members, listed| {
            Some(Invite::Applied {
                members,
                listed,
                joined: None,
            })
        };
        // Being added is what the agent hears of; a change to the room is not.
        let added = |members: usize| {
            let count = if members == 1 {
                "1 other member".into()
            } else {
                format!("{members} other members")
            };
            Some(Invite::Applied {
                members,
                listed: true,
                joined: Some(format!("I added you to a group ({count}).")),
            })
        };
        assert_eq!(send("a", &["a", "b", "c", "agent"], &[]), added(3));
        // b's app knows neither c nor the agent, and renames the group.
        assert_eq!(send("b", &["a", "b"], &[]), applied(3, true));
        assert!(registry.is_member("room", "c"));
        // Taken out by name.
        assert_eq!(send("a", &["a", "b", "agent"], &["c"]), applied(2, true));
        assert!(!registry.is_member("room", "c"));
        // b leaves: their own list is without them.
        assert_eq!(send("b", &["a", "agent"], &[]), applied(1, true));
        assert!(!registry.is_member("room", "b"));
        // The agent taken out, then put back.
        assert_eq!(send("a", &["a"], &["agent"]), applied(1, false));
        assert!(!registry.is_member("room", "a"));
        assert_eq!(send("a", &["a"], &[]), applied(1, false));
        assert_eq!(send("a", &["a", "agent"], &[]), added(1));
        assert!(registry.is_member("room", "a"));
    }

    /// WARNING: Regression Zone. An invite is the whole group as its sender
    /// saw it, with nothing that says which of two is newer. One member
    /// takes someone out while another, who hasn't heard, makes a change of
    /// their own: whoever is heard last decides, so two holders that got the
    /// same two invites in a different order keep different groups, and a
    /// late invite puts back someone taken out. Expected to fail until
    /// changes carry an order every device agrees on (fix/group-membership,
    /// DESIGN.md).
    #[test]
    #[ignore = "expected to fail: two changes to a group at once end differently by arrival order"]
    fn two_changes_at_once_end_the_same_in_either_order() {
        let send = |registry: &RoomRegistry, from: &str, members: &[&str], removed: &[&str]| {
            let members: Vec<_> = members.iter().map(|id| serde_json::json!({"id": id})).collect();
            let payload = serde_json::json!({"id": "room", "members": members, "removed": removed});
            let text = format!("{GROUP_HEADER}\npayload={}", BASE64.encode(payload.to_string()));
            registry.apply_invite(Some("room"), from, "agent", &text)
        };
        let ends = |a_first: bool| {
            let registry = RoomRegistry::default();
            send(&registry, "a", &["a", "b", "c", "agent"], &[]);
            // a takes c out; b, who hasn't heard, adds d.
            let takes_out = |registry: &RoomRegistry| send(registry, "a", &["a", "b", "agent"], &["c"]);
            let adds = |registry: &RoomRegistry| send(registry, "b", &["a", "b", "c", "d", "agent"], &[]);
            if a_first {
                takes_out(&registry);
                adds(&registry);
            } else {
                adds(&registry);
                takes_out(&registry);
            }
            ["a", "b", "c", "d"].map(|peer| registry.is_member("room", peer))
        };
        assert_eq!(ends(true), ends(false), "the same group whichever came first");
        assert_eq!(ends(true), [true, true, false, true], "c is out and d is in");
    }

    #[test]
    fn only_a_roster_makes_a_sender_a_member() {
        let registry = RoomRegistry::default();
        // Writing under a conversation, even with others in it, joins nothing.
        registry.observe("room", "peer-a");
        registry.observe("room", "stranger");
        assert!(registry.is_room(Some("room")));
        assert!(!registry.is_member("room", "stranger"));

        let roster = invite("room", &["peer-a", "peer-b", "agent"]);
        registry.apply_invite(Some("room"), "peer-a", "agent", &roster);
        assert!(registry.is_member("room", "peer-a"));
        assert!(registry.is_member("room", "peer-b"));
        assert!(!registry.is_member("room", "stranger"));
        // Nor can an outsider write itself in.
        let forged = invite("room", &["stranger", "agent"]);
        registry.apply_invite(Some("room"), "stranger", "agent", &forged);
        assert!(!registry.is_member("room", "stranger"));
    }

    #[test]
    fn rosters_survive_a_restart_and_a_bad_file_falls_back() {
        let home = temp_home("restart");
        let first = RoomRegistry::default();
        first.load(&home);
        first.apply_invite(
            Some("room"),
            "peer-a",
            "agent",
            &invite("room", &["peer-a", "peer-b", "agent"]),
        );
        let mode = std::fs::metadata(home.join(ROSTERS_FILE)).unwrap().permissions();
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777, 0o600);

        let second = RoomRegistry::default();
        second.load(&home);
        assert!(second.is_room(Some("room")));
        assert!(!second.holds_target("room", "peer-x"));

        // Another build's file is not trusted: back to senders seen.
        std::fs::write(home.join(ROSTERS_FILE), r#"{"version":99,"rooms":{}}"#).unwrap();
        let third = RoomRegistry::default();
        third.load(&home);
        assert!(!third.is_room(Some("room")));
        assert!(third.holds_target("room", "peer-x"));
        // An unreadable one is dropped and rewritten.
        std::fs::write(home.join(ROSTERS_FILE), "not json").unwrap();
        RoomRegistry::default().load(&home);
        let healed: RostersFile = serde_json::from_slice(&std::fs::read(home.join(ROSTERS_FILE)).unwrap()).unwrap();
        assert_eq!(healed.version, ROSTERS_VERSION);
        assert!(healed.rooms.is_empty());
        let _ = std::fs::remove_dir_all(home);
    }
}

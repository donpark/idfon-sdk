//! Who is in a group, and so who the agent hears and answers in it.
//!
//! A **group** (`r_` and 32 hex digits) has a state its members share, an
//! `IDFON-GROUP/2` message (idfon-core `docs/protocol.md` "Groups"). The
//! holder has no daemon, so it keeps its own copy of each group it is in
//! ([`idfon_core::group`]), merges what members send, and saves it in its
//! home (`groups/<id>.json`). [`RoomRegistry::judge`] is the gate every
//! message in a group passes, and the only place a copy changes.
//!
//! **Who is believed.** About a group the holder is in: whoever is in it, by
//! the holder's own copy. About one it is not in: whoever the holder admits,
//! i.e. the message carries a capability ticket the holder issued (to the
//! sender, or its public one) and passes the allow list. An app asks its
//! contact list here; a holder has none, and its ticket is what makes someone
//! a contact of the agent. So anyone who may write to the agent may add it to
//! a group, and nobody else.
//!
//! Every other conversation (an open topic, a thread in a 1:1 chat) has no
//! state and no gate. Voice is **1:1 only**, and a threaded 1:1 sets
//! `conversation` too, so there a second recent sender makes it a room.

use std::{
    collections::HashMap,
    fs::{DirBuilder, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use idfon_core::group::{ceiling, GroupState};
use serde::{Deserialize, Serialize};

/// How long a sender seen in a conversation that is no group counts as being
/// in it after their last message.
pub const MEMBER_IDLE: Duration = crate::journal::MAX_TARGET_AGE;
/// The groups the holder is in, and their size as JSON: in all, and for each
/// person who brought it into them, so nobody can push out someone else's.
/// Past either, the group heard from longest ago is dropped; a message in it
/// brings it back ([`Verdict::answer`]).
const MAX_GROUPS: usize = 512;
const MAX_BYTES: usize = 128 * 1024 * 1024;
const MAX_GROUPS_PER_ADDER: usize = 32;
const MAX_BYTES_PER_ADDER: usize = 16 * 1024 * 1024;
/// The groups the holder is out of whose last word on it is kept.
const MAX_LEFT: usize = 256;
/// A state goes to one sender about one group at most this often.
const ANSWER_EVERY: Duration = Duration::from_secs(60);
/// The groups one sender is answered about within [`ANSWER_EVERY`], and
/// whose last answer is remembered; and the senders.
const MAX_ANSWERS_PER_SENDER: usize = 32;
const MAX_ANSWERED: usize = 1024;
/// A digest is 16 hex digits; more of a sender's is not kept.
const DIGEST_CHARS: usize = 16;

const GROUPS_DIR: &str = "groups";
const FILE_VERSION: u32 = 1;

/// The holder's copy of a group; once out of it, only the fact it went out
/// by, which an older state must not undo ([`GroupState::only`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Group {
    version: u32,
    state: GroupState,
    /// Whose state brought the holder in.
    from: String,
    /// When a member was last heard here (Unix ms): what is dropped first.
    at_ms: u64,
    /// Of `state`, as are `bytes`.
    #[serde(skip)]
    digest: String,
    #[serde(skip)]
    bytes: usize,
}

impl Group {
    fn new(state: GroupState, from: String, at_ms: u64) -> Self {
        Self {
            version: FILE_VERSION,
            digest: state.digest(),
            bytes: serde_json::to_vec(&state).map_or(0, |json| json.len()),
            state,
            from,
            at_ms,
        }
    }

    /// Whether the holder is in it (out of it, the state names nobody in).
    fn held(&self) -> bool {
        self.state.members().next().is_some()
    }
}

/// The last answer to one sender about one group.
struct Answer {
    at: Instant,
    ours: String,
    theirs: String,
}

#[derive(Default)]
struct Groups {
    /// Where they are saved; `None` keeps them in memory (tests).
    dir: Option<PathBuf>,
    all: HashMap<String, Group>,
    /// By sender, then group.
    // carried-state: scope=peer, ends=an answer that did not arrive or a dropped group forgets its entry; past MAX_ANSWERS_PER_SENDER or MAX_ANSWERED the oldest goes
    answered: HashMap<String, HashMap<String, Answer>>,
}

/// What a sender's message in a group says about it.
pub struct Said<'a> {
    pub group: &'a str,
    pub sender: &'a str,
    /// The state, when the message is one.
    pub state: Option<&'a GroupState>,
    /// The digest of the sender's copy, from the envelope.
    pub digest: Option<&'a str>,
    /// The holder admits the sender ("Who is believed" above).
    pub admitted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The sender is out of the group: for good.
    Out,
    /// The sender, or the group, is not known yet: they may try again.
    NotYet,
}

/// What a message in a group gets.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Verdict {
    pub refused: Option<Refusal>,
    /// The holder was added by this message: what the agent is told of it.
    pub joined: Option<String>,
    /// A state to send the sender, as message text: the holder's copy when
    /// theirs differs, the fact it is out by when theirs still has it in, or
    /// an empty one that asks for theirs.
    pub answer: Option<String>,
}

impl Verdict {
    fn refused(refusal: Refusal, answer: Option<String>) -> Self {
        Self {
            refused: Some(refusal),
            joined: None,
            answer,
        }
    }
}

/// `r_` and 32 lowercase hex digits. Safe as a file name.
pub fn is_group(conversation: &str) -> bool {
    conversation
        .strip_prefix("r_")
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// A copy that says nothing yet.
fn empty(group: &str) -> GroupState {
    GroupState {
        id: group.into(),
        ..GroupState::default()
    }
}

/// The turn for being added to a group, in the sender's words: the message
/// it stands for. `None` when nobody said so: a room from before group state.
fn joined_note(state: &GroupState, me: &str, sender: &str) -> Option<String> {
    let by = state.people.get(me)?.stamp.by.as_str();
    let added = match by {
        "" => return None,
        by if by == sender => "I added you to",
        _ => "You were added to",
    };
    let name = state.name.v.as_deref().unwrap_or_default();
    let name: String = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = name.chars().filter(|c| !c.is_control()).take(80).collect();
    let group = if name.is_empty() {
        "a group".into()
    } else {
        format!("the group \"{name}\"")
    };
    let members = match state.members().count() - 1 {
        1 => "1 other member".into(),
        others => format!("{others} other members"),
    };
    Some(format!("{added} {group} ({members})."))
}

impl Groups {
    fn file(&self, group: &str) -> Option<PathBuf> {
        self.dir.as_ref().map(|dir| dir.join(format!("{group}.json")))
    }

    fn save(&self, group: &str) {
        let (Some(path), Some(saved)) = (self.file(group), self.all.get(group)) else {
            return;
        };
        let temp = path.with_extension("tmp");
        let written = serde_json::to_vec(saved)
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
            // After a restart the next message in it brings the change back.
            tracing::warn!(target: "idfon.holder", error = %error, "group not saved");
        }
    }

    /// Keeps to the bounds after `from` brought the holder into a group.
    fn trim(&mut self, from: &str) {
        self.drop_oldest(MAX_LEFT, usize::MAX, |group| !group.held());
        self.drop_oldest(MAX_GROUPS_PER_ADDER, MAX_BYTES_PER_ADDER, |group| {
            group.held() && group.from == from
        });
        self.drop_oldest(MAX_GROUPS, MAX_BYTES, Group::held);
    }

    fn drop_oldest(&mut self, most: usize, most_bytes: usize, which: impl Fn(&Group) -> bool) {
        loop {
            let of = || self.all.iter().filter(|(_, group)| which(group));
            if of().count() <= most && of().map(|(_, group)| group.bytes).sum::<usize>() <= most_bytes {
                return;
            }
            let Some(id) = of().min_by_key(|(_, group)| group.at_ms).map(|(id, _)| id.clone()) else {
                return;
            };
            tracing::warn!(target: "idfon.holder", group = %id, "too many groups; the one heard from longest ago dropped");
            self.all.remove(&id);
            for answers in self.answered.values_mut() {
                answers.remove(&id);
            }
            if let Some(path) = self.file(&id) {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// The holder's state of `group` for `sender`, whose copy has the digest
    /// `theirs`: at most once in [`ANSWER_EVERY`], and never twice for the
    /// same two copies. Two sides that can't agree (a clock far off) would
    /// answer each other for ever.
    fn answer(&mut self, group: &str, sender: &str, theirs: &str, now: Instant) -> Option<String> {
        self.answer_with(None, group, sender, theirs, now)
    }

    /// [`Self::answer`], with `only` in place of the holder's whole state.
    fn answer_with(
        &mut self,
        only: Option<&GroupState>,
        group: &str,
        sender: &str,
        theirs: &str,
        now: Instant,
    ) -> Option<String> {
        let known = self.all.get(group);
        let ours = match (only, known) {
            (Some(only), _) => only.digest(),
            (None, Some(known)) => known.digest.clone(),
            (None, None) => empty(group).digest(),
        };
        let theirs: String = theirs.chars().take(DIGEST_CHARS).collect();
        let recent = |answer: &Answer| now.saturating_duration_since(answer.at) < ANSWER_EVERY;
        if let Some(answers) = self.answered.get(sender) {
            let again = answers
                .get(group)
                .is_some_and(|last| recent(last) || (last.ours == ours && last.theirs == theirs));
            if again || answers.values().filter(|last| recent(last)).count() >= MAX_ANSWERS_PER_SENDER {
                return None;
            }
        }
        let text = only
            .or(known.map(|known| &known.state))
            .map_or_else(|| empty(group).encode(), GroupState::encode)
            .inspect_err(
                |error| tracing::warn!(target: "idfon.holder", group = %group, error = %error, "group state not sent"),
            )
            .ok()?;
        if !self.answered.contains_key(sender) && self.answered.len() >= MAX_ANSWERED {
            let last = |answers: &HashMap<String, Answer>| answers.values().map(|answer| answer.at).max();
            let oldest = self.answered.iter().min_by_key(|(_, answers)| last(answers));
            let oldest = oldest.map(|(peer, _)| peer.clone())?;
            self.answered.remove(&oldest);
        }
        let answers = self.answered.entry(sender.into()).or_default();
        if !answers.contains_key(group) && answers.len() >= MAX_ANSWERS_PER_SENDER {
            let oldest = answers.iter().min_by_key(|(_, answer)| answer.at);
            let oldest = oldest.map(|(id, _)| id.clone())?;
            answers.remove(&oldest);
        }
        answers.insert(group.into(), Answer { at: now, ours, theirs });
        Some(text)
    }
}

fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// The holder's groups, and the senders seen in every other conversation.
#[derive(Default)]
pub struct RoomRegistry {
    // carried-state: scope=room, ends=a sender stops counting MEMBER_IDLE after their last message; observe drops idle senders and empty conversations
    members: Mutex<HashMap<String, HashMap<String, Instant>>>,
    // carried-state: scope=room, ends=once the holder is out only the fact it went out by stays (the newest MAX_LEFT); past the bounds the group heard from longest ago is dropped; saved with a version in groups/
    groups: Mutex<Groups>,
}

impl RoomRegistry {
    fn groups(&self) -> MutexGuard<'_, Groups> {
        self.groups.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn senders(&self) -> MutexGuard<'_, HashMap<String, HashMap<String, Instant>>> {
        self.members.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Loads the groups saved in `home` for the holder `me`, and saves there
    /// from now on. A file that does not parse, that another build wrote or
    /// that is another identity's (a new holder key) is deleted: the next
    /// message in that group brings its state.
    pub fn load(&self, home: &Path, me: &str) {
        // The member lists of builds before IDFON-GROUP/2. They hold ids
        // only: as a state they would tell others nothing of how to reach
        // anyone. The next message in each group brings its state too.
        let _ = std::fs::remove_file(home.join("rooms.json"));
        let dir = home.join(GROUPS_DIR);
        if let Err(error) = DirBuilder::new().recursive(true).mode(0o700).create(&dir) {
            tracing::warn!(target: "idfon.holder", error = %error, "no folder for groups; they are not saved");
            return;
        }
        let mut groups = self.groups();
        for path in std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
        {
            let id = path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default();
            if !is_group(id) || path.extension().is_none_or(|kind| kind != "json") {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else { continue };
            let saved = serde_json::from_slice::<Group>(&bytes).ok().filter(|saved| {
                saved.version == FILE_VERSION && saved.state.id == id && saved.state.people.contains_key(me)
            });
            match saved {
                Some(saved) => {
                    let group = Group::new(saved.state, saved.from, saved.at_ms);
                    groups.all.insert(id.to_owned(), group);
                }
                None => {
                    tracing::warn!(target: "idfon.holder", group = %id, "saved group not usable; dropped");
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        groups.dir = Some(dir);
        groups.trim("");
        tracing::info!(target: "idfon.holder", groups = groups.all.len(), "groups loaded");
    }

    /// Whether a message in a group gets in, and what it changes there. `me`
    /// is the holder's peer id.
    pub fn judge(&self, me: &str, said: &Said<'_>) -> Verdict {
        self.judge_at(me, said, Instant::now(), wall_ms())
    }

    fn judge_at(&self, me: &str, said: &Said<'_>, now: Instant, now_ms: u64) -> Verdict {
        let (group, sender) = (said.group, said.sender);
        let mut groups = self.groups();
        let known = groups.all.get(group).map(|known| &known.state);
        let was_in = known.is_some_and(|state| state.is_in(me));
        let digest = said.digest.unwrap_or_default();
        if let Some(state) = known.filter(|_| was_in) {
            // Someone out may not have heard: they are told that and nothing
            // else. Someone never named gets nothing: anyone who has a link
            // to the group knows its id.
            if let Some(fact) = state.people.get(sender).filter(|_| state.is_out(sender)) {
                let only = GroupState::only(group, sender, fact.clone());
                return Verdict::refused(
                    Refusal::Out,
                    groups.answer_with(Some(&only), group, sender, digest, now),
                );
            }
            if !state.is_in(sender) {
                return Verdict::refused(Refusal::NotYet, None);
            }
        } else if !said.admitted {
            return Verdict::refused(Refusal::NotYet, None);
        }
        let Some(theirs) = said.state else {
            if !was_in {
                return Verdict::refused(Refusal::NotYet, groups.answer(group, sender, digest, now));
            }
            let Some(known) = groups.all.get_mut(group) else {
                return Verdict::default();
            };
            known.at_ms = now_ms;
            let differs = said.digest.is_some_and(|digest| digest != known.digest);
            return Verdict {
                answer: differs.then(|| groups.answer(group, sender, digest, now)).flatten(),
                ..Verdict::default()
            };
        };

        let mut next = known.cloned().unwrap_or_else(|| empty(group));
        next.merge(theirs, ceiling(now_ms / 1000));
        // Added by someone who is out, unheard: leave. Whoever still has the
        // holder in hears it as the answer to their next message.
        if was_in && next.disowned(me, theirs) {
            next.take_out(me, me);
        }
        let is_in = next.is_in(me);
        if !is_in {
            let Some(fact) = next.people.remove(me).filter(|_| known.is_some()) else {
                // About a group the holder never was in.
                return Verdict::default();
            };
            next = GroupState::only(group, me, fact);
        }
        let joined = (is_in && !was_in).then(|| joined_note(&next, me, sender)).flatten();
        if known != Some(&next) {
            let from = match groups.all.get(group) {
                Some(known) if was_in => known.from.clone(),
                _ => sender.to_owned(),
            };
            groups.all.insert(group.into(), Group::new(next, from, now_ms));
            groups.save(group);
            groups.trim(sender);
        }
        let theirs_digest = theirs.digest();
        let differs = if is_in {
            groups.all.get(group).is_some_and(|ours| ours.digest != theirs_digest)
        } else {
            theirs.is_in(me)
        };
        Verdict {
            refused: None,
            joined,
            answer: differs
                .then(|| groups.answer(group, sender, &theirs_digest, now))
                .flatten(),
        }
    }

    /// An answer that did not arrive: the next message may bring it again.
    pub fn unanswered(&self, group: &str, sender: &str) {
        let mut groups = self.groups();
        if let Some(answers) = groups.answered.get_mut(sender) {
            answers.remove(group);
            if answers.is_empty() {
                groups.answered.remove(sender);
            }
        }
    }

    /// The digest of the holder's copy, for the envelope of a message in
    /// `conversation`. `None`: not a group.
    pub fn digest(&self, conversation: Option<&str>) -> Option<String> {
        let group = conversation.filter(|id| is_group(id))?;
        let groups = self.groups();
        let known = groups.all.get(group);
        Some(known.map_or_else(|| empty(group).digest(), |known| known.digest.clone()))
    }

    /// Record `sender` in `conversation`, which is no group; returns whether
    /// it is now a room.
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
        if let Some(group) = self.groups().all.get(conversation) {
            return group.state.members().count() > 2;
        }
        let senders = self.senders();
        let recent = senders
            .get(conversation)
            .into_iter()
            .flatten()
            .filter(|(_, last)| now.saturating_duration_since(**last) < MEMBER_IDLE);
        recent.count() >= 2
    }

    /// Whether `conversation` is a group with both `peer` and the holder in
    /// it. Only a group's state proves it: anyone can write under any other
    /// `conversation`, so a sender merely seen in one is not a member.
    pub fn is_member(&self, conversation: &str, peer: &str) -> bool {
        self.groups()
            .all
            .get(conversation)
            .is_some_and(|group| group.state.is_in(peer))
    }

    /// Whether what `peer` asked in `conversation` may still be answered
    /// there, and their latest reply target outlives
    /// `journal::MAX_TARGET_AGE` (a group's reply goes to every member's
    /// latest turn, however long ago they wrote): in a group while both are
    /// in it; anywhere else yes (nobody said they left; a later turn of
    /// theirs or the target cap ends it).
    pub fn holds_target(&self, conversation: &str, peer: &str) -> bool {
        self.groups()
            .all
            .get(conversation)
            .is_none_or(|group| group.state.is_in(peer))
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
    use idfon_core::group::Card;

    use super::*;

    const ROOM: &str = "r_00000000000000000000000000000001";
    const ME: &str = "agent";

    /// A group `by` made with `others`, as their own copy.
    fn made(id: &str, by: &str, others: &[&str]) -> GroupState {
        let mut state = empty(id);
        state.set_name(by, Some("Weekend".into())).unwrap();
        for member in [by].iter().chain(others) {
            state.put_in(by, member, Card::default()).unwrap();
        }
        state
    }

    impl RoomRegistry {
        /// `sender`, whom the holder admits, sends their copy.
        fn state(&self, sender: &str, state: &GroupState) -> Verdict {
            self.judge(
                ME,
                &Said {
                    group: &state.id,
                    sender,
                    state: Some(state),
                    digest: None,
                    admitted: true,
                },
            )
        }

        /// `sender` writes in the group, their copy at `digest`.
        fn text_at(&self, sender: &str, digest: Option<&str>, now: Instant) -> Verdict {
            let said = Said {
                group: ROOM,
                sender,
                state: None,
                digest,
                admitted: true,
            };
            self.judge_at(ME, &said, now, wall_ms())
        }

        fn text(&self, sender: &str) -> Verdict {
            self.text_at(sender, None, Instant::now())
        }

        fn who(&self, group: &str, of: &[&str]) -> Vec<bool> {
            of.iter().map(|peer| self.is_member(group, peer)).collect()
        }
    }

    fn sent(verdict: &Verdict) -> GroupState {
        GroupState::decode(verdict.answer.as_deref().expect("an answer")).expect("a state")
    }

    /// What a contact sends is theirs to choose: whatever a state holds, it
    /// is read or not, and the note it makes is one short line.
    #[test]
    fn stress_a_state() {
        use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
        let payload = serde_json::to_string(&made(ROOM, "a", &["b", ME])).unwrap();
        let read = |text: &str| {
            let Some(state) = GroupState::decode(text) else { return };
            let registry = RoomRegistry::default();
            let verdict = registry.state("a", &state);
            let note = verdict.joined.unwrap_or_default();
            assert!(!note.contains(char::is_control) && note.chars().count() < 160, "{note}");
            registry.state("a", &state);
        };
        let check = |json: &str| {
            read(&format!(
                "{}\npayload={}",
                idfon_core::group::HEADER,
                BASE64.encode(json)
            ))
        };
        idfon_stress::text("holder_group_state", &[&payload], check);
        idfon_stress::large("holder_group_state", &["[", "{\"a\":", "\"", "{\"id\":\"a\"},"], check);
        let sample = made(ROOM, "a", &["b", ME]).encode().unwrap();
        idfon_stress::text("holder_group_state_text", &[&sample], read);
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
    fn a_sender_who_went_quiet_stops_counting() {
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
    fn a_member_counts_and_keeps_their_target_however_long_they_are_silent() {
        let registry = RoomRegistry::default();
        let start = Instant::now();
        let verdict = registry.state("a", &made(ROOM, "a", &["b", ME]));
        assert_eq!(
            verdict.joined.as_deref(),
            Some("I added you to the group \"Weekend\" (2 other members).")
        );
        assert_eq!((verdict.refused, verdict.answer), (None, None));
        // b never wrote: still a room, a month later too.
        assert!(registry.is_room_at(Some(ROOM), start + MEMBER_IDLE * 4));
        assert!(registry.holds_target(ROOM, "b"));
        assert!(!registry.holds_target(ROOM, "x"));
        // Anywhere without a state every sender's latest target is held.
        assert!(registry.holds_target("thread", "x"));
    }

    /// WARNING: Regression Zone. A change used to be the whole group as its
    /// sender saw it, and whoever was heard last decided: holders that got
    /// the same two in a different order kept different groups, and a late
    /// one put back someone taken out.
    #[test]
    fn two_changes_at_once_end_the_same_in_either_order() {
        let first = made(ROOM, "a", &["b", "c", ME]);
        // a takes c out; b, who hasn't heard, adds d.
        let (mut takes_out, mut adds) = (first.clone(), first.clone());
        takes_out.take_out("a", "c");
        adds.put_in("b", "d", Card::default()).unwrap();
        let ends = |changes: [(&str, &GroupState); 2]| {
            let registry = RoomRegistry::default();
            registry.state("a", &first);
            for (from, state) in changes {
                assert_eq!(registry.state(from, state).refused, None);
            }
            (
                registry.who(ROOM, &["a", "b", "c", "d"]),
                registry.digest(Some(ROOM)).unwrap(),
            )
        };
        let one = ends([("a", &takes_out), ("b", &adds)]);
        assert_eq!(
            one,
            ends([("b", &adds), ("a", &takes_out)]),
            "the same group whichever came first"
        );
        assert_eq!(one.0, [true, true, false, true], "c is out and d is in");
    }

    #[test]
    fn someone_taken_out_is_refused_for_good_and_an_old_state_does_not_put_them_back() {
        let registry = RoomRegistry::default();
        let old = made(ROOM, "a", &["b", "c", ME]);
        registry.state("a", &old);
        assert_eq!(registry.text("c"), Verdict::default());

        let mut now = old.clone();
        now.take_out("a", "c");
        registry.state("a", &now);
        // They write, so they may not have heard: told that, and no more.
        let told = registry.text("c");
        assert_eq!(told.refused, Some(Refusal::Out));
        assert!(sent(&told).is_out("c"));
        assert_eq!(sent(&told).people.len(), 1);
        // Nor does their state count, whatever it says.
        let mut theirs = old.clone();
        theirs.set_name("c", Some("Mine".into())).unwrap();
        assert_eq!(registry.state("c", &theirs), Verdict::refused(Refusal::Out, None));
        // A member's copy from before: c stays out, and they are told.
        let verdict = registry.state("b", &old);
        assert_eq!((verdict.refused, verdict.joined.as_deref()), (None, None));
        assert!(sent(&verdict).is_out("c"));
        assert_eq!(registry.who(ROOM, &["a", "b", "c"]), [true, true, false]);
        assert!(!registry.holds_target(ROOM, "c"));
    }

    #[test]
    fn someone_not_named_may_try_again_and_learns_nothing() {
        let registry = RoomRegistry::default();
        let state = made(ROOM, "a", &["b", ME]);
        registry.state("a", &state);
        assert_eq!(registry.text("x"), Verdict::refused(Refusal::NotYet, None));
        // Nor can they write themselves in.
        let forged = made(ROOM, "x", &[ME]);
        assert_eq!(registry.state("x", &forged).refused, Some(Refusal::NotYet));
        assert_eq!(registry.who(ROOM, &["a", "x"]), [true, false]);
    }

    #[test]
    fn a_group_the_holder_has_not_heard_of_is_asked_for_only_of_someone_it_admits() {
        let registry = RoomRegistry::default();
        let said = |admitted, state| Said {
            group: ROOM,
            sender: "a",
            state,
            digest: Some("0123456789abcdef"),
            admitted,
        };
        // Without the holder's ticket: neither asked nor believed.
        let state = made(ROOM, "a", &["b", ME]);
        for state in [None, Some(&state)] {
            assert_eq!(
                registry.judge(ME, &said(false, state)),
                Verdict::refused(Refusal::NotYet, None)
            );
        }
        // With it: an empty state, which differs from theirs, so they send it.
        let asked = registry.judge(ME, &said(true, None));
        assert_eq!(asked.refused, Some(Refusal::NotYet));
        assert_eq!(sent(&asked), empty(ROOM));
        assert!(!registry.is_member(ROOM, "a"));
        assert!(registry.state("a", &state).joined.is_some());
        // Once in, a member needs no ticket to change the group.
        let mut next = state.clone();
        next.take_out("b", "a");
        let from_b = Said {
            sender: "b",
            ..said(false, Some(&next))
        };
        assert_eq!(registry.judge(ME, &from_b).refused, None);
        assert_eq!(registry.who(ROOM, &["a", "b"]), [false, true]);
    }

    #[test]
    fn the_agent_taken_out_stays_out_until_it_is_added_again() {
        let registry = RoomRegistry::default();
        let old = made(ROOM, "a", &["b", ME]);
        registry.state("a", &old);
        let mut out = old.clone();
        out.take_out("a", ME);
        assert_eq!(registry.state("a", &out), Verdict::default());
        assert!(!registry.is_member(ROOM, "a") && !registry.is_room(Some(ROOM)));

        // b has not heard: their old state brings nobody back, and they are
        // told only that the agent is out.
        let verdict = registry.state("b", &old);
        assert_eq!((verdict.refused, verdict.joined.as_deref()), (None, None));
        let told = sent(&verdict);
        assert_eq!(told.people.keys().collect::<Vec<_>>(), [ME]);
        let mut theirs = old.clone();
        theirs.merge(&told, u64::MAX);
        assert_eq!(theirs, out, "all b was missing");
        assert_eq!(registry.text("a").refused, Some(Refusal::NotYet));

        let mut again = out.clone();
        again.put_in("b", ME, Card::default()).unwrap();
        assert_eq!(
            registry.state("a", &again).joined.as_deref(),
            Some("You were added to the group \"Weekend\" (2 other members).")
        );
        assert_eq!(registry.who(ROOM, &["a", "b"]), [true, true]);
        // The same state once more is not being added once more.
        assert_eq!(registry.state("b", &again), Verdict::default());
    }

    #[test]
    fn the_agent_leaves_when_whoever_added_it_is_out_unheard() {
        let registry = RoomRegistry::default();
        let mut shared = made(ROOM, "a", &["b", ME]);
        shared.take_out("b", ME);
        // a adds the agent back while b takes a out.
        let (mut theirs, mut others) = (shared.clone(), shared);
        theirs.put_in("a", ME, Card::default()).unwrap();
        others.take_out("b", "a");
        assert!(registry.state("a", &theirs).joined.is_some());
        registry.state("b", &others);
        assert!(!registry.is_member(ROOM, "b"));
        assert!(sent(&registry.state("a", &theirs)).is_out(ME));
    }

    #[test]
    fn a_room_from_before_group_state_is_joined_without_a_turn() {
        let registry = RoomRegistry::default();
        let members = ["a", "b", ME].map(|id| (id.to_owned(), Card::default()));
        let state = GroupState::seeded(ROOM, Some("Old".into()), Default::default(), members);
        assert_eq!(registry.state("a", &state), Verdict::default());
        assert!(registry.is_member(ROOM, "b"));
    }

    #[test]
    fn copies_that_differ_are_answered_once_a_minute_and_never_twice_for_the_same_two() {
        let registry = RoomRegistry::default();
        let state = made(ROOM, "a", &["b", ME]);
        registry.state("a", &state);
        let start = Instant::now();
        let digest = registry.digest(Some(ROOM)).unwrap();
        assert_eq!(registry.text_at("a", Some(&digest), start).answer, None, "the same");
        assert_eq!(sent(&registry.text_at("a", Some("other"), start)), state);
        // Another member is another matter.
        assert!(registry.text_at("b", Some("other"), start).answer.is_some());
        let soon = start + Duration::from_secs(30);
        assert_eq!(registry.text_at("a", Some("another"), soon).answer, None);
        let later = start + ANSWER_EVERY;
        assert_eq!(
            registry.text_at("a", Some("other"), later).answer,
            None,
            "the same two copies"
        );
        assert!(registry.text_at("a", Some("another"), later).answer.is_some());
        // It did not arrive: it may go again.
        registry.unanswered(ROOM, "a");
        assert!(registry.text_at("a", Some("another"), later).answer.is_some());
    }

    #[test]
    fn what_a_sender_can_grow_is_bounded() {
        let registry = RoomRegistry::default();
        let id = |n: usize| format!("r_{n:032x}");
        let start = Instant::now();
        // One of b's, then more of a's than a may have.
        registry.state("b", &made(&id(0), "b", &[ME]));
        for n in 1..=MAX_GROUPS_PER_ADDER + 3 {
            let state = made(&id(n), "a", &[ME]);
            let said = Said {
                group: &state.id,
                sender: "a",
                state: Some(&state),
                digest: None,
                admitted: true,
            };
            registry.judge_at(ME, &said, start, n as u64);
        }
        assert!(registry.is_member(&id(0), "b"), "nobody else's goes");
        assert_eq!(registry.groups().all.len(), 1 + MAX_GROUPS_PER_ADDER);
        assert!(!registry.is_member(&id(3), "a") && registry.is_member(&id(4), "a"));

        // Messages in groups nobody has heard of.
        let ask = |sender: &str, n: usize, now: Instant| {
            let group = id(1000 + n);
            let said = Said {
                group: &group,
                sender,
                state: None,
                digest: None,
                admitted: true,
            };
            registry.judge_at(ME, &said, now, 1).answer.is_some()
        };
        let asked = (0..100).filter(|n| ask("x", *n, start)).count();
        assert_eq!(asked, MAX_ANSWERS_PER_SENDER);
        assert!(ask("x", 100, start + ANSWER_EVERY), "a minute later again");
        for n in 0..MAX_ANSWERED + 5 {
            assert!(ask(&format!("peer-{n}"), 0, start + ANSWER_EVERY));
        }
        let groups = registry.groups();
        assert_eq!(groups.answered.len(), MAX_ANSWERED);
        assert!(groups.answered.values().all(|of| of.len() <= MAX_ANSWERS_PER_SENDER));
    }

    #[test]
    fn the_groups_the_agent_is_out_of_are_bounded_too() {
        let registry = RoomRegistry::default();
        for n in 0..MAX_LEFT + 2 {
            let state = made(&format!("r_{n:032x}"), "a", &[ME]);
            registry.state("a", &state);
            let mut out = state;
            out.take_out("a", ME);
            registry.state("a", &out);
        }
        assert_eq!(registry.groups().all.len(), MAX_LEFT);
        // About a group it never was in, nothing is kept.
        let other = made(&ROOM.replace('0', "f"), "a", &["b"]);
        assert_eq!(registry.state("a", &other), Verdict::default());
        assert!(!registry.groups().all.contains_key(&other.id));
    }

    #[test]
    fn only_a_group_state_makes_a_sender_a_member() {
        let registry = RoomRegistry::default();
        // Writing under a conversation, even with others in it, joins nothing.
        registry.observe("room", "peer-a");
        registry.observe("room", "stranger");
        assert!(registry.is_room(Some("room")));
        assert!(!registry.is_member("room", "stranger"));
        assert_eq!(registry.digest(Some("room")), None);
        for id in [
            "room",
            "r_1",
            "r_0000000000000000000000000000000G",
            "../../00000000000000000000000001",
        ] {
            assert!(!is_group(id), "{id}");
        }
    }

    #[test]
    fn groups_survive_a_restart_and_a_bad_file_is_asked_for_again() {
        let home = temp_home("restart");
        std::fs::write(home.join("rooms.json"), "{}").unwrap();
        let load = || {
            let registry = RoomRegistry::default();
            registry.load(&home, ME);
            registry
        };
        let left = "r_00000000000000000000000000000002";
        let old = made(left, "a", &[ME]);
        {
            let first = load();
            first.state("a", &made(ROOM, "a", &["b", ME]));
            first.state("a", &old);
            let mut out = old.clone();
            out.take_out("a", ME);
            first.state("a", &out);
        }
        assert!(!home.join("rooms.json").exists(), "the lists of older builds go");
        let file = home.join(GROUPS_DIR).join(format!("{ROOM}.json"));
        let mode = std::fs::metadata(&file).unwrap().permissions();
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777, 0o600);

        let second = load();
        assert_eq!(second.who(ROOM, &["a", "b", "x"]), [true, true, false]);
        assert_eq!(second.state("a", &old).joined, None, "still out");

        // Another build's file, a broken one and another identity's.
        let saved = std::fs::read_to_string(&file).unwrap();
        for bad in [
            saved.replace("\"version\":1", "\"version\":99"),
            "not json".into(),
            saved.replace(ME, "other"),
        ] {
            assert_ne!(bad, saved);
            std::fs::write(&file, bad).unwrap();
            let registry = load();
            assert!(!registry.is_member(ROOM, "a"));
            assert!(!file.exists());
            assert_eq!(sent(&registry.text("a")), empty(ROOM));
        }
        let _ = std::fs::remove_dir_all(home);
    }
}

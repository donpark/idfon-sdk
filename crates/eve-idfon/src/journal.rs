//! Inbound turns survive a restart. The holder writes each turn to disk,
//! synced, before the sender gets its ack, sends it to Eve until the bridge
//! reports that Eve took it (`turn.ack`), and replays the ones still open at
//! the next start. Eve drops a repeat by its delivery idempotency key, so a
//! resend never doubles a turn.
//!
//! Two stores in the holder's home:
//!
//! - `turns-open/`: one file per open turn (the frame, with the message text),
//!   deleted as soon as Eve takes it. Message text rests on disk only while a
//!   turn is open, in line with the agents' run retention (`agents/README.md`).
//! - `turns.jsonl`: the reply target of every journaled turn (peer, endpoint,
//!   conversation; no text), so a reply Eve sends after a restart (a recovered
//!   run) still reaches its peer. JSON lines, `turn` and `forget`; rewritten
//!   at open and when it has grown well past what it holds. Each target
//!   carries its turn's admit time (`at_ms`) and is forgotten
//!   [`MAX_TARGET_AGE`] after it (at open and by [`Journal::expire_targets`]),
//!   except a room member's latest target: a room's reply goes to every
//!   member's latest turn, so it is held while the room's roster lists the
//!   member, and for a room with no roster until a later turn of theirs or
//!   the target cap replaces it (`rooms::RoomRegistry::holds_target`). The
//!   cap evicts held targets last.
//!
//! Both are the holder's alone: `turns-open/` is 0700 and every file 0600.
//!
//! An open turn is not kept forever. Each carries the time the holder
//! admitted it (`received_at_ms`); one older than [`MAX_TURN_AGE`] is dropped
//! at open and at its next resend instead of reaching the agent as new (a
//! "call me in 5 minutes" answered the next day), and a turn is sent at most
//! [`MAX_SENDS`] times per run. A file an older build wrote has no stamp: the
//! first open after the update stamps it from the file's modification time
//! (written when the turn arrived) and drops it if that is too old.

use std::{
    collections::{HashMap, VecDeque},
    fs::{File, OpenOptions, Permissions},
    io::{BufRead, BufReader, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{IpcFrame, ReplyTarget};

/// The part of a reply target that outlives the process. Targets of a live
/// call carry a channel into the call and are never journaled.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedTarget {
    pub peer_id: String,
    pub endpoint_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub a2a_depth: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace: Option<String>,
}

impl SavedTarget {
    pub fn to_target(&self) -> ReplyTarget {
        ReplyTarget {
            peer_id: self.peer_id.clone(),
            endpoint_id: self.endpoint_id.clone(),
            conversation: self.conversation.clone(),
            a2a_depth: self.a2a_depth,
            live_commentary: None,
            live_only: false,
            trace: self.trace.clone(),
            call_id: None,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Entry {
    Turn {
        key: String,
        target: SavedTarget,
        /// When the holder admitted the turn (Unix ms). 0: written by a build
        /// before targets aged, healed at open.
        #[serde(default)]
        at_ms: u64,
    },
    Forget {
        key: String,
    },
}

/// Which logic wrote a `turns-open/` file. 1: the frame carries
/// `received_at_ms` and the age and send limits apply. A file without it
/// (0) came from an older build and is healed at open; one from a newer
/// build is dropped (it may mean something this build does not know).
const OPEN_TURN_VERSION: u32 = 1;
/// The oldest an open turn may be and still reach the agent.
pub const MAX_TURN_AGE: Duration = Duration::from_secs(60 * 60);
/// Sends of one turn per run (about an hour of backoff); a restart replays
/// it once more if it is still young enough.
pub const MAX_SENDS: u32 = 60;
/// A stamp further in the future than this is not trusted (a clock that
/// jumped back): unknown is not fresh.
const MAX_CLOCK_SKEW: Duration = Duration::from_secs(5 * 60);
/// How long a journaled reply target outlives its turn. A reply comes within
/// the run; a room member's latest target, which a room reply still uses
/// however long ago they wrote, is held past it (see the module docs).
pub const MAX_TARGET_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// One open turn's file in `turns-open/`.
#[derive(Serialize, Deserialize)]
struct OpenTurn {
    #[serde(default)]
    version: u32,
    key: String,
    frame: IpcFrame,
}

/// When the holder admitted the turn (Unix ms).
fn received_at(frame: &IpcFrame) -> Option<u64> {
    match frame {
        IpcFrame::TurnIn { received_at_ms, .. } => *received_at_ms,
        _ => None,
    }
}

fn stamp(frame: &mut IpcFrame, at_ms: u64) {
    if let IpcFrame::TurnIn { received_at_ms, .. } = frame {
        *received_at_ms = Some(at_ms);
    }
}

/// Why a stamp no longer counts, or `None` while it does.
fn stale(received_at_ms: u64, now_ms: u64) -> Option<&'static str> {
    stale_after(received_at_ms, now_ms, MAX_TURN_AGE)
}

/// Why a stamp is no longer within `max_age` of `now_ms`, or `None`.
fn stale_after(at_ms: u64, now_ms: u64, max_age: Duration) -> Option<&'static str> {
    if at_ms > now_ms.saturating_add(MAX_CLOCK_SKEW.as_millis() as u64) {
        Some("stamped in the future")
    } else if now_ms.saturating_sub(at_ms) > max_age.as_millis() as u64 {
        Some("too old")
    } else {
        None
    }
}

fn wall_ms() -> u64 {
    crate::now_ms()
}

/// A file's modification time (Unix ms): when an older build wrote the turn.
fn modified_ms(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).and_then(|meta| meta.modified()).ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
}

/// When an unacknowledged turn is sent again: 10 s after the first send, then
/// 20, 40, and every 60 s.
fn backoff(attempts: u32) -> Duration {
    Duration::from_secs((5u64 << attempts.min(4)).min(60))
}

pub struct Journal {
    log_path: PathBuf,
    log: File,
    open_dir: PathBuf,
    /// Journaled target keys, oldest first: the eviction order.
    order: VecDeque<String>,
    targets: HashMap<String, SavedTarget>,
    /// Each target's turn admit time (Unix ms), for [`MAX_TARGET_AGE`].
    admitted: HashMap<String, u64>,
    /// Turns Eve has not taken yet.
    pending: HashMap<String, IpcFrame>,
    /// Per pending turn: sends so far and when to send it again.
    due: HashMap<String, (u32, Instant)>,
    /// Log entries appended since the last rewrite.
    appended: usize,
    /// Whether a member's latest target in a conversation is held past
    /// [`MAX_TARGET_AGE`] (`rooms::holds_target` outside tests).
    holds: fn(&str, &str) -> bool,
}

impl Journal {
    /// Opens (or creates) the journal in `home`. Every open turn young
    /// enough is due at once, so the first [`Journal::due`] replays it; older
    /// ones are dropped (see the module docs).
    pub fn open(home: &Path) -> Result<Self> {
        Self::open_at(home, wall_ms(), crate::rooms::holds_target)
    }

    fn open_at(home: &Path, now_ms: u64, holds: fn(&str, &str) -> bool) -> Result<Self> {
        std::fs::create_dir_all(home).with_context(|| format!("create holder home {}", home.display()))?;
        let log_path = home.join("turns.jsonl");
        let open_dir = home.join("turns-open");
        // Open turns hold message text: owner only, also for a directory an
        // older holder made with default modes.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&open_dir)
            .and_then(|()| std::fs::set_permissions(&open_dir, Permissions::from_mode(0o700)))
            .with_context(|| format!("create {}", open_dir.display()))?;

        let mut order = VecDeque::new();
        let mut targets = HashMap::new();
        let mut admitted = HashMap::new();
        if let Ok(file) = File::open(&log_path) {
            // Bytes: a line torn inside a character is no text, and reading
            // it as one ended the journal there.
            for line in BufReader::new(file).split(b'\n') {
                let Ok(line) = line else { break };
                // A torn line (a crash, or a full disk, mid-write) is skipped.
                let Ok(entry) = serde_json::from_slice::<Entry>(&line) else {
                    continue;
                };
                match entry {
                    Entry::Turn { key, target, at_ms } => {
                        admitted.insert(key.clone(), at_ms);
                        if targets.insert(key.clone(), target).is_none() {
                            order.push_back(key);
                        }
                    }
                    Entry::Forget { key } => {
                        targets.remove(&key);
                        admitted.remove(&key);
                        order.retain(|existing| existing != &key);
                    }
                }
            }
        }
        let mut pending = HashMap::new();
        let (mut healed, mut dropped) = (0usize, 0usize);
        for entry in std::fs::read_dir(&open_dir)?.flatten() {
            let path = entry.path();
            // A file that does not parse was never fully written (written to a
            // temp name and renamed), so its turn was never acknowledged.
            let Some(mut open) = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<OpenTurn>(&bytes).ok())
                .filter(|open| targets.contains_key(&open.key))
            else {
                let _ = std::fs::remove_file(&path);
                continue;
            };
            // An older build's file has no stamp: the file was written when
            // the turn arrived, so its modification time stands in.
            let mut stamped = false;
            let at = match (open.version, received_at(&open.frame)) {
                (OPEN_TURN_VERSION, Some(at)) => Some(at),
                (0, _) => {
                    stamped = true;
                    modified_ms(&path)
                }
                _ => None,
            };
            let why = match at {
                None if open.version > OPEN_TURN_VERSION => Some("written by a newer build"),
                None => Some("no readable age"),
                Some(at) => stale(at, now_ms),
            };
            if let Some(why) = why {
                tracing::warn!(
                    target: "idfon.holder",
                    message_id = %open.key,
                    age_s = at.map(|at| now_ms.saturating_sub(at) / 1000),
                    reason = why,
                    "open turn dropped at start instead of replayed"
                );
                dropped += 1;
                let _ = std::fs::remove_file(&path);
                continue;
            }
            if stamped {
                // Healed on disk: from here the file is current.
                stamp(&mut open.frame, at.unwrap_or(now_ms));
                open.version = OPEN_TURN_VERSION;
                healed += 1;
                if let Err(error) = Self::write_open(&path, &open) {
                    tracing::warn!(target: "idfon.holder", error = %error, "open turn restamp failed");
                }
            }
            pending.insert(open.key, open.frame);
        }
        if healed + dropped > 0 {
            tracing::info!(
                target: "idfon.holder",
                replayed = pending.len(),
                stamped_from_file_time = healed,
                dropped,
                max_age_s = MAX_TURN_AGE.as_secs(),
                "turn journal healed at start"
            );
        }
        // Reply targets: one an older build wrote has no admit time. It may
        // route a reply Eve is about to send, so it gets one full window from
        // now (an open turn's own stamp when it has one), written back by the
        // rewrite below; after that it ages like any other.
        let mut unstamped = 0usize;
        for key in &order {
            let at = admitted.entry(key.clone()).or_insert(0);
            if *at == 0 {
                *at = pending.get(key).and_then(received_at).unwrap_or(now_ms);
                unstamped += 1;
            }
        }
        let now = Instant::now();
        let due = pending.keys().map(|key| (key.clone(), (0, now))).collect();
        let mut journal = Self {
            log: Self::open_append(&log_path)?,
            log_path,
            open_dir,
            order,
            targets,
            admitted,
            pending,
            due,
            appended: 0,
            holds,
        };
        let expired = journal.drop_aged_targets(now_ms);
        if unstamped + expired.len() > 0 {
            tracing::info!(
                target: "idfon.holder",
                stamped_now = unstamped,
                expired = expired.len(),
                kept = journal.order.len(),
                max_age_s = MAX_TARGET_AGE.as_secs(),
                "reply targets healed at start"
            );
        }
        journal.rewrite()?;
        Ok(journal)
    }

    /// The keys of held targets: each room member's latest target in its
    /// conversation, while `holds` says so.
    fn held(&self) -> std::collections::HashSet<String> {
        let mut seen = std::collections::HashSet::new();
        let mut held = std::collections::HashSet::new();
        for key in self.order.iter().rev() {
            let target = &self.targets[key];
            let Some(conversation) = target.conversation.as_deref() else {
                continue;
            };
            if seen.insert((conversation, target.peer_id.as_str())) && (self.holds)(conversation, &target.peer_id) {
                held.insert(key.clone());
            }
        }
        held
    }

    /// Removes, in memory only, every target past [`MAX_TARGET_AGE`] (or
    /// stamped in the future) whose turn Eve already took, and returns their
    /// keys. An open turn keeps its target: its own age limit ends it first.
    /// A held target (see [`Self::held`]) is kept.
    fn drop_aged_targets(&mut self, now_ms: u64) -> Vec<String> {
        let held = self.held();
        let expired: Vec<String> = self
            .order
            .iter()
            .filter(|key| !self.pending.contains_key(*key) && !held.contains(*key))
            .filter(|key| {
                let at = self.admitted.get(*key).copied().unwrap_or(0);
                stale_after(at, now_ms, MAX_TARGET_AGE).is_some()
            })
            .cloned()
            .collect();
        for key in &expired {
            self.targets.remove(key);
            self.admitted.remove(key);
        }
        if !expired.is_empty() {
            self.order.retain(|key| self.targets.contains_key(key));
        }
        expired
    }

    /// Forgets every reply target past [`MAX_TARGET_AGE`] and returns their
    /// keys, for the caller to drop from its reply map. The holder calls it
    /// every minute.
    pub fn expire_targets(&mut self, now_ms: u64) -> Vec<String> {
        let expired = self.drop_aged_targets(now_ms);
        if !expired.is_empty() {
            if let Err(error) = self.rewrite() {
                // Only costs the aged targets coming back at the next open,
                // which drops them again.
                tracing::warn!(target: "idfon.holder", error = %error, "journal rewrite failed");
            }
        }
        expired
    }

    fn open_append(path: &Path) -> Result<File> {
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("open turn journal {}", path.display()))
    }

    /// A fresh owner-only file at `path` (a temp file left by a crash is
    /// truncated and its mode reset).
    fn create_private(path: &Path) -> Result<File> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("create {}", path.display()))?;
        file.set_permissions(Permissions::from_mode(0o600))?;
        Ok(file)
    }

    /// The open-turn file for `key`: named by hash, since the key carries a
    /// sender-chosen message id.
    fn open_file(&self, key: &str) -> PathBuf {
        self.open_dir
            .join(format!("{}.json", blake3::hash(key.as_bytes()).to_hex()))
    }

    /// Writes only the targets the journal holds now, then swaps it in.
    fn rewrite(&mut self) -> Result<()> {
        let temp = self.log_path.with_extension("jsonl.tmp");
        {
            let mut out = Self::create_private(&temp)?;
            for key in &self.order {
                let entry = Entry::Turn {
                    key: key.clone(),
                    target: self.targets[key].clone(),
                    at_ms: self.admitted.get(key).copied().unwrap_or(0),
                };
                writeln!(out, "{}", serde_json::to_string(&entry)?)?;
            }
            out.sync_all()?;
        }
        std::fs::rename(&temp, &self.log_path).with_context(|| format!("replace {}", self.log_path.display()))?;
        self.log = Self::open_append(&self.log_path)?;
        self.appended = 0;
        Ok(())
    }

    fn append(&mut self, entry: &Entry) -> Result<()> {
        let mut line = serde_json::to_string(entry)?;
        line.push('\n');
        let end = self.log.metadata()?.len();
        if let Err(error) = self.log.write_all(line.as_bytes()) {
            // Part of it is there (a full disk): the next entry would be
            // written onto its end, and lost with it.
            let _ = self.log.set_len(end);
            return Err(error.into());
        }
        self.log.sync_data()?;
        self.appended += 1;
        if self.appended > 2048 + 2 * self.order.len() {
            self.rewrite()?;
        }
        Ok(())
    }

    /// Writes an open-turn file through a temp name, synced.
    fn write_open(path: &Path, open: &OpenTurn) -> Result<()> {
        let temp = path.with_extension("tmp");
        {
            let mut out = Self::create_private(&temp)?;
            out.write_all(&serde_json::to_vec(open)?)?;
            out.sync_all()?;
        }
        std::fs::rename(&temp, path).with_context(|| format!("replace {}", path.display()))
    }

    /// Records a turn the holder is about to send, before its sender is
    /// acknowledged. The caller sends it once; resends come from [`Self::due`].
    /// A frame without `received_at_ms` is stamped now.
    pub fn record_turn(&mut self, key: &str, target: SavedTarget, mut frame: IpcFrame) -> Result<()> {
        if received_at(&frame).is_none() {
            stamp(&mut frame, wall_ms());
        }
        let path = self.open_file(key);
        let temp = path.with_extension("tmp");
        {
            let mut out = Self::create_private(&temp)?;
            out.write_all(&serde_json::to_vec(&OpenTurn {
                version: OPEN_TURN_VERSION,
                key: key.to_owned(),
                frame: frame.clone(),
            })?)?;
            out.sync_all()?;
        }
        let at_ms = received_at(&frame).unwrap_or_else(wall_ms);
        if !self.targets.contains_key(key) {
            self.append(&Entry::Turn {
                key: key.to_owned(),
                target: target.clone(),
                at_ms,
            })?;
            self.order.push_back(key.to_owned());
        }
        std::fs::rename(&temp, &path).with_context(|| format!("replace {}", path.display()))?;
        self.targets.insert(key.to_owned(), target);
        self.admitted.entry(key.to_owned()).or_insert(at_ms);
        self.pending.insert(key.to_owned(), frame);
        self.due.insert(key.to_owned(), (1, Instant::now() + backoff(1)));
        Ok(())
    }

    /// Eve took the turn (or refused it for good): stop sending it and delete
    /// its text from disk.
    pub fn delivered(&mut self, key: &str) -> Result<()> {
        self.due.remove(key);
        if self.pending.remove(key).is_none() {
            return Ok(());
        }
        let path = self.open_file(key);
        std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))
    }

    /// Drops a target (and its turn, if still open).
    pub fn forget(&mut self, key: &str) -> Result<()> {
        self.delivered(key)?;
        self.admitted.remove(key);
        if self.targets.remove(key).is_none() {
            return Ok(());
        }
        self.order.retain(|existing| existing != key);
        self.append(&Entry::Forget { key: key.to_owned() })
    }

    /// Drops the oldest target whose turn Eve already took, a held one only
    /// when no other is left, and returns its key; `None` when every
    /// journaled turn is still open.
    pub fn evict_oldest(&mut self) -> Option<String> {
        let held = self.held();
        let index = self
            .order
            .iter()
            .position(|key| !self.pending.contains_key(key) && !held.contains(key))
            .or_else(|| self.order.iter().position(|key| !self.pending.contains_key(key)))?;
        let key = self.order.remove(index)?;
        self.targets.remove(&key);
        self.admitted.remove(&key);
        if let Err(error) = self.append(&Entry::Forget { key: key.clone() }) {
            // Only costs a stale target coming back at the next open.
            tracing::warn!(target: "idfon.holder", error = %error, "journal forget failed");
        }
        Some(key)
    }

    /// Open turns whose resend time has come, each scheduled for its next
    /// resend. The caller sends them. A turn past [`MAX_TURN_AGE`] (wall
    /// clock `now_ms`) or already sent [`MAX_SENDS`] times is dropped here,
    /// so a turn Eve never takes stops being sent.
    pub fn due(&mut self, now: Instant, now_ms: u64) -> Vec<IpcFrame> {
        let mut frames = Vec::new();
        let mut expired = Vec::new();
        for (key, (attempts, at)) in &mut self.due {
            if *at > now {
                continue;
            }
            let Some(frame) = self.pending.get(key) else {
                continue;
            };
            let why = match received_at(frame) {
                Some(received) => stale(received, now_ms),
                None => Some("no age"),
            }
            .or((*attempts >= MAX_SENDS).then_some("sent too many times"));
            if let Some(why) = why {
                expired.push((key.clone(), *attempts, received_at(frame), why));
                continue;
            }
            *attempts += 1;
            *at = now + backoff(*attempts);
            frames.push(frame.clone());
        }
        for (key, attempts, received, why) in expired {
            tracing::warn!(
                target: "idfon.holder",
                message_id = %key,
                sends = attempts,
                age_s = received.map(|at| now_ms.saturating_sub(at) / 1000),
                reason = why,
                "open turn dropped: the agent never took it"
            );
            if let Err(error) = self.delivered(&key) {
                tracing::warn!(target: "idfon.holder", error = %error, "open turn drop failed");
            }
        }
        frames
    }

    /// Journaled targets, oldest first, to seed the holder's reply map.
    pub fn targets(&self) -> impl Iterator<Item = (&String, &SavedTarget)> {
        self.order.iter().map(|key| (key, &self.targets[key]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("eve-idfon-journal-{name}-{}-{nanos}", std::process::id()))
    }

    fn target(peer: &str) -> SavedTarget {
        SavedTarget {
            peer_id: peer.into(),
            endpoint_id: format!("{peer}-endpoint"),
            conversation: None,
            a2a_depth: Some(1),
            trace: None,
        }
    }

    fn turn(key: &str) -> IpcFrame {
        IpcFrame::TurnIn {
            message_id: key.into(),
            peer_id: "peer".into(),
            endpoint_id: "endpoint".into(),
            idempotency_key: format!("idem-{key}"),
            conversation: None,
            room: false,
            text: format!("secret text {key}"),
            blob_ticket: None,
            size_bytes: None,
            a2a_depth: None,
            capabilities: None,
            source: None,
            trace: None,
            context: None,
            received_at_ms: None,
        }
    }

    fn keys(frames: &[IpcFrame]) -> Vec<String> {
        let mut keys: Vec<String> = frames
            .iter()
            .map(|frame| match frame {
                IpcFrame::TurnIn { message_id, .. } => message_id.clone(),
                _ => panic!("not a turn"),
            })
            .collect();
        keys.sort();
        keys
    }

    /// Every file under `home`, concatenated.
    fn disk_text(home: &Path) -> String {
        let mut text = std::fs::read_to_string(home.join("turns.jsonl")).unwrap_or_default();
        for entry in std::fs::read_dir(home.join("turns-open")).unwrap().flatten() {
            text.push_str(&std::fs::read_to_string(entry.path()).unwrap());
        }
        text
    }

    #[test]
    fn a_turn_eve_has_not_taken_is_replayed_after_a_restart() {
        let home = temp_home("replay");
        {
            let mut journal = Journal::open(&home).unwrap();
            journal.record_turn("a", target("p1"), turn("a")).unwrap();
            journal.record_turn("b", target("p2"), turn("b")).unwrap();
            journal.delivered("a").unwrap();
        }
        let mut journal = Journal::open(&home).unwrap();
        assert_eq!(keys(&journal.due(Instant::now(), wall_ms())), vec!["b".to_string()]);
        // Both targets survive, so a reply to either still routes.
        let targets: Vec<_> = journal
            .targets()
            .map(|(key, saved)| (key.clone(), saved.clone()))
            .collect();
        assert_eq!(targets, vec![("a".into(), target("p1")), ("b".into(), target("p2"))]);
    }

    #[test]
    fn message_text_leaves_the_disk_once_eve_takes_the_turn() {
        let home = temp_home("text");
        let mut journal = Journal::open(&home).unwrap();
        journal.record_turn("a", target("p"), turn("a")).unwrap();
        assert!(disk_text(&home).contains("secret text a"));
        journal.delivered("a").unwrap();
        assert!(!disk_text(&home).contains("secret text"));
    }

    #[test]
    fn an_open_turn_is_resent_with_backoff_until_delivered() {
        let home = temp_home("backoff");
        let mut journal = Journal::open(&home).unwrap();
        let start = Instant::now();
        journal.record_turn("a", target("p"), turn("a")).unwrap();
        // Sent once by the caller: nothing due before the first backoff.
        assert!(journal.due(start, wall_ms()).is_empty());
        assert_eq!(
            keys(&journal.due(start + Duration::from_secs(11), wall_ms())),
            vec!["a".to_string()]
        );
        assert!(journal.due(start + Duration::from_secs(12), wall_ms()).is_empty());
        assert_eq!(
            keys(&journal.due(start + Duration::from_secs(32), wall_ms())),
            vec!["a".to_string()]
        );
        journal.delivered("a").unwrap();
        assert!(journal.due(start + Duration::from_secs(600), wall_ms()).is_empty());
    }

    #[test]
    fn eviction_skips_open_turns_and_forgets_across_restarts() {
        let home = temp_home("evict");
        {
            let mut journal = Journal::open(&home).unwrap();
            journal.record_turn("old-open", target("p1"), turn("old-open")).unwrap();
            journal.record_turn("old-done", target("p2"), turn("old-done")).unwrap();
            journal.record_turn("new", target("p3"), turn("new")).unwrap();
            journal.delivered("old-done").unwrap();
            journal.delivered("new").unwrap();
            assert_eq!(journal.evict_oldest().as_deref(), Some("old-done"));
            journal.forget("new").unwrap();
            assert_eq!(journal.evict_oldest(), None);
        }
        let mut journal = Journal::open(&home).unwrap();
        let targets: Vec<_> = journal.targets().map(|(key, _)| key.clone()).collect();
        assert_eq!(targets, vec!["old-open".to_string()]);
        assert_eq!(
            keys(&journal.due(Instant::now(), wall_ms())),
            vec!["old-open".to_string()]
        );
    }

    #[test]
    fn journal_files_are_owner_only() {
        let home = temp_home("modes");
        std::fs::create_dir_all(home.join("turns-open")).unwrap();
        std::fs::set_permissions(home.join("turns-open"), Permissions::from_mode(0o755)).unwrap();
        let mut journal = Journal::open(&home).unwrap();
        journal.record_turn("a", target("p"), turn("a")).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&home.join("turns-open")), 0o700);
        assert_eq!(mode(&home.join("turns.jsonl")), 0o600);
        let open: Vec<PathBuf> = std::fs::read_dir(home.join("turns-open"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(open.len(), 1);
        assert_eq!(mode(&open[0]), 0o600);
    }

    #[test]
    fn a_torn_write_is_skipped() {
        let home = temp_home("torn");
        {
            let mut journal = Journal::open(&home).unwrap();
            journal.record_turn("a", target("p"), turn("a")).unwrap();
        }
        OpenOptions::new()
            .append(true)
            .open(home.join("turns.jsonl"))
            .unwrap()
            .write_all(b"{\"op\":\"turn\",\"key\":\"b\",\"tar")
            .unwrap();
        std::fs::write(home.join("turns-open").join("partial.json"), b"{\"key\":\"b\",").unwrap();
        let mut journal = Journal::open(&home).unwrap();
        assert_eq!(keys(&journal.due(Instant::now(), wall_ms())), vec!["a".to_string()]);
        assert!(!home.join("turns-open").join("partial.json").exists());
    }

    fn turn_at(key: &str, received_at_ms: u64) -> IpcFrame {
        let mut frame = turn(key);
        stamp(&mut frame, received_at_ms);
        frame
    }

    const HOUR_MS: u64 = 60 * 60 * 1000;

    #[test]
    fn a_turn_past_its_age_is_dropped_at_start_not_replayed() {
        let home = temp_home("stale");
        let now = wall_ms();
        {
            let mut journal = Journal::open(&home).unwrap();
            // Yesterday's "call me in 5 minutes", left open by a down agent.
            journal
                .record_turn("old", target("p1"), turn_at("old", now - 24 * HOUR_MS))
                .unwrap();
            journal
                .record_turn("young", target("p2"), turn_at("young", now - 60_000))
                .unwrap();
            // A clock that jumped back must not make a turn look fresh forever.
            journal
                .record_turn("future", target("p3"), turn_at("future", now + HOUR_MS))
                .unwrap();
        }
        let mut journal = Journal::open(&home).unwrap();
        assert_eq!(keys(&journal.due(Instant::now(), now)), vec!["young".to_string()]);
        assert_eq!(std::fs::read_dir(home.join("turns-open")).unwrap().count(), 1);
        assert!(!disk_text(&home).contains("secret text old"));
        // The old turn's reply target stays (a reply Eve already started still
        // routes); the future-stamped one's age is unknown, so it goes.
        assert_eq!(target_keys(&journal), vec!["old".to_string(), "young".to_string()]);
    }

    #[test]
    fn an_unstamped_turn_from_an_older_build_is_healed_from_its_file_time() {
        let home = temp_home("legacy");
        {
            let mut journal = Journal::open(&home).unwrap();
            journal.record_turn("old", target("p1"), turn("old")).unwrap();
            journal.record_turn("recent", target("p2"), turn("recent")).unwrap();
        }
        // Rewrite both files the way an older build wrote them: no version,
        // no stamp. The old one's file time is two hours back.
        let now = wall_ms();
        for entry in std::fs::read_dir(home.join("turns-open")).unwrap().flatten() {
            let path = entry.path();
            let mut open: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            open.as_object_mut().unwrap().remove("version");
            open["frame"].as_object_mut().unwrap().remove("received_at_ms");
            std::fs::write(&path, serde_json::to_vec(&open).unwrap()).unwrap();
            if open["key"] == "old" {
                let back = std::time::SystemTime::now() - Duration::from_secs(2 * 60 * 60);
                File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(back)
                    .unwrap();
            }
        }
        let mut journal = Journal::open(&home).unwrap();
        let frames = journal.due(Instant::now(), now);
        assert_eq!(keys(&frames), vec!["recent".to_string()]);
        // The survivor now carries its stamp and the current version, on disk too.
        let stamped = received_at(&frames[0]).expect("stamped from the file time");
        assert!(now.abs_diff(stamped) < 60_000, "{now} vs {stamped}");
        let files: Vec<PathBuf> = std::fs::read_dir(home.join("turns-open"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1);
        let open: OpenTurn = serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
        assert_eq!(open.version, OPEN_TURN_VERSION);
        assert_eq!(received_at(&open.frame), Some(stamped));
    }

    #[test]
    fn a_file_from_a_newer_build_is_not_replayed() {
        let home = temp_home("newer");
        {
            let mut journal = Journal::open(&home).unwrap();
            journal.record_turn("a", target("p"), turn("a")).unwrap();
        }
        for entry in std::fs::read_dir(home.join("turns-open")).unwrap().flatten() {
            let mut open: serde_json::Value = serde_json::from_slice(&std::fs::read(entry.path()).unwrap()).unwrap();
            open["version"] = (OPEN_TURN_VERSION + 1).into();
            std::fs::write(entry.path(), serde_json::to_vec(&open).unwrap()).unwrap();
        }
        let mut journal = Journal::open(&home).unwrap();
        assert!(journal.due(Instant::now(), wall_ms()).is_empty());
    }

    #[test]
    fn resends_stop_at_the_send_cap_and_the_age_limit() {
        let home = temp_home("caps");
        let mut journal = Journal::open(&home).unwrap();
        let start = Instant::now();
        let now = wall_ms();
        journal
            .record_turn("capped", target("p1"), turn_at("capped", now))
            .unwrap();
        // The caller sent it once; MAX_SENDS - 1 resends follow, then none.
        let mut resends = 0;
        for minute in 1..=3 * MAX_SENDS as u64 {
            let at = start + Duration::from_secs(60 * minute);
            // Wall time held still: only the send cap can stop it.
            resends += journal.due(at, now).len();
        }
        assert_eq!(resends, MAX_SENDS as usize - 1);
        assert!(!disk_text(&home).contains("secret text capped"));

        journal.record_turn("aged", target("p2"), turn_at("aged", now)).unwrap();
        let later = start + Duration::from_secs(3600 * 5);
        assert_eq!(
            keys(&journal.due(later, now + 30 * 60 * 1000)),
            vec!["aged".to_string()]
        );
        assert!(journal
            .due(later + Duration::from_secs(120), now + HOUR_MS + 60_000)
            .is_empty());
        assert!(!disk_text(&home).contains("secret text aged"));
    }

    fn target_keys(journal: &Journal) -> Vec<String> {
        journal.targets().map(|(key, _)| key.clone()).collect()
    }

    #[test]
    fn a_reply_target_ages_out_unless_its_turn_is_still_open() {
        let home = temp_home("target-age");
        let now = wall_ms();
        let max = MAX_TARGET_AGE.as_millis() as u64;
        {
            let mut journal = Journal::open(&home).unwrap();
            journal
                .record_turn("old", target("p1"), turn_at("old", now - max - HOUR_MS))
                .unwrap();
            journal.delivered("old").unwrap();
            journal
                .record_turn("recent", target("p2"), turn_at("recent", now - HOUR_MS))
                .unwrap();
            journal.delivered("recent").unwrap();
            // Eve has not taken this one yet: its target stays while it is open.
            journal
                .record_turn("open", target("p3"), turn_at("open", now - max - HOUR_MS))
                .unwrap();
            assert_eq!(journal.expire_targets(now), vec!["old".to_string()]);
            assert_eq!(target_keys(&journal), vec!["recent".to_string(), "open".to_string()]);
        }
        // At the next open the stale open turn is dropped, and its target with it.
        let mut journal = Journal::open(&home).unwrap();
        assert_eq!(target_keys(&journal), vec!["recent".to_string()]);
        assert!(!std::fs::read_to_string(home.join("turns.jsonl"))
            .unwrap()
            .contains("p1"));
        // A week on, the recent one goes too.
        assert_eq!(journal.expire_targets(now + max), vec!["recent".to_string()]);
        assert_eq!(journal.targets().count(), 0);
        drop(journal);
        assert_eq!(Journal::open(&home).unwrap().targets().count(), 0);
    }

    /// As a roster listing the holder and `silent` (and `chatty`) would.
    fn roster_lists(conversation: &str, peer: &str) -> bool {
        conversation == "room" && (peer == "silent" || peer == "chatty")
    }

    fn room_target(peer: &str) -> SavedTarget {
        SavedTarget {
            conversation: Some("room".into()),
            ..target(peer)
        }
    }

    #[test]
    fn a_room_members_latest_target_is_held_while_the_roster_lists_them() {
        let home = temp_home("target-held");
        let now = wall_ms();
        let old = now - MAX_TARGET_AGE.as_millis() as u64 - HOUR_MS;
        let mut journal = Journal::open_at(&home, now, roster_lists).unwrap();
        for (key, peer, at) in [
            ("silent-1", "silent", old),
            ("chatty-1", "chatty", old),
            ("chatty-2", "chatty", now - HOUR_MS),
            ("gone-1", "gone", old),
        ] {
            journal.record_turn(key, room_target(peer), turn_at(key, at)).unwrap();
            journal.delivered(key).unwrap();
        }
        // A 1:1 target of the same peer is not held.
        journal
            .record_turn("silent-dm", target("silent"), turn_at("silent-dm", old))
            .unwrap();
        journal.delivered("silent-dm").unwrap();
        // The silent member's only turn is held however old; the chatty one's
        // older turn is superseded and the one the roster dropped ages out.
        let mut expired = journal.expire_targets(now);
        expired.sort();
        assert_eq!(expired, ["chatty-1", "gone-1", "silent-dm"]);
        assert_eq!(target_keys(&journal), ["silent-1", "chatty-2"]);
        // Held across a restart too.
        drop(journal);
        let mut journal = Journal::open_at(&home, now, roster_lists).unwrap();
        assert_eq!(target_keys(&journal), ["silent-1", "chatty-2"]);
        // The cap takes the unheld oldest first, a held one only when no other is left.
        journal
            .record_turn("other", target("p9"), turn_at("other", now))
            .unwrap();
        journal.delivered("other").unwrap();
        assert_eq!(journal.evict_oldest().as_deref(), Some("other"));
        assert_eq!(journal.evict_oldest().as_deref(), Some("silent-1"));
        // With no roster saying otherwise (the default), a room target is held.
        drop(journal);
        let journal = Journal::open_at(&home, now + 30 * 24 * HOUR_MS, |_, _| true).unwrap();
        assert_eq!(target_keys(&journal), ["chatty-2"]);
    }

    #[test]
    fn a_torn_line_takes_no_later_turn_with_it() {
        let home = temp_home("torn");
        std::fs::create_dir_all(&home).unwrap();
        let entry = |key: &str| {
            let entry = serde_json::json!({"op": "turn", "key": key, "target": target("p1"), "at_ms": wall_ms()});
            format!("{entry}\n").into_bytes()
        };
        // Torn inside a character of a name.
        let torn = b"{\"op\":\"turn\",\"key\":\"caf\xc3\n".to_vec();
        std::fs::write(home.join("turns.jsonl"), [entry("one"), torn, entry("two")].concat()).unwrap();
        assert_eq!(target_keys(&Journal::open(&home).unwrap()), ["one", "two"]);
    }

    #[test]
    fn an_unstamped_target_from_an_older_build_gets_one_window_and_a_future_one_is_dropped() {
        let home = temp_home("target-legacy");
        std::fs::create_dir_all(&home).unwrap();
        let now = wall_ms();
        let legacy = serde_json::json!({"op": "turn", "key": "legacy", "target": target("p1")});
        let future = serde_json::json!({
            "op": "turn", "key": "future", "target": target("p2"), "at_ms": now + 24 * HOUR_MS,
        });
        std::fs::write(home.join("turns.jsonl"), format!("{legacy}\n{future}\n")).unwrap();
        let mut journal = Journal::open(&home).unwrap();
        assert_eq!(target_keys(&journal), vec!["legacy".to_string()]);
        // Healed on disk: the rewrite stamped it with the open's time.
        let line = std::fs::read_to_string(home.join("turns.jsonl")).unwrap();
        let entry: serde_json::Value = serde_json::from_str(line.lines().next().unwrap()).unwrap();
        let stamped = entry["at_ms"].as_u64().unwrap();
        assert!(stamped.abs_diff(now) < 60_000, "{stamped} vs {now}");
        assert!(journal.expire_targets(now + HOUR_MS).is_empty());
        assert_eq!(
            journal.expire_targets(stamped + MAX_TARGET_AGE.as_millis() as u64 + 1),
            vec!["legacy".to_string()]
        );
    }
}

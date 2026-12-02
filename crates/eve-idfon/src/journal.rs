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
//!   at open and when it has grown well past what it holds.
//!
//! Both are the holder's alone: `turns-open/` is 0700 and every file 0600.

use std::{
    collections::{HashMap, VecDeque},
    fs::{File, OpenOptions, Permissions},
    io::{BufRead, BufReader, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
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
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Entry {
    Turn { key: String, target: SavedTarget },
    Forget { key: String },
}

/// One open turn's file in `turns-open/`.
#[derive(Serialize, Deserialize)]
struct OpenTurn {
    key: String,
    frame: IpcFrame,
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
    /// Turns Eve has not taken yet.
    pending: HashMap<String, IpcFrame>,
    /// Per pending turn: sends so far and when to send it again.
    due: HashMap<String, (u32, Instant)>,
    /// Log entries appended since the last rewrite.
    appended: usize,
}

impl Journal {
    /// Opens (or creates) the journal in `home`. Every open turn is due at
    /// once, so the first [`Journal::due`] replays it.
    pub fn open(home: &Path) -> Result<Self> {
        std::fs::create_dir_all(home)
            .with_context(|| format!("create holder home {}", home.display()))?;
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
        if let Ok(file) = File::open(&log_path) {
            for line in BufReader::new(file).lines() {
                let Ok(line) = line else { break };
                // A torn last line (a crash mid-write) is skipped.
                let Ok(entry) = serde_json::from_str::<Entry>(&line) else {
                    continue;
                };
                match entry {
                    Entry::Turn { key, target } => {
                        if targets.insert(key.clone(), target).is_none() {
                            order.push_back(key);
                        }
                    }
                    Entry::Forget { key } => {
                        targets.remove(&key);
                        order.retain(|existing| existing != &key);
                    }
                }
            }
        }
        let mut pending = HashMap::new();
        for entry in std::fs::read_dir(&open_dir)?.flatten() {
            let path = entry.path();
            // A file that does not parse was never fully written (written to a
            // temp name and renamed), so its turn was never acknowledged.
            match std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<OpenTurn>(&bytes).ok())
            {
                Some(open) if targets.contains_key(&open.key) => {
                    pending.insert(open.key, open.frame);
                }
                _ => {
                    let _ = std::fs::remove_file(&path);
                }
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
            pending,
            due,
            appended: 0,
        };
        journal.rewrite()?;
        Ok(journal)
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
                };
                writeln!(out, "{}", serde_json::to_string(&entry)?)?;
            }
            out.sync_all()?;
        }
        std::fs::rename(&temp, &self.log_path)
            .with_context(|| format!("replace {}", self.log_path.display()))?;
        self.log = Self::open_append(&self.log_path)?;
        self.appended = 0;
        Ok(())
    }

    fn append(&mut self, entry: &Entry) -> Result<()> {
        let mut line = serde_json::to_string(entry)?;
        line.push('\n');
        self.log.write_all(line.as_bytes())?;
        self.log.sync_data()?;
        self.appended += 1;
        if self.appended > 2048 + 2 * self.order.len() {
            self.rewrite()?;
        }
        Ok(())
    }

    /// Records a turn the holder is about to send, before its sender is
    /// acknowledged. The caller sends it once; resends come from [`Self::due`].
    pub fn record_turn(&mut self, key: &str, target: SavedTarget, frame: IpcFrame) -> Result<()> {
        let path = self.open_file(key);
        let temp = path.with_extension("tmp");
        {
            let mut out = Self::create_private(&temp)?;
            out.write_all(&serde_json::to_vec(&OpenTurn {
                key: key.to_owned(),
                frame: frame.clone(),
            })?)?;
            out.sync_all()?;
        }
        if !self.targets.contains_key(key) {
            self.append(&Entry::Turn {
                key: key.to_owned(),
                target: target.clone(),
            })?;
            self.order.push_back(key.to_owned());
        }
        std::fs::rename(&temp, &path).with_context(|| format!("replace {}", path.display()))?;
        self.targets.insert(key.to_owned(), target);
        self.pending.insert(key.to_owned(), frame);
        self.due
            .insert(key.to_owned(), (1, Instant::now() + backoff(1)));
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
        if self.targets.remove(key).is_none() {
            return Ok(());
        }
        self.order.retain(|existing| existing != key);
        self.append(&Entry::Forget { key: key.to_owned() })
    }

    /// Drops the oldest target whose turn Eve already took, and returns its
    /// key; `None` when every journaled turn is still open.
    pub fn evict_oldest(&mut self) -> Option<String> {
        let index = self
            .order
            .iter()
            .position(|key| !self.pending.contains_key(key))?;
        let key = self.order.remove(index)?;
        self.targets.remove(&key);
        if let Err(error) = self.append(&Entry::Forget { key: key.clone() }) {
            // Only costs a stale target coming back at the next open.
            tracing::warn!(target: "idfon.holder", error = %error, "journal forget failed");
        }
        Some(key)
    }

    /// Open turns whose resend time has come, each scheduled for its next
    /// resend. The caller sends them.
    pub fn due(&mut self, now: Instant) -> Vec<IpcFrame> {
        let mut frames = Vec::new();
        for (key, (attempts, at)) in &mut self.due {
            if *at > now {
                continue;
            }
            let Some(frame) = self.pending.get(key) else {
                continue;
            };
            *attempts += 1;
            *at = now + backoff(*attempts);
            frames.push(frame.clone());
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
        std::env::temp_dir().join(format!(
            "eve-idfon-journal-{name}-{}-{nanos}",
            std::process::id()
        ))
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
            text: format!("secret text {key}"),
            blob_ticket: None,
            size_bytes: None,
            a2a_depth: None,
            capabilities: None,
            source: None,
            trace: None,
            context: None,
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
        assert_eq!(keys(&journal.due(Instant::now())), vec!["b".to_string()]);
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
        assert!(journal.due(start).is_empty());
        assert_eq!(keys(&journal.due(start + Duration::from_secs(11))), vec!["a".to_string()]);
        assert!(journal.due(start + Duration::from_secs(12)).is_empty());
        assert_eq!(keys(&journal.due(start + Duration::from_secs(32))), vec!["a".to_string()]);
        journal.delivered("a").unwrap();
        assert!(journal.due(start + Duration::from_secs(600)).is_empty());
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
        assert_eq!(keys(&journal.due(Instant::now())), vec!["old-open".to_string()]);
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
        assert_eq!(keys(&journal.due(Instant::now())), vec!["a".to_string()]);
        assert!(!home.join("turns-open").join("partial.json").exists());
    }
}

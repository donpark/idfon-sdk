//! Durable holder-side voice-record buffer, keyed by the 1:1 peer address.
//!
//! P0 of the voice side-channel (`docs/voice-side-channel.md`): a live call's
//! transcripts and hangup summary land here instead of triggering Eve turns.
//! The Eve extension fetches and drains them at a turn boundary as a user-role
//! dynamic instruction, so the orchestrator sees the call context without any
//! caller/agent utterance becoming a turn.
//!
//! Records are structurally encoded (a fixed `speaker` enum, escaped JSON when
//! rendered into instructions) so a transcript cannot forge a speaker label.
//! The store keeps every record (audit copy); `drain` moves a cursor, so Eve
//! history is the model's view of the append-only log.
//!
//! Conversation text stays in memory: the on-disk copy keeps each record's
//! kind, speaker, ids, timings and counts, with `text` replaced by its length
//! (`text_chars`). Records still undrained when the holder restarts reach Eve
//! without their text.
//!
//! Nothing here is kept for good: a drain drops the text it handed Eve, text
//! nobody drained goes after [`MAX_TEXT_AGE`], and a peer with no record in
//! [`MAX_PEER_IDLE`] is dropped from memory and disk. The store sweeps when it
//! opens (healing files earlier runs left) and then hourly as it is used.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

/// Cap per peer; trims the oldest records once exceeded (the drained cursor is
/// advanced past them). ponytail: bounded file, raise if long audit retention
/// is ever required.
const MAX_RECORDS_PER_PEER: usize = 2000;
/// Undrained text older than this leaves memory; its record stays, and
/// reaches Eve without text as after a restart.
pub const MAX_TEXT_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// A peer with no record this recent is dropped: its log, its text and its
/// file.
pub const MAX_PEER_IDLE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How often use of the store sweeps it.
const SWEEP_EVERY: Duration = Duration::from_secs(60 * 60);
/// A record stamped further in the future than this has no readable age.
const MAX_CLOCK_SKEW: Duration = Duration::from_secs(5 * 60);

/// Whether `at_ms` is older than `max_age` at `now_ms`, or from the future.
fn aged(at_ms: u64, now_ms: u64, max_age: Duration) -> bool {
    at_ms > now_ms.saturating_add(MAX_CLOCK_SKEW.as_millis() as u64)
        || now_ms.saturating_sub(at_ms) > max_age.as_millis() as u64
}

/// One durable record: a final transcript line or a hangup summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceRecord {
    pub seq: u64,
    /// "transcript" | "call_summary".
    pub kind: String,
    /// "caller" | "agent" for transcripts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    /// In memory only; the on-disk copy carries `text_chars` instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Length of `text` in chars, set on the on-disk copy in place of the text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_chars: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// Set on a `playback_truncated` record: the message the user heard part of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg_id: Option<String>,
    /// Duration in seconds, set on a call summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<u64>,
    /// Transcript lines in the summarized call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_count: Option<u64>,
    pub at_ms: u64,
}

impl VoiceRecord {
    pub fn transcript(call_id: &str, speaker: &str, text: &str) -> Self {
        Self {
            seq: 0,
            kind: "transcript".into(),
            speaker: Some(speaker.into()),
            text: Some(text.into()),
            text_chars: None,
            call_id: Some(call_id.into()),
            msg_id: None,
            duration_seconds: None,
            turn_count: None,
            at_ms: now_ms(),
        }
    }

    pub fn call_summary(call_id: &str, duration_seconds: u64, turn_count: u64) -> Self {
        Self {
            seq: 0,
            kind: "call_summary".into(),
            speaker: None,
            text: None,
            text_chars: None,
            call_id: Some(call_id.into()),
            msg_id: None,
            duration_seconds: Some(duration_seconds),
            turn_count: Some(turn_count),
            at_ms: now_ms(),
        }
    }

    /// What the user heard before a barge-in cancelled playback (F6/P4).
    /// The client sends this as a `playback.truncated` event; the holder wires
    /// it into the record buffer when the barge-in sender lands.
    #[allow(dead_code)]
    pub fn playback_truncated(call_id: &str, msg_id: &str, heard_until: &str) -> Self {
        Self {
            seq: 0,
            kind: "playback_truncated".into(),
            speaker: Some("agent".into()),
            text: Some(heard_until.into()),
            text_chars: None,
            call_id: Some(call_id.into()),
            msg_id: Some(msg_id.into()),
            duration_seconds: None,
            turn_count: None,
            at_ms: now_ms(),
        }
    }

    /// The on-disk form: the conversation text replaced by its length.
    fn without_text(&self) -> Self {
        let mut record = self.clone();
        if let Some(text) = record.text.take() {
            record.text_chars = Some(text.chars().count() as u64);
        }
        record
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// What one sweep dropped.
#[derive(Debug, Default, PartialEq)]
struct Swept {
    texts: usize,
    peers: usize,
    unreadable: usize,
}

#[derive(Default, Serialize, Deserialize)]
struct PeerLog {
    #[serde(default)]
    next_seq: u64,
    /// First sequence number still returned by a drain.
    #[serde(default)]
    drained_upto: u64,
    /// Last turn id that drained this peer; replays return nothing.
    #[serde(default)]
    last_drained_turn: String,
    #[serde(default)]
    records: Vec<VoiceRecord>,
}

impl PeerLog {
    /// When the newest record was written (0 with none).
    fn newest_ms(&self) -> u64 {
        self.records.iter().map(|record| record.at_ms).max().unwrap_or(0)
    }
}

/// File-backed record buffer. One JSON file per peer.
pub struct RecordStore {
    root: PathBuf,
    // carried-state: scope=contact, ends=a drain drops the text it returns, undrained text expires after MAX_TEXT_AGE, and a peer with no record in MAX_PEER_IDLE is dropped with its file (sweep, at open and hourly)
    peers: Mutex<HashMap<String, PeerLog>>,
    /// When the store last swept (Unix ms).
    swept_at_ms: AtomicU64,
}

impl RecordStore {
    /// Opens the store at `root` and sweeps it: files an earlier run left for
    /// idle peers, or that do not parse, are removed (and logged).
    pub fn open(root: PathBuf) -> Self {
        let store = Self {
            root,
            peers: Mutex::new(HashMap::new()),
            swept_at_ms: AtomicU64::new(0),
        };
        store.sweep(now_ms());
        store
    }

    /// Drops what has aged (see the module docs) at `now_ms`, in memory and
    /// on disk.
    fn sweep(&self, now_ms: u64) -> Swept {
        let mut peers = self.peers.lock().expect("record store poisoned");
        self.sweep_locked(&mut peers, now_ms)
    }

    fn sweep_locked(&self, peers: &mut HashMap<String, PeerLog>, now_ms: u64) -> Swept {
        self.swept_at_ms.store(now_ms, Ordering::Relaxed);
        let mut swept = Swept::default();
        let mut idle = Vec::new();
        for (peer_id, log) in peers.iter_mut() {
            if aged(log.newest_ms(), now_ms, MAX_PEER_IDLE) {
                idle.push(peer_id.clone());
                continue;
            }
            // In memory only: the file never holds text.
            for record in &mut log.records {
                if record.text.is_some() && aged(record.at_ms, now_ms, MAX_TEXT_AGE) {
                    *record = record.without_text();
                    swept.texts += 1;
                }
            }
        }
        for peer_id in idle {
            peers.remove(&peer_id);
            let _ = std::fs::remove_file(self.file(&peer_id));
            swept.peers += 1;
        }
        // Files of peers not loaded this run: an earlier run's leftovers.
        let loaded: HashSet<PathBuf> = peers.keys().map(|peer_id| self.file(peer_id)).collect();
        if let Ok(entries) = std::fs::read_dir(&self.root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_none_or(|ext| ext != "json") || loaded.contains(&path) {
                    continue;
                }
                match std::fs::read(&path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<PeerLog>(&bytes).ok())
                {
                    None => {
                        let _ = std::fs::remove_file(&path);
                        swept.unreadable += 1;
                    }
                    Some(log) if aged(log.newest_ms(), now_ms, MAX_PEER_IDLE) => {
                        let _ = std::fs::remove_file(&path);
                        swept.peers += 1;
                    }
                    Some(_) => {}
                }
            }
        }
        if swept != Swept::default() {
            tracing::info!(
                target: "idfon.holder",
                texts_dropped = swept.texts,
                idle_peers_dropped = swept.peers,
                unreadable_files_dropped = swept.unreadable,
                "voice records swept"
            );
        }
        swept
    }

    fn file(&self, peer_id: &str) -> PathBuf {
        // Endpoint ids are ASCII and filesystem-safe; encode defensively.
        let safe: String = peer_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.root.join(format!("{safe}.json"))
    }

    fn with_peer<T>(&self, peer_id: &str, f: impl FnOnce(&mut PeerLog) -> T) -> T {
        let mut peers = self.peers.lock().expect("record store poisoned");
        let now = now_ms();
        if now.saturating_sub(self.swept_at_ms.load(Ordering::Relaxed)) >= SWEEP_EVERY.as_millis() as u64 {
            self.sweep_locked(&mut peers, now);
        }
        let log = peers.entry(peer_id.to_string()).or_insert_with(|| {
            std::fs::read_to_string(self.file(peer_id))
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_default()
        });
        let result = f(log);
        if let Err(error) = self.persist(peer_id, log) {
            tracing::warn!(target: "idfon.holder", peer_id = %peer_id, error = %error, "voice record persist failed");
        }
        result
    }

    fn persist(&self, peer_id: &str, log: &PeerLog) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        let on_disk = PeerLog {
            next_seq: log.next_seq,
            drained_upto: log.drained_upto,
            last_drained_turn: log.last_drained_turn.clone(),
            records: log.records.iter().map(VoiceRecord::without_text).collect(),
        };
        let bytes = serde_json::to_vec(&on_disk)?;
        std::fs::write(self.file(peer_id), bytes)
    }

    /// Append a record, assigning its sequence number.
    pub fn append(&self, peer_id: &str, mut record: VoiceRecord) {
        self.with_peer(peer_id, |log| {
            record.seq = log.next_seq;
            log.next_seq += 1;
            log.records.push(record);
            if log.records.len() > MAX_RECORDS_PER_PEER {
                let drop = log.records.len() - MAX_RECORDS_PER_PEER;
                log.records.drain(..drop);
                log.drained_upto = log.drained_upto.max(log.records.first().map(|r| r.seq).unwrap_or(0));
            }
        });
    }

    /// Return records appended since the last drain and advance the cursor.
    /// Idempotent per `turn_id`: replaying the same turn yields nothing.
    pub fn drain(&self, peer_id: &str, turn_id: &str) -> Vec<VoiceRecord> {
        self.with_peer(peer_id, |log| {
            if !turn_id.is_empty() && log.last_drained_turn == turn_id {
                return Vec::new();
            }
            let drained: Vec<VoiceRecord> = log
                .records
                .iter()
                .filter(|record| record.seq >= log.drained_upto)
                .cloned()
                .collect();
            log.drained_upto = log.next_seq;
            log.last_drained_turn = turn_id.to_string();
            // Eve has the text now; nothing returns it again.
            for record in &mut log.records {
                if record.text.is_some() {
                    *record = record.without_text();
                }
            }
            drained
        })
    }
}

/// The process-wide store used by the holder runtime.
pub fn store() -> &'static RecordStore {
    // carried-state: scope=process, ends=process exit; one store per holder process, its root read from the environment once (its per-peer logs are annotated on RecordStore::peers)
    static STORE: OnceLock<RecordStore> = OnceLock::new();
    STORE.get_or_init(|| RecordStore::open(default_root()))
}

fn default_root() -> PathBuf {
    if let Some(root) = std::env::var_os("IDFON_VOICE_RECORDS_DIR") {
        return PathBuf::from(root);
    }
    if let Some(home) = std::env::var_os("EVE_VOICE_HOME") {
        return PathBuf::from(home).join("voice-records");
    }
    if std::env::var_os("HOME").is_some() || std::env::var_os("IDFON_HOME").is_some() {
        return idfon_config::paths::home().join("eve-voice-records");
    }
    std::env::temp_dir().join("idfon-eve-voice-records")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (RecordStore, PathBuf) {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "idfon-records-test-{}-{}-{}",
            std::process::id(),
            now_ms(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        ));
        (RecordStore::open(dir.clone()), dir)
    }

    #[test]
    fn drain_is_idempotent_per_turn_and_persists() {
        let (store, dir) = temp_store();
        store.append("peer-a", VoiceRecord::transcript("call-1", "caller", "hi"));
        store.append("peer-a", VoiceRecord::transcript("call-1", "agent", "hello"));
        store.append("peer-a", VoiceRecord::call_summary("call-1", 12, 2));

        let first = store.drain("peer-a", "turn-1");
        assert_eq!(first.len(), 3);
        assert_eq!(first[0].speaker.as_deref(), Some("caller"));
        assert_eq!(first[2].kind, "call_summary");
        // Replaying the same turn must not re-emit records.
        assert!(store.drain("peer-a", "turn-1").is_empty());

        // Records survive a restart; a new turn drains what was appended after.
        store.append("peer-a", VoiceRecord::transcript("call-2", "caller", "again"));
        drop(store);
        let reopened = RecordStore::open(dir.clone());
        let second = reopened.drain("peer-a", "turn-2");
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].call_id.as_deref(), Some("call-2"));
        assert_eq!(second[0].speaker.as_deref(), Some("caller"));
        // The text stayed in memory; the file kept only its length.
        assert_eq!(second[0].text, None);
        assert_eq!(second[0].text_chars, Some(5));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn text_is_drained_from_memory_but_never_written() {
        let (store, dir) = temp_store();
        store.append(
            "peer-c",
            VoiceRecord::transcript("call-1", "caller", "what is on my calendar"),
        );
        store.append(
            "peer-c",
            VoiceRecord::playback_truncated("call-1", "msg-1", "You have two"),
        );
        let raw = std::fs::read_to_string(store.file("peer-c")).expect("record file");
        assert!(!raw.contains("calendar") && !raw.contains("You have two"));
        assert!(raw.contains("\"text_chars\":22") && raw.contains("\"text_chars\":12"));
        // The live drain still hands Eve the text.
        let drained = store.drain("peer-c", "turn-1");
        assert_eq!(drained[0].text.as_deref(), Some("what is on my calendar"));
        assert_eq!(drained[0].text_chars, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn playback_truncation_record_serializes_heard_text() {
        let record = VoiceRecord::playback_truncated("call-1", "msg-1", "Two plus two");
        assert_eq!(record.kind, "playback_truncated");
        assert_eq!(record.msg_id.as_deref(), Some("msg-1"));
        assert_eq!(record.text.as_deref(), Some("Two plus two"));
        assert_eq!(record.speaker.as_deref(), Some("agent"));
    }

    #[test]
    fn empty_turn_id_never_dedupes() {
        let (store, dir) = temp_store();
        store.append("peer-b", VoiceRecord::transcript("call-1", "caller", "one"));
        assert_eq!(store.drain("peer-b", "").len(), 1);
        store.append("peer-b", VoiceRecord::transcript("call-1", "agent", "two"));
        assert_eq!(store.drain("peer-b", "").len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    const DAY_MS: u64 = 24 * 60 * 60 * 1000;

    fn record_at(text: &str, at_ms: u64) -> VoiceRecord {
        let mut record = VoiceRecord::transcript("call-1", "caller", text);
        record.at_ms = at_ms;
        record
    }

    #[test]
    fn a_drain_drops_the_text_it_handed_eve() {
        let (store, dir) = temp_store();
        store.append("peer-d", VoiceRecord::transcript("call-1", "caller", "private words"));
        assert_eq!(
            store.drain("peer-d", "turn-1")[0].text.as_deref(),
            Some("private words")
        );
        let peers = store.peers.lock().unwrap();
        let kept = &peers["peer-d"].records[0];
        assert_eq!((kept.text.as_deref(), kept.text_chars), (None, Some(13)));
        drop(peers);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn idle_peers_and_old_undrained_text_age_out() {
        let (store, dir) = temp_store();
        let now = now_ms();
        let idle_ms = MAX_PEER_IDLE.as_millis() as u64;
        store.append("peer-idle", record_at("long ago", now - idle_ms - DAY_MS));
        store.append("peer-quiet", record_at("yesterday's call", now - 2 * DAY_MS));
        store.append("peer-busy", record_at("just now", now));
        assert!(store.file("peer-idle").exists());
        let swept = store.sweep(now);
        assert_eq!(
            swept,
            Swept {
                texts: 1,
                peers: 1,
                unreadable: 0
            }
        );
        // The idle peer is gone from memory and disk.
        assert!(!store.file("peer-idle").exists());
        assert!(!store.peers.lock().unwrap().contains_key("peer-idle"));
        // The quiet peer keeps its record, without the day-old text.
        let quiet = store.drain("peer-quiet", "turn-1");
        assert_eq!((quiet.len(), quiet[0].text.as_deref()), (1, None));
        assert_eq!(store.drain("peer-busy", "turn-1")[0].text.as_deref(), Some("just now"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn opening_the_store_heals_files_an_earlier_run_left() {
        let (store, dir) = temp_store();
        let now = now_ms();
        let idle_ms = MAX_PEER_IDLE.as_millis() as u64;
        store.append("peer-old", record_at("x", now - idle_ms - DAY_MS));
        store.append("peer-new", record_at("y", now - DAY_MS));
        // A clock that jumped back must not keep a peer forever.
        store.append("peer-future", record_at("z", now + 30 * DAY_MS));
        drop(store);
        std::fs::write(dir.join("torn.json"), b"{\"records\": [").unwrap();
        std::fs::write(dir.join("notes.txt"), b"not ours").unwrap();
        let reopened = RecordStore::open(dir.clone());
        assert!(!reopened.file("peer-old").exists());
        assert!(!reopened.file("peer-future").exists());
        assert!(!dir.join("torn.json").exists());
        assert!(dir.join("notes.txt").exists());
        assert_eq!(reopened.drain("peer-new", "turn-1").len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}

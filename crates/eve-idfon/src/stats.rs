//! Per-agent timing log (`stats.jsonl` next to the holder socket): the input
//! for each agent's idle timeout once agents start on demand (idfon-home
//! `docs/agent-hosting-plan.md`, "Idle timeout per agent"). One JSON line per
//! event:
//!
//! - `first_reply`: a turn accepted to its first reply sent, `cold` for the
//!   first reply since the holder (and its Eve server) started.
//! - `idle_gap`: no turn waiting for a reply, from the last reply to the next
//!   turn.
//!
//! The serve script adds `cold_start` (spawn to listening) for the Eve server.

use std::{
    collections::HashMap,
    fs::OpenOptions,
    io::Write,
    path::PathBuf,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

/// Turns awaiting a first reply are dropped past this many (a turn Eve never
/// answers must not grow the map).
const MAX_WAITING: usize = 4096;

pub struct Stats {
    path: PathBuf,
    waiting: HashMap<String, Instant>,
    last_reply: Option<Instant>,
    replied: bool,
}

impl Stats {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            waiting: HashMap::new(),
            last_reply: None,
            replied: false,
        }
    }

    /// A turn was accepted from a peer.
    pub fn turn(&mut self, key: &str, now: Instant) {
        if self.waiting.is_empty() {
            if let Some(last) = self.last_reply {
                self.write("idle_gap", now.duration_since(last).as_millis(), None);
            }
        }
        if self.waiting.len() >= MAX_WAITING {
            self.waiting.clear();
        }
        self.waiting.insert(key.to_owned(), now);
    }

    /// A reply to the turn `key` went out. Only its first counts.
    pub fn reply(&mut self, key: &str, now: Instant) {
        self.last_reply = Some(now);
        let Some(accepted) = self.waiting.remove(key) else {
            return;
        };
        let cold = !self.replied;
        self.replied = true;
        self.write("first_reply", now.duration_since(accepted).as_millis(), Some(cold));
    }

    fn write(&self, event: &str, ms: u128, cold: Option<bool>) {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis())
            .unwrap_or_default();
        let mut line = serde_json::json!({ "ts_ms": ts_ms, "event": event, "ms": ms });
        if let Some(cold) = cold {
            line["cold"] = cold.into();
        }
        let result = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut file| writeln!(file, "{line}"));
        if let Err(error) = result {
            tracing::debug!(target: "idfon.holder", error = %error, "stats write failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn logs_first_replies_and_idle_gaps() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("eve-idfon-stats-{}-{nanos}.jsonl", std::process::id()));
        let mut stats = Stats::new(path.clone());
        let t0 = Instant::now();
        stats.turn("a", t0);
        stats.reply("a", t0 + Duration::from_millis(1500));
        // A second part of the same reply is not a first reply.
        stats.reply("a", t0 + Duration::from_millis(1600));
        stats.turn("b", t0 + Duration::from_millis(61_600));
        stats.reply("b", t0 + Duration::from_millis(62_000));
        let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let events: Vec<(String, u64, Option<bool>)> = lines
            .iter()
            .map(|line| {
                (
                    line["event"].as_str().unwrap().to_owned(),
                    line["ms"].as_u64().unwrap(),
                    line["cold"].as_bool(),
                )
            })
            .collect();
        assert_eq!(
            events,
            vec![
                ("first_reply".into(), 1500, Some(true)),
                ("idle_gap".into(), 60_000, None),
                ("first_reply".into(), 400, Some(false)),
            ]
        );
        let _ = std::fs::remove_file(path);
    }
}

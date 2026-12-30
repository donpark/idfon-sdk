//! The chat turn backend (`serve --chat-model`): the holder answers each text
//! turn itself through an OpenAI-compatible `/chat/completions` endpoint (AI
//! Gateway by default). No Eve, no Node. For an agent that only talks; one
//! that needs tools, a sandbox, approvals or workflows stays on Eve. It was
//! the separate `idfon-chat-responder` binary on the holder's Unix socket
//! until hosting step 3b (idfon-home `docs/agent-hosting-plan.md`).
//!
//! Like the bridge, it holds the other ends of the holder's two frame
//! channels: `turn.in` in; `turn.ack` and `reply.out` back. Every other
//! frame (status and input events, voice info, acks, errors) and every turn
//! the holder injects itself (`source` set: a live call's utterances or
//! delegations) is not its to answer, and it drops them, as the responder did.
//!
//! History, in `<home>/chat/` (0700): one file per (peer, conversation),
//! named by a blake3 hash of the two (0600, written to a temp file and
//! renamed). A file keeps the last [`HISTORY_TURNS`] finished turns, the
//! window the model sees, plus the turns not answered yet. A turn is acked
//! `accepted` once it is in its file, so the holder's journal stops resending
//! it; from then on the file is this backend's journal: at startup it answers
//! every turn left open, and a resent message id already in the file is acked
//! again and never answered twice.
//!
//! Forgetting (`--chat-forget-after`, off by default): a conversation whose
//! file has gone [`ChatConfig::with_forget_after`]'s limit without a write is
//! forgotten: its file is deleted and it leaves memory, so its next message
//! starts with no context (and a resend of a forgotten message id is a new
//! turn). The file's mtime is the last write: a turn coming in or being
//! answered. [`ChatBackend::open`] deletes stale files, open turns and all
//! (they are stale too); while running, a sweep every quarter of the limit
//! (at most a minute) deletes the rest, and a turn arriving for a stale
//! conversation forgets it first, whether the sweep has run or not. A
//! conversation with an open turn is never forgotten; it is checked again
//! once answered.
//!
//! Turns in one conversation are answered one at a time, in order; different
//! conversations run in parallel. Message text is never logged.

use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};

use crate::{locked, IpcFrame};

/// Finished turns kept per conversation: all the model sees of the past.
pub const HISTORY_TURNS: usize = 12;
const MAX_REPLY_TOKENS: u32 = 500;
pub const DEFAULT_URL: &str = "https://ai-gateway.vercel.sh/v1";
pub const DEFAULT_API_KEY_ENV: &str = "AI_GATEWAY_API_KEY";
const DEFAULT_INSTRUCTIONS: &str = "You are a friendly assistant reached through Idfon, a \
    peer-to-peer messaging and calling app. Reply briefly and plainly.";
const FALLBACK_REPLY: &str = "Sorry, I couldn't answer just now. Please try again in a moment.";
const NON_TEXT_REPLY: &str = "I can only read text messages.";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// A conversation with nothing to answer for this long leaves memory; its
/// history stays on disk.
const IDLE: Duration = Duration::from_secs(300);
/// The longest gap between forgetting sweeps: a stale file outlives its
/// limit by at most this (plus a sweep's own time).
const MAX_SWEEP_EVERY: Duration = Duration::from_secs(60);

/// The model the chat backend calls. The API key comes from an environment
/// variable, never argv.
pub struct ChatConfig {
    model: String,
    /// Without a trailing slash.
    url: String,
    api_key: String,
    instructions: String,
    /// Forget a conversation this long after its last write; `None` keeps
    /// history for good.
    forget_after: Option<Duration>,
}

impl ChatConfig {
    /// From the `--chat-*` flags. Fails closed: no key in `api_key_env`
    /// (default `AI_GATEWAY_API_KEY`), no backend.
    pub fn new(
        model: String,
        instructions_file: Option<&Path>,
        url: Option<String>,
        api_key_env: Option<String>,
    ) -> Result<Self> {
        Self::build(model, instructions_file, url, api_key_env, |name| {
            std::env::var(name).ok()
        })
    }

    fn build(
        model: String,
        instructions_file: Option<&Path>,
        url: Option<String>,
        api_key_env: Option<String>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let api_key_env = api_key_env.unwrap_or_else(|| DEFAULT_API_KEY_ENV.to_owned());
        let api_key = env(&api_key_env)
            .filter(|key| !key.is_empty())
            .ok_or_else(|| anyhow!("--chat-model needs {api_key_env} in the environment"))?;
        let url = url.unwrap_or_else(|| DEFAULT_URL.to_owned());
        reqwest::Url::parse(&url).with_context(|| format!("invalid --chat-url {url}"))?;
        let instructions = match instructions_file {
            Some(path) => fs::read_to_string(path)
                .with_context(|| format!("read {}", path.display()))?
                .trim()
                .to_owned(),
            None => DEFAULT_INSTRUCTIONS.to_owned(),
        };
        Ok(Self {
            model,
            url: url.trim_end_matches('/').to_owned(),
            api_key,
            instructions,
            forget_after: None,
        })
    }

    /// Forget each conversation once it has gone `limit` without a write
    /// (`--chat-forget-after`; see the module doc). `None`, the default,
    /// keeps history for good.
    pub fn with_forget_after(mut self, limit: Option<Duration>) -> Self {
        self.forget_after = limit;
        self
    }
}

/// One turn in a history file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Turn {
    /// Acknowledged, not answered yet.
    Open { id: String, text: String },
    /// Answered by the model: the context later turns get.
    Answered { id: String, text: String, reply: String },
    /// Answered without the model (it failed, or the turn had no text). Kept
    /// by id only, so a resend is not answered again; the model never sees it.
    Closed { id: String },
}

impl Turn {
    fn id(&self) -> &str {
        match self {
            Self::Open { id, .. } | Self::Answered { id, .. } | Self::Closed { id } => id,
        }
    }

    fn is_open(&self) -> bool {
        matches!(self, Self::Open { .. })
    }
}

/// One (peer, conversation)'s file.
#[derive(Debug, Default, Serialize, Deserialize)]
struct History {
    peer_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    conversation: String,
    turns: Vec<Turn>,
}

/// The next turn to answer, with the answered turns before it.
struct Next {
    id: String,
    text: String,
    context: Vec<(String, String)>,
}

impl History {
    fn next(&self) -> Option<Next> {
        let index = self.turns.iter().position(Turn::is_open)?;
        let Turn::Open { id, text } = &self.turns[index] else {
            return None;
        };
        let context = self.turns[..index]
            .iter()
            .filter_map(|turn| match turn {
                Turn::Answered { text, reply, .. } => Some((text.clone(), reply.clone())),
                _ => None,
            })
            .collect();
        Some(Next {
            id: id.clone(),
            text: text.clone(),
            context,
        })
    }

    /// Replaces open turn `id` with its outcome and trims.
    fn finish(&mut self, id: &str, outcome: Turn) {
        if let Some(turn) = self.turns.iter_mut().find(|turn| turn.is_open() && turn.id() == id) {
            *turn = outcome;
        }
        self.trim();
    }

    /// The model sees none of the turns answered so far again. Their ids stay,
    /// and `id`, the message that asked for it, joins them.
    fn start_afresh(&mut self, id: &str) {
        for turn in &mut self.turns {
            if let Turn::Answered { id, .. } = turn {
                *turn = Turn::Closed { id: std::mem::take(id) };
            }
        }
        self.turns.push(Turn::Closed { id: id.to_owned() });
        self.trim();
    }

    /// Drops the oldest finished turns past [`HISTORY_TURNS`].
    fn trim(&mut self) {
        let finished = self.turns.iter().filter(|turn| !turn.is_open()).count();
        let mut excess = finished.saturating_sub(HISTORY_TURNS);
        self.turns.retain(|turn| {
            if excess > 0 && !turn.is_open() {
                excess -= 1;
                false
            } else {
                true
            }
        });
    }
}

/// The app's word that a new session starts (before a call, or by the person):
/// never a turn to answer. Eve's channel clears on the first too (`idfon.ts`).
fn starts_session(text: &str) -> bool {
    let mut lines = text.lines();
    match lines.next() {
        Some("IDFON-SESSION/1") => lines.any(|line| matches!(line, "action=rotate" | "action=clear")),
        Some("IDFON-SESSION-START/1") => true,
        _ => false,
    }
}

/// `<hash>.json` for a (peer, conversation): a hash, since both are
/// sender-chosen. Peer ids hold no `|`.
fn file_name(peer_id: &str, conversation: &str) -> String {
    let key = format!("{peer_id}|{conversation}");
    format!("{}.json", blake3::hash(key.as_bytes()).to_hex())
}

fn read_history(path: &Path) -> Result<History> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
}

/// Written whole to a 0600 temp file, synced, then renamed over the old one.
fn write_history(path: &Path, history: &History) -> Result<()> {
    let temp = path.with_extension("tmp");
    {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options
            .open(&temp)
            .with_context(|| format!("create {}", temp.display()))?;
        owner_only(&file, 0o600)?;
        file.write_all(&serde_json::to_vec(history)?)?;
        file.sync_all()?;
    }
    fs::rename(&temp, path).with_context(|| format!("replace {}", path.display()))
}

/// Whether the file at `path` was last written `limit` or longer ago. Not
/// when it is missing or its mtime is in the future.
fn written_before(path: &Path, limit: Duration) -> bool {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|written| written.elapsed().ok())
        .is_some_and(|age| age >= limit)
}

/// Deletes a forgotten conversation's file. A file that cannot be deleted
/// is still never read back in ([`Chat::conversation`]).
fn delete_history(path: &Path, name: &str) {
    if let Err(error) = fs::remove_file(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(target: "idfon.chat", file = %name, error = %error, "forgotten chat history not deleted");
        }
    }
}

/// How often the running backend looks for conversations to forget.
fn sweep_every(limit: Duration) -> Duration {
    (limit / 4).clamp(Duration::from_millis(10), MAX_SWEEP_EVERY)
}

#[cfg(unix)]
fn owner_only(file: &File, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(mode))
        .context("set owner-only permissions")
}

#[cfg(not(unix))]
fn owner_only(_file: &File, _mode: u32) -> Result<()> {
    Ok(())
}

/// Creates `dir` (and its parents) owner-only, and tightens it if it exists.
fn private_dir(dir: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .with_context(|| format!("create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("restrict {}", dir.display()))?;
    }
    Ok(())
}

/// The chat backend, opened but not started.
pub struct ChatBackend {
    config: ChatConfig,
    dir: PathBuf,
    /// Conversations the last run left a turn open in: (file name, history).
    open: Vec<(String, History)>,
}

impl ChatBackend {
    /// Opens `<home>/chat`, forgets the conversations past `forget_after`,
    /// and finds the turns the last run left open. Before the holder binds
    /// anything, so a bad home fails the start at once.
    pub fn open(config: ChatConfig, home: &Path) -> Result<Self> {
        let dir = home.join("chat");
        private_dir(&dir)?;
        let mut open = Vec::new();
        let mut forgotten = 0;
        for entry in fs::read_dir(&dir)?.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".tmp") {
                // A write that never got renamed in; the old file stands.
                let _ = fs::remove_file(&path);
                continue;
            }
            if !name.ends_with(".json") {
                continue;
            }
            if config.forget_after.is_some_and(|limit| written_before(&path, limit)) {
                delete_history(&path, &name);
                forgotten += 1;
                continue;
            }
            match read_history(&path) {
                Ok(history) if history.turns.iter().any(Turn::is_open) => open.push((name, history)),
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(target: "idfon.chat", file = %name, error = %format!("{error:#}"), "unreadable chat history skipped");
                }
            }
        }
        if forgotten > 0 {
            tracing::info!(target: "idfon.chat", forgotten, "forgot idle chat conversations");
        }
        Ok(Self { config, dir, open })
    }

    /// Starts answering: frames from the holder on `from_holder`, acks and
    /// replies back on `to_holder`, for the life of the process.
    pub fn spawn(self, from_holder: mpsc::Receiver<IpcFrame>, to_holder: mpsc::Sender<IpcFrame>) -> Result<()> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("chat HTTP client")?;
        tracing::info!(
            target: "idfon.chat",
            model = %self.config.model,
            open = self.open.len(),
            forget_after_secs = self.config.forget_after.map(|limit| limit.as_secs()),
            "chat backend ready"
        );
        let chat = Arc::new(Chat {
            config: self.config,
            http,
            dir: self.dir,
            to_holder,
            conversations: Mutex::default(),
        });
        for (name, history) in self.open {
            let mut conversations = locked(&chat.conversations);
            let conversation = chat.start(name.clone(), history);
            conversations.insert(name, conversation);
        }
        if let Some(limit) = chat.config.forget_after {
            tokio::spawn(sweep(Arc::downgrade(&chat), sweep_every(limit)));
        }
        tokio::spawn(Arc::clone(&chat).dispatch(from_holder));
        Ok(())
    }
}

/// Forgets stale conversations every `every`, while the backend lives.
async fn sweep(chat: std::sync::Weak<Chat>, every: Duration) {
    let mut ticks = tokio::time::interval(every);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick is at once, and `open` has just swept.
    ticks.tick().await;
    loop {
        ticks.tick().await;
        let Some(chat) = chat.upgrade() else {
            return;
        };
        chat.sweep();
    }
}

struct Chat {
    config: ChatConfig,
    http: reqwest::Client,
    dir: PathBuf,
    to_holder: mpsc::Sender<IpcFrame>,
    /// Conversations in memory, by file name; each has its own worker.
    // carried-state: scope=session, ends=its worker retires it after IDLE with no open turn (the file is the authority)
    conversations: Mutex<HashMap<String, Arc<Conversation>>>,
}

struct Conversation {
    name: String,
    path: PathBuf,
    state: Mutex<State>,
    /// Rung when a turn is added.
    wake: Notify,
}

struct State {
    history: History,
    /// It left the map (idle, or forgotten) and its worker stops: a turn
    /// goes to a fresh one.
    retired: bool,
}

impl Chat {
    async fn dispatch(self: Arc<Self>, mut from_holder: mpsc::Receiver<IpcFrame>) {
        while let Some(frame) = from_holder.recv().await {
            if let IpcFrame::TurnIn {
                message_id,
                peer_id,
                conversation,
                text,
                source: None,
                received_at_ms,
                ..
            } = frame
            {
                let conversation = conversation.as_deref().unwrap_or("");
                if starts_session(&text) {
                    let status = self.start_afresh(&message_id, &peer_id, conversation);
                    self.ack(message_id, status);
                    continue;
                }
                // A replayed or resent turn says it is late (the journal
                // drops it once it is too old to answer at all).
                let text = match crate::late_turn_note(received_at_ms, crate::now_ms()) {
                    Some(note) => format!("{note}\n\n{text}"),
                    None => text,
                };
                let status = self.admit(&message_id, &peer_id, conversation, text);
                self.ack(message_id, status);
            }
        }
    }

    /// Puts a turn in its history and wakes the conversation's worker.
    /// `accepted` once the turn is on disk (or already was); `failed` leaves
    /// it to the holder's journal to send again.
    fn admit(self: &Arc<Self>, id: &str, peer_id: &str, conversation: &str, text: String) -> &'static str {
        self.record(id, peer_id, conversation, |history| {
            history.turns.push(Turn::Open {
                id: id.to_owned(),
                text,
            });
        })
    }

    /// Starts the conversation afresh ([`starts_session`]); nothing is answered.
    fn start_afresh(self: &Arc<Self>, id: &str, peer_id: &str, conversation: &str) -> &'static str {
        self.record(id, peer_id, conversation, |history| history.start_afresh(id))
    }

    /// Changes a history for message `id`, once, and wakes its worker. The
    /// change holds only if it reached the disk.
    fn record(
        self: &Arc<Self>,
        id: &str,
        peer_id: &str,
        conversation: &str,
        change: impl FnOnce(&mut History),
    ) -> &'static str {
        loop {
            let entry = self.conversation(peer_id, conversation);
            let mut state = locked(&entry.state);
            if state.retired {
                continue;
            }
            if state.history.turns.iter().any(|turn| turn.id() == id) {
                tracing::info!(target: "idfon.chat", message_id = %id, "turn already in history");
                return "accepted";
            }
            let before = state.history.turns.clone();
            change(&mut state.history);
            return match write_history(&entry.path, &state.history) {
                Ok(()) => {
                    drop(state);
                    entry.wake.notify_one();
                    "accepted"
                }
                Err(error) => {
                    state.history.turns = before;
                    tracing::error!(target: "idfon.chat", message_id = %id, error = %format!("{error:#}"), "chat history write failed");
                    "failed"
                }
            };
        }
    }

    /// The conversation in memory, loaded from disk (or new) if it is not.
    /// One past `forget_after` is forgotten first.
    fn conversation(self: &Arc<Self>, peer_id: &str, conversation: &str) -> Arc<Conversation> {
        let name = file_name(peer_id, conversation);
        let mut conversations = locked(&self.conversations);
        let forgotten = self.forget_if_stale(&mut conversations, &name);
        if let Some(existing) = conversations.get(&name) {
            return Arc::clone(existing);
        }
        let path = self.dir.join(&name);
        let saved = if forgotten {
            None
        } else {
            read_history(&path)
                .map_err(|error| {
                    if path.exists() {
                        tracing::warn!(target: "idfon.chat", file = %name, error = %format!("{error:#}"), "unreadable chat history replaced");
                    }
                })
                .ok()
        };
        let history = saved.unwrap_or_else(|| History {
            peer_id: peer_id.to_owned(),
            conversation: conversation.to_owned(),
            turns: Vec::new(),
        });
        let entry = self.start(name.clone(), history);
        conversations.insert(name, Arc::clone(&entry));
        entry
    }

    /// Whether conversation `name`'s file is past `forget_after`.
    fn stale(&self, name: &str) -> bool {
        self.config
            .forget_after
            .is_some_and(|limit| written_before(&self.dir.join(name), limit))
    }

    /// Forgets conversation `name` if it is stale and has no open turn: out
    /// of memory, its worker stopped, its file deleted. The caller holds the
    /// map lock, so nothing loads it meanwhile, and the state lock is held
    /// while checking, so no turn comes in meanwhile.
    fn forget_if_stale(&self, conversations: &mut HashMap<String, Arc<Conversation>>, name: &str) -> bool {
        if let Some(entry) = conversations.get(name).cloned() {
            let mut state = locked(&entry.state);
            if state.history.turns.iter().any(Turn::is_open) || !self.stale(name) {
                return false;
            }
            state.retired = true;
            drop(state);
            conversations.remove(name);
            entry.wake.notify_one();
        } else if !self.stale(name) {
            return false;
        }
        delete_history(&self.dir.join(name), name);
        true
    }

    /// Forgets every stale conversation without an open turn.
    fn sweep(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut forgotten = 0;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            // Checked again under the locks: a turn may come in meanwhile.
            if name.ends_with(".json")
                && self.stale(&name)
                && self.forget_if_stale(&mut locked(&self.conversations), &name)
            {
                forgotten += 1;
            }
        }
        if forgotten > 0 {
            tracing::info!(target: "idfon.chat", forgotten, "forgot idle chat conversations");
        }
    }

    /// A conversation and its worker. The caller puts it in the map.
    fn start(self: &Arc<Self>, name: String, history: History) -> Arc<Conversation> {
        let entry = Arc::new(Conversation {
            path: self.dir.join(&name),
            name,
            state: Mutex::new(State {
                history,
                retired: false,
            }),
            wake: Notify::new(),
        });
        tokio::spawn(Arc::clone(self).work(Arc::clone(&entry)));
        entry
    }

    /// Answers one conversation's open turns, oldest first, until it is
    /// retired.
    async fn work(self: Arc<Self>, entry: Arc<Conversation>) {
        loop {
            let next = {
                let state = locked(&entry.state);
                if state.retired {
                    return;
                }
                state.history.next()
            };
            let Some(next) = next else {
                tokio::select! {
                    () = entry.wake.notified() => continue,
                    () = tokio::time::sleep(IDLE) => {
                        let mut conversations = locked(&self.conversations);
                        let mut state = locked(&entry.state);
                        if state.retired {
                            // Forgotten: the map may hold a fresh one by now.
                            return;
                        }
                        if state.history.next().is_none() {
                            state.retired = true;
                            conversations.remove(&entry.name);
                            return;
                        }
                        continue;
                    }
                }
            };
            let (reply, outcome) = self.answer(&next).await;
            {
                let mut state = locked(&entry.state);
                state.history.finish(&next.id, outcome);
                // The reply still goes out; a turn left open on disk is only
                // answered again after a restart.
                if let Err(error) = write_history(&entry.path, &state.history) {
                    tracing::error!(target: "idfon.chat", message_id = %next.id, error = %format!("{error:#}"), "chat history write failed");
                }
            }
            let frame = IpcFrame::ReplyOut {
                in_reply_to: next.id.clone(),
                text: reply,
                idempotency_key: None,
            };
            if self.to_holder.send(frame).await.is_err() {
                return;
            }
            tracing::info!(target: "idfon.chat", message_id = %next.id, "answered turn");
        }
    }

    /// The reply to send, and the turn as it goes in the history.
    async fn answer(&self, next: &Next) -> (String, Turn) {
        if next.text.trim().is_empty() {
            return (NON_TEXT_REPLY.to_owned(), Turn::Closed { id: next.id.clone() });
        }
        let body = request_body(&self.config.model, &self.config.instructions, &next.context, &next.text);
        match complete(&self.http, &self.config.url, &self.config.api_key, &body).await {
            Ok(reply) => (
                crate::escape_envelopes(&reply),
                Turn::Answered {
                    id: next.id.clone(),
                    text: next.text.clone(),
                    reply,
                },
            ),
            Err(error) => {
                tracing::error!(target: "idfon.chat", message_id = %next.id, error = %format!("{error:#}"), "chat model failed");
                (FALLBACK_REPLY.to_owned(), Turn::Closed { id: next.id.clone() })
            }
        }
    }

    /// Never blocks the dispatcher: the holder may be waiting to hand it a
    /// frame.
    fn ack(&self, message_id: String, status: &str) {
        let to_holder = self.to_holder.clone();
        let frame = IpcFrame::TurnAck {
            message_id,
            status: status.to_owned(),
        };
        tokio::spawn(async move {
            let _ = to_holder.send(frame).await;
        });
    }
}

fn request_body(model: &str, instructions: &str, history: &[(String, String)], text: &str) -> Value {
    let mut messages = vec![json!({ "role": "system", "content": instructions })];
    for (said, reply) in history {
        messages.push(json!({ "role": "user", "content": said }));
        messages.push(json!({ "role": "assistant", "content": reply }));
    }
    messages.push(json!({ "role": "user", "content": text }));
    json!({ "model": model, "messages": messages, "max_tokens": MAX_REPLY_TOKENS })
}

async fn complete(client: &reqwest::Client, url: &str, key: &str, body: &Value) -> Result<String> {
    let response = client
        .post(format!("{url}/chat/completions"))
        .bearer_auth(key)
        .json(body)
        .send()
        .await
        .context("chat request")?;
    let status = response.status();
    let value: Value = response.json().await.context("chat response")?;
    if !status.is_success() {
        bail!("chat endpoint answered {status}: {}", value["error"]);
    }
    value["choices"][0]["message"]["content"]
        .as_str()
        .map(str::trim)
        .filter(|reply| !reply.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("chat response had no text"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU16, Ordering};

    use axum::{extract::Request, http::StatusCode, response::IntoResponse};
    use tokio::{net::TcpListener, sync::Semaphore};

    const KEY: &str = "test-key";

    /// An OpenAI-compatible endpoint: records each request, holds it until
    /// the gate lets it through, then answers `re: <last user message>` (or
    /// fails with the set status).
    struct FakeModel {
        url: String,
        status: Arc<AtomicU16>,
        gate: Arc<Semaphore>,
        requests: mpsc::UnboundedReceiver<Value>,
    }

    async fn fake_model(open: bool) -> FakeModel {
        let status = Arc::new(AtomicU16::new(200));
        let gate = Arc::new(Semaphore::new(if open { Semaphore::MAX_PERMITS } else { 0 }));
        let (tx, requests) = mpsc::unbounded_channel();
        let app = axum::Router::new().fallback({
            let (status, gate) = (Arc::clone(&status), Arc::clone(&gate));
            move |request: Request| {
                let (status, gate, tx) = (Arc::clone(&status), Arc::clone(&gate), tx.clone());
                async move {
                    assert_eq!(request.uri().path(), "/v1/chat/completions");
                    assert_eq!(request.headers()["authorization"], format!("Bearer {KEY}"));
                    let body = axum::body::to_bytes(request.into_body(), usize::MAX).await.unwrap();
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let last = body["messages"].as_array().unwrap().last().unwrap()["content"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    let _ = tx.send(body);
                    gate.acquire().await.unwrap().forget();
                    let code = StatusCode::from_u16(status.load(Ordering::Relaxed)).unwrap();
                    if !code.is_success() {
                        return (code, axum::Json(json!({ "error": { "message": "down" } }))).into_response();
                    }
                    axum::Json(json!({ "choices": [{ "message": { "content": format!("re: {last}") } }] }))
                        .into_response()
                }
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        FakeModel {
            url,
            status,
            gate,
            requests,
        }
    }

    impl FakeModel {
        async fn next_request(&mut self) -> Value {
            tokio::time::timeout(Duration::from_secs(5), self.requests.recv())
                .await
                .expect("a model request")
                .unwrap()
        }

        /// The (user, assistant) pairs a request carried before its last message.
        fn context(request: &Value) -> Vec<(String, String)> {
            let messages = request["messages"].as_array().unwrap();
            assert_eq!(messages[0]["role"], "system");
            messages[1..messages.len() - 1]
                .chunks(2)
                .map(|pair| {
                    assert_eq!(pair[0]["role"], "user");
                    assert_eq!(pair[1]["role"], "assistant");
                    (
                        pair[0]["content"].as_str().unwrap().to_owned(),
                        pair[1]["content"].as_str().unwrap().to_owned(),
                    )
                })
                .collect()
        }
    }

    fn temp_home(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("eve-idfon-chat-{name}-{}-{nanos}", std::process::id()))
    }

    /// A started backend; the test plays the holder.
    struct Holder {
        to_chat: mpsc::Sender<IpcFrame>,
        from_chat: mpsc::Receiver<IpcFrame>,
    }

    fn start(model: &FakeModel, home: &Path) -> Holder {
        start_with(model, home, None)
    }

    fn start_with(model: &FakeModel, home: &Path, forget_after: Option<Duration>) -> Holder {
        let config = ChatConfig {
            model: "test/model".into(),
            url: model.url.clone(),
            api_key: KEY.into(),
            instructions: "be brief".into(),
            forget_after,
        };
        let (to_chat, from_holder) = mpsc::channel(64);
        let (to_holder, from_chat) = mpsc::channel(64);
        ChatBackend::open(config, home)
            .unwrap()
            .spawn(from_holder, to_holder)
            .unwrap();
        Holder { to_chat, from_chat }
    }

    fn turn(peer: &str, conversation: Option<&str>, message: &str, text: &str) -> IpcFrame {
        IpcFrame::TurnIn {
            message_id: format!("{peer}:{message}"),
            peer_id: peer.into(),
            endpoint_id: peer.into(),
            idempotency_key: format!("key-{message}"),
            conversation: conversation.map(str::to_owned),
            room: false,
            text: text.into(),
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

    impl Holder {
        async fn send(&self, frame: IpcFrame) {
            self.to_chat.send(frame).await.unwrap();
        }

        async fn next(&mut self) -> IpcFrame {
            tokio::time::timeout(Duration::from_secs(5), self.from_chat.recv())
                .await
                .expect("a frame from the chat backend")
                .unwrap()
        }

        /// The next ack and reply, in either order: (ack status, reply text).
        async fn ack_and_reply(&mut self, id: &str) -> (String, String) {
            let (mut ack, mut reply) = (None, None);
            while ack.is_none() || reply.is_none() {
                match self.next().await {
                    IpcFrame::TurnAck { message_id, status } if message_id == id => ack = Some(status),
                    IpcFrame::ReplyOut { in_reply_to, text, .. } if in_reply_to == id => reply = Some(text),
                    other => panic!("unexpected {other:?}"),
                }
            }
            (ack.unwrap(), reply.unwrap())
        }

        async fn reply(&mut self, id: &str) -> String {
            match self.next().await {
                IpcFrame::ReplyOut { in_reply_to, text, .. } if in_reply_to == id => text,
                other => panic!("unexpected {other:?}"),
            }
        }

        async fn ack(&mut self, id: &str) -> String {
            match self.next().await {
                IpcFrame::TurnAck { message_id, status } if message_id == id => status,
                other => panic!("unexpected {other:?}"),
            }
        }

        async fn quiet(&mut self) {
            if let Ok(frame) = tokio::time::timeout(Duration::from_millis(300), self.from_chat.recv()).await {
                panic!("unexpected {frame:?}");
            }
        }
    }

    fn history(home: &Path, peer: &str, conversation: &str) -> History {
        read_history(&home.join("chat").join(file_name(peer, conversation))).unwrap()
    }

    const DAY: Duration = Duration::from_secs(24 * 3600);

    /// Sets a conversation file's mtime as if it was last written `ago`.
    fn backdate(home: &Path, peer: &str, conversation: &str, ago: Duration) {
        let path = home.join("chat").join(file_name(peer, conversation));
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - ago).unwrap();
    }

    async fn eventually(what: &str, done: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting: {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_late_turn_reaches_the_model_labeled_late() {
        let home = temp_home("late");
        let mut model = fake_model(true).await;
        let mut holder = start(&model, &home);
        // Replayed by the journal 20 minutes after the holder admitted it.
        let mut late = turn("p1", None, "m1", "call me in 5 minutes");
        if let IpcFrame::TurnIn { received_at_ms, .. } = &mut late {
            *received_at_ms = Some(crate::now_ms() - 20 * 60 * 1000);
        }
        holder.send(late).await;
        holder.ack_and_reply("p1:m1").await;
        let request = model.next_request().await;
        let messages = request["messages"].as_array().unwrap();
        let last = messages.last().unwrap()["content"].as_str().unwrap();
        assert!(
            last.starts_with("[Delivered late: this message arrived 20 minutes ago."),
            "{last}"
        );
        assert!(last.ends_with("call me in 5 minutes"), "{last}");
        // On time: the text alone.
        let mut fresh = turn("p1", None, "m2", "hi");
        if let IpcFrame::TurnIn { received_at_ms, .. } = &mut fresh {
            *received_at_ms = Some(crate::now_ms());
        }
        holder.send(fresh).await;
        holder.ack_and_reply("p1:m2").await;
        let request = model.next_request().await;
        assert_eq!(request["messages"].as_array().unwrap().last().unwrap()["content"], "hi");
    }

    #[tokio::test]
    async fn a_turn_is_answered_with_history_from_disk() {
        let home = temp_home("answer");
        let mut model = fake_model(true).await;
        {
            let mut holder = start(&model, &home);
            holder.send(turn("p1", Some("c"), "m1", "hello")).await;
            assert_eq!(
                holder.ack_and_reply("p1:m1").await,
                ("accepted".into(), "re: hello".into())
            );
            let request = model.next_request().await;
            assert_eq!(request["model"], "test/model");
            assert_eq!(request["max_tokens"], MAX_REPLY_TOKENS);
            assert_eq!(request["messages"][0]["content"], "be brief");
            assert!(FakeModel::context(&request).is_empty());
        }
        // A fresh backend on the same home reads the history back.
        let mut holder = start(&model, &home);
        holder.send(turn("p1", Some("c"), "m2", "again")).await;
        assert_eq!(
            holder.ack_and_reply("p1:m2").await,
            ("accepted".into(), "re: again".into())
        );
        let request = model.next_request().await;
        assert_eq!(FakeModel::context(&request), vec![("hello".into(), "re: hello".into())]);
        // Other conversations and peers start empty.
        holder.send(turn("p1", None, "m3", "fresh")).await;
        holder.ack_and_reply("p1:m3").await;
        assert!(FakeModel::context(&model.next_request().await).is_empty());
        let saved = history(&home, "p1", "c");
        assert_eq!(saved.peer_id, "p1");
        assert_eq!(saved.conversation, "c");
        assert_eq!(saved.turns.len(), 2);
    }

    /// The apps send this to an agent before each call. The model once answered
    /// it ("I can't rotate the session from this chat").
    #[tokio::test]
    async fn a_new_session_is_not_answered_and_forgets_the_old_one() {
        let home = temp_home("session");
        let mut model = fake_model(true).await;
        let mut holder = start(&model, &home);
        for (n, control) in ["IDFON-SESSION/1\naction=rotate", "IDFON-SESSION-START/1"]
            .iter()
            .enumerate()
        {
            holder.send(turn("p", None, &format!("before{n}"), "hello")).await;
            holder.ack_and_reply(&format!("p:before{n}")).await;
            model.next_request().await;
            holder.send(turn("p", None, &format!("new{n}"), control)).await;
            assert_eq!(holder.ack(&format!("p:new{n}")).await, "accepted");
            holder.quiet().await;
            holder.send(turn("p", None, &format!("after{n}"), "again")).await;
            holder.ack_and_reply(&format!("p:after{n}")).await;
            assert!(FakeModel::context(&model.next_request().await).is_empty(), "{control}");
        }
        // Old ids stay, so a resend is still not answered twice.
        holder.send(turn("p", None, "before0", "hello")).await;
        assert_eq!(holder.ack("p:before0").await, "accepted");
        holder.quiet().await;
    }

    #[tokio::test]
    async fn history_survives_a_restart_trimmed_to_12() {
        let home = temp_home("trim");
        let mut model = fake_model(true).await;
        {
            let mut holder = start(&model, &home);
            for i in 0..HISTORY_TURNS + 2 {
                let id = format!("p:m{i}");
                holder.send(turn("p", None, &format!("m{i}"), &format!("q{i}"))).await;
                holder.ack_and_reply(&id).await;
                model.next_request().await;
            }
        }
        let saved = history(&home, "p", "");
        assert_eq!(saved.turns.len(), HISTORY_TURNS);
        assert_eq!(saved.turns[0].id(), "p:m2");
        let mut holder = start(&model, &home);
        holder.send(turn("p", None, "last", "now")).await;
        holder.ack_and_reply("p:last").await;
        let context = FakeModel::context(&model.next_request().await);
        assert_eq!(context.len(), HISTORY_TURNS);
        assert_eq!(context[0], ("q2".into(), "re: q2".into()));
        assert_eq!(context[HISTORY_TURNS - 1], ("q13".into(), "re: q13".into()));
        let saved = history(&home, "p", "");
        assert_eq!(saved.turns.len(), HISTORY_TURNS);
        assert_eq!(saved.turns[0].id(), "p:m3");
        assert_eq!(saved.turns[HISTORY_TURNS - 1].id(), "p:last");
    }

    #[tokio::test]
    async fn an_unanswered_turn_is_answered_at_startup() {
        let home = temp_home("startup");
        let mut model = fake_model(true).await;
        let dir = home.join("chat");
        private_dir(&dir).unwrap();
        let saved = History {
            peer_id: "p".into(),
            conversation: "c".into(),
            turns: vec![
                Turn::Answered {
                    id: "p:m1".into(),
                    text: "hi".into(),
                    reply: "hello".into(),
                },
                Turn::Open {
                    id: "p:m2".into(),
                    text: "still there?".into(),
                },
            ],
        };
        write_history(&dir.join(file_name("p", "c")), &saved).unwrap();
        // A finished conversation is left alone.
        let done = History {
            peer_id: "q".into(),
            conversation: String::new(),
            turns: vec![Turn::Closed { id: "q:m1".into() }],
        };
        write_history(&dir.join(file_name("q", "")), &done).unwrap();
        let mut holder = start(&model, &home);
        assert_eq!(holder.reply("p:m2").await, "re: still there?");
        let request = model.next_request().await;
        assert_eq!(FakeModel::context(&request), vec![("hi".into(), "hello".into())]);
        holder.quiet().await;
        assert!(!history(&home, "p", "c").turns.iter().any(Turn::is_open));
        // The holder's journal replays the same turn: acked, not answered again.
        holder.send(turn("p", Some("c"), "m2", "still there?")).await;
        assert_eq!(holder.ack("p:m2").await, "accepted");
        holder.quiet().await;
    }

    #[tokio::test]
    async fn a_resent_message_id_is_not_answered_twice() {
        let home = temp_home("resend");
        let mut model = fake_model(false).await;
        let mut holder = start(&model, &home);
        holder.send(turn("p", None, "m1", "hello")).await;
        assert_eq!(holder.ack("p:m1").await, "accepted");
        model.next_request().await;
        // Resent while the model is still answering, then after.
        holder.send(turn("p", None, "m1", "hello")).await;
        assert_eq!(holder.ack("p:m1").await, "accepted");
        model.gate.add_permits(10);
        assert_eq!(holder.reply("p:m1").await, "re: hello");
        holder.send(turn("p", None, "m1", "hello")).await;
        assert_eq!(holder.ack("p:m1").await, "accepted");
        holder.quiet().await;
        assert!(model.requests.try_recv().is_err());
        assert_eq!(history(&home, "p", "").turns.len(), 1);
    }

    #[tokio::test]
    async fn two_conversations_run_in_parallel_and_one_runs_in_order() {
        let home = temp_home("parallel");
        let mut model = fake_model(false).await;
        let mut holder = start(&model, &home);
        holder.send(turn("p", Some("a"), "a1", "first a")).await;
        holder.send(turn("p", Some("a"), "a2", "second a")).await;
        holder.send(turn("p", Some("b"), "b1", "first b")).await;
        for id in ["p:a1", "p:a2", "p:b1"] {
            assert_eq!(holder.ack(id).await, "accepted");
        }
        // Both conversations are at the model at once; a's second turn waits.
        let mut texts = [model.next_request().await, model.next_request().await]
            .iter()
            .map(|request| {
                request["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect::<Vec<_>>();
        texts.sort();
        assert_eq!(texts, vec!["first a", "first b"]);
        assert!(tokio::time::timeout(Duration::from_millis(200), model.requests.recv())
            .await
            .is_err());
        model.gate.add_permits(2);
        let mut replies = [holder.next().await, holder.next().await]
            .into_iter()
            .map(|frame| match frame {
                IpcFrame::ReplyOut { in_reply_to, .. } => in_reply_to,
                other => panic!("unexpected {other:?}"),
            })
            .collect::<Vec<_>>();
        replies.sort();
        assert_eq!(replies, vec!["p:a1", "p:b1"]);
        let second = model.next_request().await;
        assert_eq!(
            FakeModel::context(&second),
            vec![("first a".into(), "re: first a".into())]
        );
        model.gate.add_permits(1);
        assert_eq!(holder.reply("p:a2").await, "re: second a");
    }

    #[tokio::test]
    async fn a_model_failure_gets_the_fallback_reply() {
        let home = temp_home("fallback");
        let mut model = fake_model(true).await;
        let mut holder = start(&model, &home);
        model.status.store(500, Ordering::Relaxed);
        holder.send(turn("p", None, "m1", "secret question")).await;
        assert_eq!(
            holder.ack_and_reply("p:m1").await,
            ("accepted".into(), FALLBACK_REPLY.into())
        );
        model.next_request().await;
        // The failed turn is kept by id only, and the model never sees it.
        let saved = history(&home, "p", "");
        assert_eq!(saved.turns, vec![Turn::Closed { id: "p:m1".into() }]);
        let raw = fs::read_to_string(home.join("chat").join(file_name("p", ""))).unwrap();
        assert!(!raw.contains("secret question"));
        model.status.store(200, Ordering::Relaxed);
        holder.send(turn("p", None, "m2", "hi")).await;
        holder.ack_and_reply("p:m2").await;
        assert!(FakeModel::context(&model.next_request().await).is_empty());
        // A turn with no text is answered without the model.
        holder.send(turn("p", None, "m3", "  ")).await;
        assert_eq!(
            holder.ack_and_reply("p:m3").await,
            ("accepted".into(), NON_TEXT_REPLY.into())
        );
        assert!(tokio::time::timeout(Duration::from_millis(200), model.requests.recv())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn frames_that_are_not_turns_from_a_sender_are_dropped() {
        let home = temp_home("ignored");
        let model = fake_model(true).await;
        let mut holder = start(&model, &home);
        let mut injected = turn("p", None, "voice_1", "from a call");
        if let IpcFrame::TurnIn { source, .. } = &mut injected {
            *source = Some("voice".into());
        }
        holder.send(injected).await;
        holder
            .send(IpcFrame::VoiceInfo {
                info: json!({ "mode": "client-cascade" }),
            })
            .await;
        holder
            .send(IpcFrame::StatusIn {
                message_id: "p:s1".into(),
                peer_id: "p".into(),
                endpoint_id: "p".into(),
                conversation: None,
                event: "typing".into(),
                data: json!({}),
                trace: None,
            })
            .await;
        holder
            .send(IpcFrame::InputIn {
                message_id: "p:i1".into(),
                peer_id: "p".into(),
                endpoint_id: "p".into(),
                conversation: None,
                room: false,
                responses: json!({}),
                capabilities: None,
                trace: None,
            })
            .await;
        holder.quiet().await;
        assert_eq!(fs::read_dir(home.join("chat")).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_turn_that_cannot_be_written_is_failed_not_kept() {
        let home = temp_home("unwritable");
        let mut model = fake_model(true).await;
        let mut holder = start(&model, &home);
        // A directory where the file goes: the rename fails.
        fs::create_dir_all(home.join("chat").join(file_name("p", ""))).unwrap();
        holder.send(turn("p", None, "m1", "hello")).await;
        assert_eq!(holder.ack("p:m1").await, "failed");
        holder.quiet().await;
        fs::remove_dir(home.join("chat").join(file_name("p", ""))).unwrap();
        // The journal's resend then goes in.
        holder.send(turn("p", None, "m1", "hello")).await;
        assert_eq!(
            holder.ack_and_reply("p:m1").await,
            ("accepted".into(), "re: hello".into())
        );
        model.next_request().await;
    }

    #[tokio::test]
    async fn a_stale_conversation_is_forgotten_at_startup_open_turns_and_all() {
        let home = temp_home("forget-startup");
        let mut model = fake_model(true).await;
        let dir = home.join("chat");
        private_dir(&dir).unwrap();
        let stale = History {
            peer_id: "p".into(),
            conversation: "c".into(),
            turns: vec![
                Turn::Answered {
                    id: "p:m1".into(),
                    text: "hi".into(),
                    reply: "hello".into(),
                },
                Turn::Open {
                    id: "p:m2".into(),
                    text: "still there?".into(),
                },
            ],
        };
        write_history(&dir.join(file_name("p", "c")), &stale).unwrap();
        backdate(&home, "p", "c", DAY + Duration::from_secs(60));
        let fresh = History {
            peer_id: "q".into(),
            conversation: String::new(),
            turns: vec![
                Turn::Answered {
                    id: "q:m1".into(),
                    text: "hey".into(),
                    reply: "hi there".into(),
                },
                Turn::Open {
                    id: "q:m2".into(),
                    text: "and you?".into(),
                },
            ],
        };
        write_history(&dir.join(file_name("q", "")), &fresh).unwrap();
        backdate(&home, "q", "", DAY - Duration::from_secs(60));
        let mut holder = start_with(&model, &home, Some(DAY));
        // Only the fresh one's open turn is answered, with its history.
        assert_eq!(holder.reply("q:m2").await, "re: and you?");
        assert_eq!(
            FakeModel::context(&model.next_request().await),
            vec![("hey".into(), "hi there".into())]
        );
        holder.quiet().await;
        assert!(!dir.join(file_name("p", "c")).exists());
        // The stale one's next message starts with no context.
        holder.send(turn("p", Some("c"), "m3", "hello?")).await;
        holder.ack_and_reply("p:m3").await;
        assert!(FakeModel::context(&model.next_request().await).is_empty());
        assert_eq!(history(&home, "p", "c").turns.len(), 1);
    }

    #[tokio::test]
    async fn a_turn_for_a_stale_conversation_starts_fresh_before_any_sweep() {
        let home = temp_home("forget-arrive");
        let mut model = fake_model(true).await;
        {
            let mut holder = start(&model, &home);
            holder.send(turn("p", None, "m1", "hello")).await;
            holder.ack_and_reply("p:m1").await;
            model.next_request().await;
        }
        backdate(&home, "p", "", 2 * DAY);
        // Off by default: a stale file is read back.
        {
            let mut holder = start(&model, &home);
            holder.send(turn("p", None, "m2", "again")).await;
            holder.ack_and_reply("p:m2").await;
            assert_eq!(
                FakeModel::context(&model.next_request().await),
                vec![("hello".into(), "re: hello".into())]
            );
        }
        // Written just now, so kept; then stale while in memory, with the
        // first sweep a minute away.
        let mut holder = start_with(&model, &home, Some(DAY));
        holder.send(turn("p", None, "m3", "more")).await;
        holder.ack_and_reply("p:m3").await;
        assert_eq!(FakeModel::context(&model.next_request().await).len(), 2);
        backdate(&home, "p", "", DAY);
        holder.send(turn("p", None, "m4", "anyone?")).await;
        assert_eq!(
            holder.ack_and_reply("p:m4").await,
            ("accepted".into(), "re: anyone?".into())
        );
        assert!(FakeModel::context(&model.next_request().await).is_empty());
        assert_eq!(
            history(&home, "p", "").turns,
            vec![Turn::Answered {
                id: "p:m4".into(),
                text: "anyone?".into(),
                reply: "re: anyone?".into()
            }]
        );
    }

    #[tokio::test]
    async fn the_sweep_forgets_idle_conversations_but_not_one_being_answered() {
        let home = temp_home("forget-sweep");
        let mut model = fake_model(false).await;
        // Swept every 100 ms.
        let limit = Duration::from_millis(400);
        let mut holder = start_with(&model, &home, Some(limit));
        let path = home.join("chat").join(file_name("p", ""));
        holder.send(turn("p", None, "m1", "hello")).await;
        assert_eq!(holder.ack("p:m1").await, "accepted");
        model.next_request().await;
        // Past the limit with the turn still at the model: kept, and a resend
        // is not a new turn.
        tokio::time::sleep(limit * 2).await;
        assert!(path.exists());
        holder.send(turn("p", None, "m1", "hello")).await;
        assert_eq!(holder.ack("p:m1").await, "accepted");
        model.gate.add_permits(10);
        assert_eq!(holder.reply("p:m1").await, "re: hello");
        // Answered, then idle past the limit: the file goes, and memory with it.
        eventually("the file is deleted", || !path.exists()).await;
        holder.send(turn("p", None, "m2", "again")).await;
        assert_eq!(
            holder.ack_and_reply("p:m2").await,
            ("accepted".into(), "re: again".into())
        );
        assert!(FakeModel::context(&model.next_request().await).is_empty());
        assert!(model.requests.try_recv().is_err());
    }

    #[test]
    fn sweeps_run_every_quarter_limit_at_most_a_minute_apart() {
        assert_eq!(sweep_every(Duration::from_secs(40)), Duration::from_secs(10));
        assert_eq!(sweep_every(DAY), MAX_SWEEP_EVERY);
        assert!(sweep_every(Duration::ZERO) > Duration::ZERO);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn history_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let home = temp_home("modes");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        // A looser existing dir is tightened.
        fs::create_dir_all(home.join("chat")).unwrap();
        fs::set_permissions(home.join("chat"), fs::Permissions::from_mode(0o755)).unwrap();
        let model = fake_model(true).await;
        let mut holder = start(&model, &home);
        holder.send(turn("p", None, "m1", "hello")).await;
        holder.ack_and_reply("p:m1").await;
        assert_eq!(mode(&home.join("chat")), 0o700);
        let files: Vec<_> = fs::read_dir(home.join("chat"))
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        assert_eq!(files.len(), 1);
        assert_eq!(mode(&files[0]), 0o600);
    }

    #[test]
    fn config_needs_the_key_in_the_environment() {
        let env = |name: &str| (name == "MY_KEY").then(|| "k".to_owned());
        for missing in [None, Some("OTHER_KEY".to_owned())] {
            let error = ChatConfig::build("m".into(), None, None, missing.clone(), env)
                .err()
                .unwrap();
            let name = missing.unwrap_or_else(|| DEFAULT_API_KEY_ENV.into());
            assert!(error.to_string().contains(&name), "{error}");
        }
        let empty = |_: &str| Some(String::new());
        assert!(ChatConfig::build("m".into(), None, None, None, empty).is_err());
        let config = ChatConfig::build(
            "m".into(),
            None,
            Some("https://g.test/v1/".into()),
            Some("MY_KEY".into()),
            env,
        )
        .unwrap();
        assert_eq!(config.url, "https://g.test/v1");
        assert_eq!(config.api_key, "k");
        assert_eq!(config.instructions, DEFAULT_INSTRUCTIONS);
        assert_eq!(config.forget_after, None);
        assert_eq!(config.with_forget_after(Some(DAY)).forget_after, Some(DAY));
        assert!(ChatConfig::build("m".into(), None, Some("not a url".into()), Some("MY_KEY".into()), env).is_err());
    }
}

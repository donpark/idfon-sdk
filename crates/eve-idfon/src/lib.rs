use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use clap::{Parser, Subcommand};
use idfon_core::group::GroupState;
use idfon_core::transport::{IrohTransport, TransportError};
use idfon_core::IdentityKey;
use idfon_core::{sign_message, sign_message_with_ticket, verify_message, AuthError, CapabilityTicket, TicketSpec};
use idfon_protocol::{
    AckStatus, ApiError, Capability, ErrorCode, MessageAck, MessageContent, MessageEnvelope, VoiceMode, VoiceRoute,
};
use iroh::{protocol::Router, Endpoint, EndpointAddr, EndpointId};
use iroh_blobs::{
    api::{blobs::BlobStatus, Store},
    store::fs::FsStore,
    ticket::BlobTicket,
    BlobsProtocol, ALPN as BLOBS_ALPN,
};
use serde::{Deserialize, Serialize};
use tracing::Instrument;

mod bridge;
pub mod cascade;
mod chat;
pub mod deltas;
mod journal;
mod lanes;
pub mod live;
pub mod live_audio;
pub mod records;
pub mod rooms;
mod seen;
mod stats;
use tokio::{
    net::TcpListener,
    sync::{mpsc, Mutex, RwLock},
};

const MAX_MESSAGES_PER_PEER_PER_MINUTE: usize = 120;
const MAX_TARGETS: usize = 4096;
const MAX_LIVE_PUBLISHERS: usize = 8;
const MAX_BLOB_BYTES: usize = 8 * 1024 * 1024;
/// The largest attachment an agent opens. A sender's blob is measured (the
/// size its hash proves) before any of it is downloaded.
const MAX_BLOB_FETCH_BYTES: u64 = 32 * 1024 * 1024;
/// Attachment downloads running at once, across every sender.
const MAX_BLOB_FETCHES: usize = 16;
/// Turns an hour from every holder of the public (subject-less) ticket
/// together: a stranger's peer id is free, so the per-peer limit alone does
/// not bound what a public agent's model costs.
const PUBLIC_TURNS_PER_HOUR: usize = 600;
/// Senders the rate limiter remembers before it forgets the idle ones.
const MAX_RATE_LIMIT_ENTRIES: usize = 4096;
/// How long a card the agent hands out admits its subject; after that the
/// subject asks for a new introduction.
const CARD_TTL_SECS: u64 = 180 * 24 * 3600;
/// What a card may grant besides `message.receive`. `agent.receive` is for
/// the agency's registration card (`scripts/live-voice-serve.sh`).
const CARD_CAPABILITIES: [&str; 1] = ["agent.receive"];
/// The folder under the holder's home that `live.publish` may read from.
const LIVE_DIR: &str = "live";
const DEFAULT_LIVE_TTL_SECS: u64 = 3600;
// carried-state: scope=process, ends=process exit; ids pair it with PROCESS_TOKEN, so a restart never reuses one
static NEXT_REPLY_ID: AtomicU64 = AtomicU64::new(1);
/// A random token unique to this process. Holder-generated message ids used to
/// be a bare in-process counter (`eve_reply_1`, `eve_reply_2`, …), so restarting
/// the holder reused ids. Receivers that dedupe on message id — the Apple apps
/// do exactly that — then silently dropped a new message that happened to reuse
/// a seen id, which is how a fresh contact invite went missing. The per-process
/// token makes the ids globally unique across restarts.
// carried-state: scope=process, ends=process exit (a new random token per process by design)
static PROCESS_TOKEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn next_message_id(prefix: &str) -> String {
    use getrandom::rand_core::Rng as _;
    let token = PROCESS_TOKEN.get_or_init(|| {
        let mut bytes = [0u8; 8];
        getrandom::rand_core::UnwrapErr(getrandom::SysRng).fill_bytes(&mut bytes);
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    });
    format!("{prefix}{token}_{:x}", NEXT_REPLY_ID.fetch_add(1, Ordering::Relaxed))
}

#[derive(Parser)]
#[command(name = "eve-idfon", about = "idfon ingress channel endpoint holder")]
struct Cli {
    /// Hex Ed25519 key file. `EVE_IDFON_KEY` is used if unset.
    #[arg(long, global = true, value_name = "FILE")]
    key_file: Option<PathBuf>,
    /// Opaque agent/channel metadata (JSON): the live-call handler config and
    /// the voice routing advertised on minted tickets. Absent = a text-only
    /// holder (`voice.mode = client-cascade`).
    #[arg(long, global = true, value_name = "FILE")]
    live_config: Option<PathBuf>,
    #[command(subcommand)]
    mode: Mode,
}

#[derive(Subcommand)]
enum Mode {
    /// Own an idfon endpoint and answer its turns with one backend: the
    /// agent's Eve server (`--eve-url`) or the holder's own chat backend
    /// (`--chat-model`).
    #[command(group(clap::ArgGroup::new("backend").required(true).args(["eve_url", "chat_model"])))]
    Serve {
        /// The instance's home: the turn journal (`turns-open/`,
        /// `turns.jsonl`), `stats.jsonl`, the chat backend's `chat/`, and the
        /// default `blobs` directory.
        #[arg(long, value_name = "DIR")]
        home: PathBuf,
        /// The agent's Eve server. Turns go to its idfon channel routes, and
        /// the holder serves the channel's bridge routes on `--port`. The
        /// shared secret comes from `IDFON_BRIDGE_SECRET` (never argv); the
        /// holder refuses to start without it.
        #[arg(long, value_name = "URL", requires = "port")]
        eve_url: Option<String>,
        /// 127.0.0.1 port for the bridge routes (the Eve extension's
        /// `IDFON_BRIDGE_URL`).
        #[arg(long, value_name = "PORT", requires = "eve_url", conflicts_with = "chat_model")]
        port: Option<u16>,
        /// Answer turns in the holder through an OpenAI-compatible chat
        /// endpoint with this model (e.g. `openai/gpt-6-luna`): no Eve, no
        /// tools, no bridge port. History is kept per peer and conversation
        /// in `<home>/chat/`.
        #[arg(long, value_name = "MODEL")]
        chat_model: Option<String>,
        /// System prompt for the chat backend (default: a brief, friendly
        /// assistant).
        #[arg(long, value_name = "FILE", requires = "chat_model", conflicts_with = "eve_url")]
        chat_instructions_file: Option<PathBuf>,
        /// Chat endpoint base URL; `/chat/completions` is appended
        /// [default: https://ai-gateway.vercel.sh/v1].
        #[arg(long, value_name = "URL", requires = "chat_model", conflicts_with = "eve_url")]
        chat_url: Option<String>,
        /// Environment variable that holds the chat endpoint's API key (never
        /// argv) [default: AI_GATEWAY_API_KEY].
        #[arg(long, value_name = "NAME", requires = "chat_model", conflicts_with = "eve_url")]
        chat_api_key_env: Option<String>,
        /// Forget a chat conversation once this many seconds pass after its
        /// last message: its history file is deleted, and its next message
        /// starts with no context [default: never].
        #[arg(
            long,
            value_name = "SECONDS",
            requires = "chat_model",
            conflicts_with = "eve_url",
            value_parser = clap::value_parser!(u64).range(1..)
        )]
        chat_forget_after: Option<u64>,
        /// Permit only these verified sender peer IDs. Repeat for multiple peers.
        #[arg(long = "allow", value_name = "PEER_ID")]
        allow: Vec<String>,
        /// File of additional allowed sender peer IDs, one per line, reloaded
        /// while running. Lets a provisioner admit a caller after startup.
        #[arg(long, value_name = "FILE")]
        allow_file: Option<PathBuf>,
        /// Permit an ephemeral identity when no key file or environment key exists.
        #[arg(long)]
        ephemeral: bool,
        /// Local cache for blobs fetched from incoming blob tickets
        /// (default: `<home>/blobs`).
        #[arg(long, value_name = "DIR")]
        blob_dir: Option<PathBuf>,
        /// JSON capability ticket to attach to outbound replies.
        #[arg(long, value_name = "FILE")]
        reply_ticket_file: Option<PathBuf>,
        /// Stop abandoned live publishers after this many seconds.
        #[arg(long, default_value_t = DEFAULT_LIVE_TTL_SECS)]
        live_ttl_secs: u64,
    },
    /// Issue a holder-signed message.receive ticket for initial provisioning.
    Ticket {
        /// Sender this ticket is bound to. Omit with --public.
        #[arg(long, value_name = "PEER_ID", required_unless_present = "public")]
        subject: Option<String>,
        /// Issue a public ticket (no subject): any sender may present it, for
        /// `message.receive` only. The holder must also opt in with
        /// `"public": true` in its live config.
        #[arg(long, conflicts_with = "subject")]
        public: bool,
        /// Additional grant names to include alongside message.receive.
        #[arg(long = "capability")]
        capabilities: Vec<String>,
        #[arg(long)]
        expires_at: Option<String>,
        #[arg(long)]
        ticket_id: Option<String>,
    },
    /// Print this holder's peer id (the issuer of every ticket it mints).
    Id,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum IpcFrame {
    #[serde(rename = "turn.in")]
    TurnIn {
        message_id: String,
        peer_id: String,
        endpoint_id: String,
        idempotency_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation: Option<String>,
        /// `conversation` is a group with both the sender and this holder in
        /// it ([`rooms::RoomRegistry::is_member`]). Only then does
        /// Eve share one session under it: `conversation` itself is the
        /// sender's word, and proves nothing.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        room: bool,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blob_ticket: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size_bytes: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        a2a_depth: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capabilities: Option<Vec<String>>,
        /// Provenance for turns injected by the holder rather than a real
        /// client message (e.g. a live-call delegation). Reaches Eve as a
        /// distinct auth attribute so approval/F10 policies can tell it apart.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        /// Correlation id, so an agent/bridge can log against the same trace.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trace: Option<String>,
        /// Caller-pushed per-turn context, e.g. the active per-contact speech
        /// settings. Unsigned and untrusted: reaches the agent as an auth
        /// attribute, never as instructions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<String>,
        /// When the holder admitted the message (Unix ms). The journal drops
        /// a turn past its age limit instead of replaying it, and a backend
        /// tells its model when a turn reaches it late (`LATE_TURN_MS`).
        /// Holder-injected turns (voice) are never journaled and leave it out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        received_at_ms: Option<u64>,
    },
    /// Bridge → holder: what Eve did with a `turn.in`. `accepted` (Eve has
    /// it) and `rejected` (it never will) close the turn in the journal;
    /// `failed` leaves it to be sent again.
    #[serde(rename = "turn.ack")]
    TurnAck { message_id: String, status: String },
    #[serde(rename = "reply.out")]
    ReplyOut {
        in_reply_to: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_key: Option<String>,
    },
    #[serde(rename = "reply.ack")]
    ReplyAck {
        in_reply_to: String,
        message_id: String,
        status: String,
    },
    #[serde(rename = "status.out")]
    StatusOut {
        request_id: String,
        in_reply_to: String,
        event: String,
        data: serde_json::Value,
    },
    #[serde(rename = "status.in")]
    StatusIn {
        message_id: String,
        peer_id: String,
        endpoint_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation: Option<String>,
        event: String,
        data: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trace: Option<String>,
    },
    #[serde(rename = "status.ack")]
    StatusAck {
        request_id: String,
        in_reply_to: String,
        message_id: String,
        event: String,
    },
    #[serde(rename = "input.out")]
    InputOut {
        request_id: String,
        peer_id: String,
        endpoint_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation: Option<String>,
        requests: serde_json::Value,
    },
    #[serde(rename = "input.in")]
    InputIn {
        message_id: String,
        peer_id: String,
        endpoint_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation: Option<String>,
        /// As in `turn.in`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        room: bool,
        responses: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capabilities: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trace: Option<String>,
    },
    #[serde(rename = "input.ack")]
    InputAck {
        request_id: String,
        message_id: String,
        status: String,
    },
    #[serde(rename = "peer.send")]
    PeerSendOut {
        request_id: String,
        peer_id: String,
        endpoint_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation: Option<String>,
        text: String,
        capability_ticket: serde_json::Value,
        #[serde(default)]
        a2a_depth: u8,
    },
    #[serde(rename = "peer.ack")]
    PeerSendAck {
        request_id: String,
        message_id: String,
        status: String,
    },
    #[serde(rename = "blob.fetch")]
    BlobFetch { request_id: String, ticket: String },
    #[serde(rename = "blob.result")]
    BlobResult {
        request_id: String,
        bytes_base64: String,
        size_bytes: u64,
    },
    #[serde(rename = "blob.put")]
    BlobPut { request_id: String, bytes_base64: String },
    #[serde(rename = "blob.put.result")]
    BlobPutResult {
        request_id: String,
        ticket: String,
        size_bytes: u64,
    },
    #[serde(rename = "records.drain")]
    RecordsDrain {
        request_id: String,
        peer_id: String,
        turn_id: String,
    },
    #[serde(rename = "records.drain.result")]
    RecordsDrainResult {
        request_id: String,
        records: Vec<serde_json::Value>,
    },
    #[serde(rename = "stream.append")]
    StreamAppend {
        request_id: String,
        /// Peer the delta belongs to, so a live voice backend can route it to
        /// the call's TTS (absent on older bridges).
        #[serde(default)]
        peer_id: Option<String>,
        /// The holder's reply key of the turn being answered (its
        /// `turn.in` message id). Snapshots stream to that turn's own reply
        /// target, never to wherever the peer wrote last: a 1:1 reply must
        /// not stream into a group. Absent (an older extension), only a live
        /// call's TTS gets the delta.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<String>,
        turn_id: String,
        step_index: u64,
        sequence: u64,
        text: String,
    },
    #[serde(rename = "stream.append.result")]
    StreamAppendResult { request_id: String, accepted: bool },
    /// Agent-produced PCM (s16le base64) for the active call's return leg.
    #[serde(rename = "audio.append")]
    AudioAppend {
        request_id: String,
        peer_id: String,
        /// The call the audio belongs to (`audio.frame`'s `call_id`). A chunk
        /// for a call that is no longer the peer's current one is dropped, so
        /// speech left over from a hung-up call never plays into the next.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        pcm_base64: String,
    },
    #[serde(rename = "audio.append.result")]
    AudioAppendResult { request_id: String, accepted: bool },
    /// Holder → bridge: one caller PCM frame for the live audio stream
    /// (s16le base64). The bridge fans it out to SSE subscribers.
    #[serde(rename = "audio.frame")]
    AudioFrameOut {
        peer_id: String,
        /// The caller's endpoint, where sends to them go: a phone's endpoint
        /// is not its account id (idfon-core docs/multi-device.md §5).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        endpoint_id: String,
        /// The caller's call id: a standalone engine (live-relay.mjs) keeps
        /// its per-call state under it and starts every call clean.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        call_id: String,
        pcm_base64: String,
    },
    /// Holder → bridge: the call `call_id` ended (hang-up, a newer call from
    /// the same caller, or a failed backend). Fanned out on the live audio
    /// stream after the call's last `audio.frame`, so an engine drops the
    /// call's state and aborts its in-flight turns.
    #[serde(rename = "live.call.end")]
    LiveCallEnd { peer_id: String, call_id: String },
    /// Holder → bridge: the voice pipeline this holder runs, sent once at
    /// startup so the agent can answer which model/STT/TTS it is using. The
    /// bridge caches it and serves `/voice/info` to the Eve extension.
    #[serde(rename = "voice.info")]
    VoiceInfo { info: serde_json::Value },
    /// Bridge → holder: the live engine's declared voice options (its real
    /// pipeline, POSTed to the bridge's `/voice/info`), merged into the
    /// advertised `idfon.json` catalog — the phone's Speech pickers read that
    /// catalog. Replaces the previous declaration wholesale.
    #[serde(rename = "voice.options")]
    VoiceOptionsUpdate {
        #[serde(default)]
        options: Vec<serde_json::Value>,
    },
    #[serde(rename = "live.publish")]
    LivePublish {
        request_id: String,
        path: String,
        #[serde(default)]
        loop_playback: bool,
        name: String,
        #[serde(default)]
        relay: bool,
        #[serde(default)]
        video: bool,
        quality: Option<String>,
    },
    #[serde(rename = "live.publish.result")]
    LivePublishResult {
        request_id: String,
        id: String,
        ticket: String,
    },
    #[serde(rename = "live.stop")]
    LiveStop { request_id: String, id: String },
    #[serde(rename = "live.stop.result")]
    LiveStopResult { request_id: String, id: String },
    /// Mint a fresh, subject-bound capability ticket for `subject` using the
    /// holder's own key, and return it with the holder's endpoint address
    /// (the "business card" the agent hands out, per intro).
    #[serde(rename = "ticket.issue")]
    TicketIssue {
        request_id: String,
        subject: String,
        #[serde(default)]
        capabilities: Vec<String>,
    },
    #[serde(rename = "ticket.issue.result")]
    TicketIssueResult {
        request_id: String,
        ticket: serde_json::Value,
        endpoint_addr: serde_json::Value,
    },
    #[serde(rename = "error")]
    Error {
        code: String,
        message: String,
        /// The request that failed, by the id its answer would carry. Absent
        /// for a refused inbound message, which no request waits on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    /// Catch-all for frame types this build does not know
    /// (`#[serde(other)]`): a frame from another build (a journaled turn, a
    /// version-skewed peer) decodes here instead of failing. The dispatcher
    /// skips it.
    #[serde(other)]
    Unknown,
}

impl IpcFrame {
    /// The id the bridge waits on for this request's answer.
    fn request_key(&self) -> Option<String> {
        match self {
            Self::ReplyOut { in_reply_to, .. } => Some(in_reply_to.clone()),
            Self::StatusOut { request_id, .. }
            | Self::InputOut { request_id, .. }
            | Self::PeerSendOut { request_id, .. }
            | Self::BlobFetch { request_id, .. }
            | Self::BlobPut { request_id, .. }
            | Self::RecordsDrain { request_id, .. }
            | Self::StreamAppend { request_id, .. }
            | Self::AudioAppend { request_id, .. }
            | Self::LivePublish { request_id, .. }
            | Self::LiveStop { request_id, .. }
            | Self::TicketIssue { request_id, .. } => Some(request_id.clone()),
            _ => None,
        }
    }

    /// The answer to a request that failed.
    fn request_failed(request_id: Option<String>, error: &anyhow::Error) -> Self {
        Self::Error {
            code: "ipc_request_failed".into(),
            message: error.to_string(),
            request_id,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReplyTarget {
    pub peer_id: String,
    pub endpoint_id: String,
    pub conversation: Option<String>,
    pub a2a_depth: Option<u8>,
    /// Set for a turn delegated from a live call: the reply text is also fed
    /// back to the live session as `(delegation_id, spoken_text)` so the
    /// voice model can say the result.
    pub live_commentary: Option<(String, mpsc::UnboundedSender<(String, String)>)>,
    /// Voice-injected turn: speak the reply to the live session only, never
    /// post a second (text) copy to the caller's chat. The `IDFON-CALL/1`
    /// transcript the holder sends is the single record.
    pub live_only: bool,
    /// Correlation id read from the inbound message; echoed onto replies and
    /// status so the whole exchange joins under one trace.
    pub trace: Option<String>,
    /// The live call a call turn belongs to (the caller's call id): its
    /// deltas reach that call's TTS only (`deltas::route`).
    pub call_id: Option<String>,
}

pub type Targets = Arc<Mutex<HashMap<String, ReplyTarget>>>;
type SharedJournal = Arc<std::sync::Mutex<journal::Journal>>;
type SharedStats = Arc<std::sync::Mutex<stats::Stats>>;
type SharedLanes = Arc<std::sync::Mutex<lanes::Lanes>>;

/// Locks a std mutex, recovering it after a panic elsewhere: the journal and
/// stats stay consistent entry by entry.
fn locked<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
// carried-state: scope=process, ends=each key expires after seen::SEEN_TTL; a full window evicts its oldest
type Seen = Arc<Mutex<seen::SeenMessages>>;
type RateLimits = Arc<Mutex<HashMap<String, VecDeque<Instant>>>>;
type LivePublishers = Arc<Mutex<HashMap<String, LivePublisherEntry>>>;

enum LivePublisherKind {
    Audio(idfon_media::live::LivePublisher),
    Video(Box<idfon_media::video::VideoPublisher>),
}

impl LivePublisherKind {
    fn stop(self) {
        match self {
            Self::Audio(publisher) => publisher.stop(),
            Self::Video(publisher) => publisher.stop(),
        }
    }
}

struct LivePublisherEntry {
    publisher: LivePublisherKind,
    expires_at: Instant,
}

/// Run the holder. `live_registry` is populated by the composition root with
/// the live-call handlers this build ships; the generic platform build
/// registers none.
pub async fn run(live_registry: live::LiveCallRegistry) -> Result<()> {
    // Hybrid post-quantum TLS for every client in the holder and the
    // voice-agent runner (both start here): the speech and LLM providers a
    // voice agent streams call audio to, the edge, OTLP. Also the explicit
    // process default iroh needs when ring and aws-lc are both linked.
    idfon_core::tls::install_process_default();
    // Holder diagnostics, the bridge's lines included, go to IDFON_LOG_FILE
    // when set (the serve scripts point it at the instance's `holder.log`),
    // else /tmp/idfon-holder-<pid>.log; IDFON_LOG/RUST_LOG/IROH_C_LOG control
    // the filter (default info). Essential for debugging silent subscription
    // stalls on the live-call return leg.
    let log_file = std::env::var_os("IDFON_LOG_FILE")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/tmp/idfon-holder-{}.log", std::process::id())));
    idfon_telemetry::init_file("eve-idfon", &log_file, "info");
    let cli = Cli::parse();
    let key_file = cli.key_file;
    let live_config = cli.live_config;
    match cli.mode {
        Mode::Serve {
            home,
            eve_url,
            port,
            chat_model,
            chat_instructions_file,
            chat_url,
            chat_api_key_env,
            chat_forget_after,
            allow,
            allow_file,
            ephemeral,
            blob_dir,
            reply_ticket_file,
            live_ttl_secs,
        } => {
            // Before anything binds: a backend without its secret or key
            // fails closed.
            let backend = match (eve_url, port, chat_model) {
                (Some(eve_url), Some(port), None) => Backend::Eve {
                    config: bridge::BridgeConfig::from_env(&eve_url)?,
                    port,
                },
                (None, None, Some(model)) => Backend::Chat(
                    chat::ChatConfig::new(model, chat_instructions_file.as_deref(), chat_url, chat_api_key_env)?
                        .with_forget_after(chat_forget_after.map(Duration::from_secs)),
                ),
                _ => anyhow::bail!("serve takes --eve-url URL --port PORT, or --chat-model MODEL"),
            };
            let blob_dir = blob_dir.unwrap_or_else(|| home.join("blobs"));
            let key = load_key(key_file.as_deref(), ephemeral)?;
            let reply_ticket = reply_ticket_file.map(|path| load_ticket(&path)).transpose()?;
            let live_params = load_live_params(live_config.as_deref())?;
            serve(ServeOptions {
                backend,
                home,
                allow,
                allow_file,
                key,
                blob_dir,
                reply_ticket,
                live_ttl_secs,
                live_registry: Arc::new(live_registry),
                live_params,
            })
            .await
        }
        Mode::Id => {
            let key = load_key(key_file.as_deref(), false)?;
            println!("{}", key.peer_id());
            Ok(())
        }
        Mode::Ticket {
            subject,
            public,
            capabilities,
            expires_at,
            ticket_id,
        } => {
            let key = load_key(key_file.as_deref(), false)?;
            let live_params = load_live_params(live_config.as_deref())?;
            let ticket_id = ticket_id.unwrap_or_else(|| format!("eve-ticket-{}", now_seconds()));
            let voice = voice_route_from_live_params(&live_params);
            if public
                && !live_params
                    .get("public")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
            {
                anyhow::bail!("--public needs \"public\": true in the live config, or the holder rejects it");
            }
            if let (VoiceMode::Delegated, Some(subject)) = (voice.mode, subject.as_deref()) {
                admit_delegate_caller(&live_params, subject);
            }
            let mut grants = vec![Capability::MessageReceive];
            grants.extend(capabilities.into_iter().map(Capability::new));
            println!(
                "{}",
                TicketSpec {
                    subject,
                    conversation: None,
                    capabilities: grants,
                    expires_at,
                    ticket_id,
                    voice: Some(voice),
                    path_scope: None,
                }
                .issue(&key)?
                .token()
            );
            Ok(())
        }
    }
}

fn load_live_params(path: Option<&Path>) -> Result<serde_json::Value> {
    match path {
        Some(path) => Ok(serde_json::from_slice(
            &std::fs::read(path).with_context(|| format!("read live config {}", path.display()))?,
        )
        .with_context(|| format!("parse live config {}", path.display()))?),
        None => Ok(serde_json::Value::Null),
    }
}

/// The voice routing this holder advertises on every ticket it mints. An
/// explicit `voice_route` block in the live config wins (named `voice_route`
/// because `voice` is the live session's voice id). Otherwise a holder with a
/// live config advertises `native-duplex` (it opted into a live-call handler);
/// a holder with no live config advertises `client-cascade` (its agent speaks
/// text and the caller supplies on-device STT/TTS).
/// When a delegated voice route is configured with a local delegate allow-file,
/// admit `subject` (a caller) there so a call can dial the delegate. The
/// delegate's holder reloads its allow-file while running.
fn admit_delegate_caller(params: &serde_json::Value, subject: &str) {
    if let Some(path) = params
        .get("voice_delegate_allow_file")
        .and_then(|value| value.as_str())
        .filter(|path| !path.is_empty())
    {
        admit_caller_to(path, subject);
    }
}

/// Append `subject` to a holder allow-file (idempotent).
fn admit_caller_to(path: &str, subject: &str) {
    if subject.is_empty() {
        return;
    }
    let already = std::fs::read_to_string(path)
        .map(|text| text.lines().any(|line| line.trim() == subject))
        .unwrap_or(false);
    if already {
        return;
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        use std::io::Write as _;
        let _ = writeln!(file, "{subject}");
        tracing::info!(target: "idfon.holder", subject = %subject, path = %path, "admitted voice-delegate caller");
    }
}

/// A structured, vendor-neutral description of the voice pipeline this holder
/// runs, for introspection. Derived only from known live-config keys plus the
/// agent-model env, so no vendor is baked in; the `engine` block is passed
/// through verbatim so a backend's own fields stay visible. Returned to the
/// agent over the bridge (`/voice/info`) and appended to a full-duplex
/// session's instructions, so a caller can ask what is answering.
/// `engine` is the live engine's declared options (empty at startup).
pub fn voice_info(params: &serde_json::Value, engine: &[serde_json::Value]) -> serde_json::Value {
    use serde_json::{Map, Value};
    let mut info = Map::new();
    let mode = params
        .get("voice_route")
        .and_then(|route| route.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or(if params.is_null() {
            "client-cascade"
        } else {
            "native-duplex"
        });
    info.insert("mode".into(), Value::from(mode));
    if let Some(backend) = params
        .get("backend")
        .or_else(|| params.get("engine").and_then(|engine| engine.get("kind")))
        .and_then(Value::as_str)
    {
        info.insert("backend".into(), Value::from(backend));
    }
    // `model` / `audio` live at the top level of most configs but inside
    // `voice_route` in others; read either.
    if let Some(model) = params
        .get("model")
        .or_else(|| params.get("voice_route").and_then(|route| route.get("model")))
        .and_then(Value::as_str)
    {
        info.insert("voice_model".into(), Value::from(model));
    }
    if let Some(voice) = params.get("voice").and_then(Value::as_str) {
        info.insert("voice".into(), Value::from(voice));
    }
    if let Ok(agent_model) = std::env::var("EVE_IDFON_MODEL") {
        if !agent_model.is_empty() {
            info.insert("agent_model".into(), Value::from(agent_model));
        }
    }
    if let Some(audio) = params
        .get("audio")
        .or_else(|| params.get("voice_route").and_then(|route| route.get("audio")))
        .and_then(Value::as_str)
    {
        info.insert("audio".into(), Value::from(audio));
    }
    if let Some(engine) = params.get("engine") {
        info.insert("engine".into(), engine.clone());
    }
    let options = voice_options(params, engine);
    if !options.is_empty() {
        info.insert("options".into(), Value::Array(options));
    }
    Value::Object(info)
}

/// The intro's audio layout: an explicit `audio` object wins; otherwise it
/// reports the pipeline's current truth (24 kHz mono PCM), not an assumption
/// from the station's band or source codec.
fn manifest_audio(params: &serde_json::Value) -> serde_json::Value {
    if let Some(audio) = params.get("audio").filter(|value| value.is_object()) {
        return audio.clone();
    }
    let route = voice_route_from_live_params(params);
    let sample_rate = match route.audio.as_deref() {
        Some("pcm48k") => 48_000,
        _ => 24_000,
    };
    serde_json::json!({
        "codec": "pcm_s16le",
        "sample_rate": sample_rate,
        "channels": 1,
        "layout": "mono",
    })
}

/// The agent's `idfon.json` manifest: its declared metadata with the holder's
/// resolved voice pipeline merged in. Served as a resource at path
/// `idfon.json` (`idfon://<holder>/idfon.json`) and mirrored by the bridge's
/// `/voice/info`, so the Web/MCP view and the agent's own view never drift.
pub fn idfon_manifest(params: &serde_json::Value, engine: &[serde_json::Value]) -> serde_json::Value {
    let mut manifest = params
        .get("idfon_manifest")
        .cloned()
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(object) = manifest.as_object_mut() {
        object.insert("voice".into(), voice_info(params, engine));
        // A menu contact exposes its OPML resource (docs/live-radio.md "Menu
        // contact"): served at `/menu.opml`, advertised here so callers render
        // the menu. An agent-supplied `menu` block wins.
        if !object.contains_key("menu") && params.get("opml").and_then(serde_json::Value::as_str).is_some() {
            object.insert("menu".into(), serde_json::json!({ "opml": "/menu.opml" }));
        }
        // The contact's intro: what it is and what the caller should do on open.
        // `default` is a menu path the contact chose; absent = show the menu and
        // wait for a pick.
        let menu = object.contains_key("menu");
        object
            .entry("kind")
            .or_insert_with(|| serde_json::Value::from(if menu { "menu" } else { "station" }));
        // The contact's declared output layout. The pipeline is mono 24 kHz
        // today; a live config can override this once the stream backend and
        // the app's renderer carry the layout (FM stereo, 5.1, ...).
        object.entry("audio").or_insert_with(|| manifest_audio(params));
        if menu {
            if let Some(default) = params
                .get("default")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                object
                    .entry("default")
                    .or_insert_with(|| serde_json::Value::from(default));
            }
        }
    }
    manifest
}

/// The catalog of selectable voice options a holder advertises. Defaults are
/// derived from the live config; the live engine's declaration (the bridge's
/// `voice.options`, its real pipeline) merges over them by `id`; an
/// agent-supplied manifest (`params.idfon_manifest.voice.options`, injected by
/// the serve tooling from the agent's `idfon.json`) merges last, so an agent
/// can integrate (keep a default) or override (replace an entry) per option.
pub fn voice_options(params: &serde_json::Value, engine: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let agent = params
        .get("idfon_manifest")
        .and_then(|manifest| manifest.get("voice"))
        .and_then(|voice| voice.get("options"))
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let options = merge_voice_options(derived_voice_options(params), engine);
    merge_voice_options(options, &agent)
}

/// Merge `overlay` over `base` by `id`: an existing entry is replaced, a new
/// one appended. Entries without an `id` are ignored.
pub fn merge_voice_options(base: Vec<serde_json::Value>, overlay: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut options = base;
    for option in overlay {
        let Some(id) = option.get("id").and_then(serde_json::Value::as_str) else {
            continue;
        };
        match options
            .iter()
            .position(|existing| existing.get("id").and_then(serde_json::Value::as_str) == Some(id))
        {
            Some(index) => options[index] = option.clone(),
            None => options.push(option.clone()),
        }
    }
    options
}

/// Holder-config-derived defaults. An explicit `voice_options` array wins;
/// otherwise one option per configured half (`engine.stt` / `engine.tts`), or a
/// single `full-duplex` option when the config names a model and no engine.
fn derived_voice_options(params: &serde_json::Value) -> Vec<serde_json::Value> {
    use serde_json::{json, Value};
    if let Some(explicit) = params.get("voice_options").and_then(Value::as_array) {
        return explicit.clone();
    }
    if let Some(engine) = params.get("engine").filter(|value| !value.is_null()) {
        let split = engine.get("stt").is_some() || engine.get("tts").is_some();
        if split {
            return ["stt", "tts"]
                .iter()
                .filter_map(|kind| engine.get(kind).map(|block| engine_option(kind, block)))
                .collect();
        }
        // One provider serves both halves; offer it in both slots.
        return vec![engine_option("stt", engine), engine_option("tts", engine)];
    }
    if let Some(model) = params.get("model").and_then(Value::as_str) {
        return vec![json!({
            "id": model,
            "kind": "full-duplex",
            // Model label convention: "<model> (cloud)" for a holder-side
            // engine, "<model> (on-device)" for a client-side one, and
            // "Apple Built-in" for Apple's own STT/TTS (see SpeechEngine.swift).
            "label": format!("{model} (cloud)"),
            "side": "server",
            "backend": params.get("backend").and_then(Value::as_str),
            "model": model,
        })];
    }
    Vec::new()
}

/// One derived option from an engine block: a stable id and a display label.
fn engine_option(kind: &str, block: &serde_json::Value) -> serde_json::Value {
    use serde_json::{json, Value};
    let provider = block
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("openai-compatible");
    let model = block
        .get("model")
        .or_else(|| block.get("stt_model"))
        .or_else(|| block.get("tts_model"))
        .and_then(Value::as_str);
    // Derived options are holder-side (remote), so they read "<model> (cloud)".
    let (id, label) = match model {
        Some(model) => (format!("{provider}:{model}"), format!("{model} (cloud)")),
        None => (provider.to_string(), format!("{provider} (cloud)")),
    };
    json!({
        "id": id,
        "kind": kind,
        "label": label,
        "side": "server",
        "provider": provider,
        "model": model,
    })
}

fn voice_route_from_live_params(params: &serde_json::Value) -> VoiceRoute {
    if let Some(voice) = params.get("voice_route") {
        if let Ok(route) = serde_json::from_value::<VoiceRoute>(voice.clone()) {
            return route;
        }
    }
    if params.is_null() {
        return VoiceRoute::default();
    }
    VoiceRoute {
        mode: VoiceMode::NativeDuplex,
        // Holder-declared codec; default to the live PCM profile when the
        // config doesn't name one, so the caller never has to guess.
        audio: params
            .get("audio")
            .and_then(|value| value.as_str())
            .map(str::to_owned)
            .or_else(|| Some("pcm24k".to_owned())),
        model: params.get("model").and_then(|value| value.as_str()).map(str::to_owned),
        // The rest default, so a field core adds needs no change here.
        ..VoiceRoute::default()
    }
}

fn load_ticket(path: &Path) -> Result<CapabilityTicket> {
    let token = std::fs::read_to_string(path).with_context(|| format!("read ticket {}", path.display()))?;
    CapabilityTicket::decode(token.trim()).with_context(|| format!("parse ticket {}", path.display()))
}

fn load_key(path: Option<&Path>, ephemeral: bool) -> Result<IdentityKey> {
    let value = match path {
        Some(path) => Some(std::fs::read_to_string(path).with_context(|| format!("read key file {}", path.display()))?),
        None => std::env::var("EVE_IDFON_KEY").ok(),
    };
    match value.filter(|value| !value.trim().is_empty()) {
        Some(value) => idfon_core::IdentityKey::decode(value.trim())
            .ok_or_else(|| anyhow!("invalid key: expected 64 hex characters")),
        None if ephemeral => {
            tracing::warn!(target: "idfon.holder", "no stable key; using an ephemeral identity");
            Ok(idfon_core::IdentityKey::generate())
        }
        None => Err(anyhow!(
            "no key configured; pass --key-file, EVE_IDFON_KEY, or --ephemeral"
        )),
    }
}

/// The blob endpoint's key, kept in the holder's home (`blob.key`, owner-only)
/// so the endpoint id survives a restart: blob tickets handed out earlier keep
/// resolving, and a relay that admits endpoints by id (idfon-edge relay-auth)
/// admits it once.
fn blob_key(home: &Path) -> Result<iroh::SecretKey> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let path = home.join("blob.key");
    let key = match std::fs::read_to_string(&path) {
        Ok(text) => IdentityKey::decode(text.trim())
            .ok_or_else(|| anyhow!("invalid key in {}: expected 64 hex characters", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let key = IdentityKey::generate();
            std::fs::create_dir_all(home).with_context(|| format!("create {}", home.display()))?;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .and_then(|mut file| file.write_all(key.encode().as_bytes()))
                .with_context(|| format!("write {}", path.display()))?;
            key
        }
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    Ok(iroh::SecretKey::from_bytes(&key.secret_bytes()))
}

/// Who answers the holder's turns.
enum Backend {
    /// The in-process bridge to the agent's Eve server.
    Eve { config: bridge::BridgeConfig, port: u16 },
    /// The holder's own chat backend (`chat.rs`).
    Chat(chat::ChatConfig),
}

/// A [`Backend`] once its port is bound or its history opened.
enum Ready {
    Eve(bridge::BridgeConfig, TcpListener),
    Chat(chat::ChatBackend),
}

struct ServeOptions {
    backend: Backend,
    home: PathBuf,
    allow: Vec<String>,
    allow_file: Option<PathBuf>,
    key: IdentityKey,
    blob_dir: PathBuf,
    reply_ticket: Option<CapabilityTicket>,
    live_ttl_secs: u64,
    live_registry: Arc<live::LiveCallRegistry>,
    live_params: serde_json::Value,
}

async fn serve(options: ServeOptions) -> Result<()> {
    let ServeOptions {
        backend,
        home,
        allow,
        allow_file,
        key,
        blob_dir,
        reply_ticket,
        live_ttl_secs,
        live_registry,
        live_params,
    } = options;
    // Bind first, so a taken port or a bad home fails the start at once.
    let ready = match backend {
        Backend::Eve { config, port } => {
            // Loopback only: the routes hand out cards and send as the agent.
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
                .await
                .with_context(|| format!("bind bridge port 127.0.0.1:{port}"))?;
            Ready::Eve(config, listener)
        }
        Backend::Chat(config) => Ready::Chat(chat::ChatBackend::open(config, &home)?),
    };
    let transport = Arc::new(
        IrohTransport::builder()
            .identity(&key)
            .port_from_config()
            .bind()
            .await
            .context("bind iroh endpoint")?,
    );
    let blob_store = FsStore::load(&blob_dir).await.context("load blob store")?;
    let blob_endpoint = idfon_core::relay::endpoint_builder()?
        .secret_key(blob_key(&home)?)
        .bind()
        .await
        .context("bind blob endpoint")?;
    let blob_router = Router::builder(blob_endpoint.clone())
        .accept(BLOBS_ALPN, BlobsProtocol::new(blob_store.as_ref(), None))
        .spawn();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), blob_endpoint.online()).await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), transport.endpoint().online()).await;
    // The agent's `idfon.json` as a resource over `idfon/http3/1`, so
    // `idfon://<holder>/idfon.json` resolves through the gateway and the same
    // object is available to MCP/Web consumers. The holder's own pipeline is
    // static for its lifetime; the live engine's declaration arrives later as
    // `voice.options` and is merged in per request, so the phone's pickers
    // see the server-side engines as soon as the engine declares them.
    let engine_options = Arc::new(tokio::sync::RwLock::new(Vec::<serde_json::Value>::new()));
    // A menu contact's OPML resource (`/menu.opml`), from the same `opml`
    // config the stream backend plays: the app renders it and sends `show=`
    // selections back. Served per request so an edit lands without a restart.
    use axum::response::IntoResponse;
    let mut manifest_router = axum::Router::new().route(
        "/idfon.json",
        axum::routing::get({
            let live_params = live_params.clone();
            let engine_options = Arc::clone(&engine_options);
            move || {
                let live_params = live_params.clone();
                let engine_options = Arc::clone(&engine_options);
                async move {
                    let engine = engine_options.read().await.clone();
                    axum::Json(idfon_manifest(&live_params, &engine))
                }
            }
        }),
    );
    if let Some(opml) = live_params
        .get("opml")
        .and_then(serde_json::Value::as_str)
        .map(std::path::PathBuf::from)
    {
        manifest_router = manifest_router.route(
            "/menu.opml",
            axum::routing::get(move || {
                let opml = opml.clone();
                async move {
                    match tokio::fs::read(&opml).await {
                        Ok(bytes) => (
                            [(axum::http::header::CONTENT_TYPE, "text/x-opml; charset=utf-8")],
                            bytes,
                        )
                            .into_response(),
                        Err(_) => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }),
        );
    }
    let _manifest_h3 = idfon_h3::serve_router(&transport, manifest_router);
    println!(
        "{}",
        serde_json::to_string(&transport.endpoint().addr()).context("serialize endpoint ticket")?
    );
    tracing::info!(
        target: "idfon.holder",
        identity = %transport.endpoint().id(),
        blob = %blob_endpoint.id(),
        "serving"
    );

    // Turns and their reply targets survive a restart (journal.rs); timings
    // feed each agent's idle timeout (stats.rs). Both live in the instance's
    // home. The groups load first: they decide which old targets the journal
    // keeps at open (rooms.rs).
    rooms::registry().load(&home, &key.peer_id());
    let journal: SharedJournal = Arc::new(std::sync::Mutex::new(journal::Journal::open(&home)?));
    // Opened now, not at the first call, so its sweep heals what earlier runs
    // left at start (records.rs).
    let _ = records::store();
    let stats: SharedStats = Arc::new(std::sync::Mutex::new(stats::Stats::new(home.join("stats.jsonl"))));
    let targets: Targets = Arc::new(Mutex::new(
        locked(&journal)
            .targets()
            .map(|(key, saved)| (key.clone(), saved.to_target()))
            .collect(),
    ));

    let (out_tx, out_rx) = mpsc::channel(64);
    let (reply_tx, mut reply_rx) = mpsc::channel(64);
    // Either backend keeps its channel ends for good, so the frame loop below
    // runs until the process is killed. An Eve outage is only failed
    // deliveries, which the journal resends.
    match ready {
        Ready::Eve(config, listener) => bridge::spawn(config, listener, out_rx, reply_tx)?,
        Ready::Chat(backend) => backend.spawn(out_rx, reply_tx)?,
    }
    // Sends every open turn again until the backend takes it: at once for turns left
    // open by the last run, then with backoff (journal.rs).
    let resend = {
        let journal = Arc::clone(&journal);
        let out_tx = out_tx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                interval.tick().await;
                let frames = locked(&journal).due(Instant::now(), now_ms());
                for frame in frames {
                    if out_tx.send(frame).await.is_err() {
                        return;
                    }
                }
            }
        })
    };
    // A journaled reply target ends MAX_TARGET_AGE after its turn, unless it
    // is a room member's latest (journal.rs).
    // (A live call's are dropped when the map is full, in handle_message.)
    let target_sweep = {
        let journal = Arc::clone(&journal);
        let targets = Arc::clone(&targets);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            loop {
                interval.tick().await;
                let expired = locked(&journal).expire_targets(now_ms());
                if expired.is_empty() {
                    continue;
                }
                let mut targets = targets.lock().await;
                for key in &expired {
                    targets.remove(key);
                }
                tracing::info!(target: "idfon.holder", expired = expired.len(), "aged reply targets dropped");
            }
        })
    };
    let seen = Seen::default();
    let rate_limits = RateLimits::default();
    let live_publishers: LivePublishers = Arc::new(Mutex::new(HashMap::new()));
    let live_cleanup = {
        let live_publishers = Arc::clone(&live_publishers);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            loop {
                interval.tick().await;
                cleanup_live_publishers(&live_publishers).await;
            }
        })
    };
    let holder_peer_id = key.peer_id();
    let lanes = SharedLanes::default();
    // Advertised on every ticket this holder mints and used to decide whether
    // inbound live controls should reach a registered live-call handler.
    let voice_route = voice_route_from_live_params(&live_params);
    // Tell the bridge (and through it the agent) what pipeline this holder
    // runs, so a caller can ask which model/STT/TTS is answering. Best-effort:
    // a bridge that ignores the frame just gets no introspection.
    let _ = out_tx
        .send(IpcFrame::VoiceInfo {
            info: voice_info(&live_params, &[]),
        })
        .await;
    let delegate_allow_file = live_params
        .get("voice_delegate_allow_file")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    // Senders admitted dynamically while running (e.g. an agency provisioner
    // inviting a caller) are unioned with the static --allow list from the
    // allow-file, which the holder reloads while running.
    let static_allow = allow;
    let mut initial = static_allow.clone();
    if let Some(path) = &allow_file {
        initial.extend(load_allow_file(path));
    }
    initial.sort();
    initial.dedup();
    let allow: Arc<RwLock<Vec<String>>> = Arc::new(RwLock::new(initial));
    if let Some(path) = allow_file.clone() {
        let allow = Arc::clone(&allow);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(500));
            loop {
                interval.tick().await;
                let next = merge_allow(&static_allow, &load_allow_file(&path));
                let mut guard = allow.write().await;
                if *guard != next {
                    *guard = next;
                }
            }
        });
    }
    let transport_task = {
        let transport = Arc::clone(&transport);
        let inbound = Inbound {
            targets: Arc::clone(&targets),
            seen: Arc::clone(&seen),
            rate_limits: Arc::clone(&rate_limits),
            out_tx: out_tx.clone(),
            allow: Arc::clone(&allow),
            holder_peer_id: holder_peer_id.clone(),
            transport: Arc::clone(&transport),
            key: key.clone(),
            live_registry: Arc::clone(&live_registry),
            live_params: live_params.clone(),
            journal: Arc::clone(&journal),
            stats: Arc::clone(&stats),
            lanes: Arc::clone(&lanes),
        };
        tokio::spawn(async move {
            transport
                .serve_with_peer(move |message, remote_id| {
                    // One span per admitted crossing: the OTel trace root for
                    // this process, continuing the sender's trace when present.
                    let span = tracing::info_span!(
                        "idfon.seam",
                        direction = "in",
                        kind = "message",
                        message_id = %message.message_id,
                        peer_id = %message.sender.peer_id,
                        trace = ?message.trace,
                        telemetry = ?message.telemetry,
                    );
                    idfon_telemetry::set_remote_parent(&span, message.trace.as_deref());
                    handle_message(message, remote_id.to_string(), inbound.clone()).instrument(span)
                })
                .await
        })
    };

    let blob_fetches = Arc::new(tokio::sync::Semaphore::new(MAX_BLOB_FETCHES));
    let outbound = Outbound {
        key: key.clone(),
        transport: Arc::clone(&transport),
        targets: Arc::clone(&targets),
        journal: Arc::clone(&journal),
        reply_ticket: reply_ticket.clone(),
        out_tx: out_tx.clone(),
    };
    while let Some(frame) = reply_rx.recv().await {
        let request_key = frame.request_key();
        if let IpcFrame::ReplyOut { in_reply_to, .. } = &frame {
            let turn = in_reply_to.split_once('|').map_or(in_reply_to.as_str(), |(key, _)| key);
            locked(&stats).reply(turn, Instant::now());
        }
        if let Some(peer) = outbound.recipient(&frame).await {
            let outbound = outbound.clone();
            locked(&lanes).run(&peer, async move {
                if let Err(error) = outbound.send(frame).await {
                    let _ = outbound
                        .out_tx
                        .send(IpcFrame::request_failed(request_key, &error))
                        .await;
                }
            });
            continue;
        }
        let result = match frame {
            IpcFrame::TurnAck { message_id, status } => match status.as_str() {
                "accepted" | "rejected" => {
                    if status == "rejected" {
                        tracing::warn!(target: "idfon.holder", message_id = %message_id, "Eve refused the turn");
                    }
                    locked(&journal)
                        .delivered(&message_id)
                        .context("journal delivered turn")
                }
                _ => {
                    tracing::warn!(target: "idfon.holder", message_id = %message_id, status = %status, "turn not delivered; will resend");
                    Ok(())
                }
            },
            // Not over the network: a reply for a live call's own speaker, or
            // one whose target is gone.
            IpcFrame::ReplyOut { .. }
            | IpcFrame::StatusOut { .. }
            | IpcFrame::InputOut { .. }
            | IpcFrame::PeerSendOut { .. } => outbound.send(frame).await,
            IpcFrame::BlobFetch { request_id, ticket } => {
                // Off this loop, which carries every peer's replies: a sender
                // that answers slowly, or not at all, holds up only its own turn.
                let (store, slots, out_tx) = (blob_store.clone(), Arc::clone(&blob_fetches), out_tx.clone());
                tokio::spawn(async move {
                    let _slot = slots.acquire_owned().await;
                    let answer = match fetch_blob(&ticket, &store, MAX_BLOB_FETCH_BYTES).await {
                        Ok(bytes) => {
                            tracing::info!(target: "idfon.holder", bytes = bytes.len(), "attachment fetched");
                            IpcFrame::BlobResult {
                                request_id,
                                size_bytes: bytes.len() as u64,
                                bytes_base64: BASE64.encode(bytes),
                            }
                        }
                        Err(error) => IpcFrame::request_failed(Some(request_id), &error),
                    };
                    let _ = out_tx.send(answer).await;
                });
                Ok(())
            }
            IpcFrame::BlobPut {
                request_id,
                bytes_base64,
            } => handle_blob_put(request_id, bytes_base64, &blob_store, &blob_endpoint, out_tx.clone()).await,
            IpcFrame::RecordsDrain {
                request_id,
                peer_id,
                turn_id,
            } => {
                let records = records::store()
                    .drain(&peer_id, &turn_id)
                    .into_iter()
                    .filter_map(|record| serde_json::to_value(record).ok())
                    .collect();
                out_tx
                    .send(IpcFrame::RecordsDrainResult { request_id, records })
                    .await
                    .map_err(|_| anyhow!("turn backend disconnected"))
            }
            IpcFrame::StreamAppend {
                request_id,
                peer_id,
                reply_to,
                turn_id,
                step_index,
                sequence,
                text,
            } => {
                // F11: deliver agent-output deltas to the active voice call's
                // TTS (clause batching + retry dedupe live in `idfon-voice`
                // `StreamingSpeaker`). No subscriber => accept and log, as
                // before, so the transport stays exercised for text turns.
                let accepted = !text.is_empty();
                if accepted {
                    let routed = match delta_route_for(&targets, reply_to.as_deref(), peer_id.as_deref()).await {
                        DeltaRoute::Call { peer, call_id } => deltas::route(
                            &peer,
                            call_id.as_deref(),
                            (turn_id.clone(), step_index, sequence, text.clone()),
                        ),
                        // Client cascade: the calling app owns the mouth —
                        // forward the delta as a throttled IDFON-CALL/1
                        // transcript snapshot (the unit stream) so it can
                        // speak chunk-per-chunk and upsert the bubble.
                        DeltaRoute::Snapshot { peer, route } => {
                            let (outbound, lane) = (outbound.clone(), peer.clone());
                            locked(&lanes).run(&lane, async move {
                                cascade::push_and_send(
                                    &outbound.key,
                                    &*outbound.transport,
                                    outbound.reply_ticket.as_ref(),
                                    &peer,
                                    &route,
                                    &turn_id,
                                    step_index,
                                    sequence,
                                    &text,
                                )
                                .await;
                                let result = IpcFrame::StreamAppendResult { request_id, accepted };
                                let _ = outbound.out_tx.send(result).await;
                            });
                            continue;
                        }
                        DeltaRoute::Drop => false,
                    };
                    if !routed {
                        tracing::info!(
                            target: "idfon.holder",
                            turn_id = %turn_id,
                            step = step_index,
                            seq = sequence,
                            chars = text.chars().count(),
                            "stream delta not routed"
                        );
                    }
                }
                out_tx
                    .send(IpcFrame::StreamAppendResult { request_id, accepted })
                    .await
                    .map_err(|_| anyhow!("turn backend disconnected"))
            }
            IpcFrame::AudioAppend {
                request_id,
                peer_id,
                call_id,
                pcm_base64,
            } => {
                let accepted = BASE64
                    .decode(&pcm_base64)
                    .ok()
                    .map(|bytes| {
                        let samples: Vec<i16> = bytes
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|pair| i16::from_le_bytes(*pair))
                            .collect();
                        live_audio::append(&peer_id, call_id.as_deref(), samples)
                    })
                    .unwrap_or(false);
                out_tx
                    .send(IpcFrame::AudioAppendResult { request_id, accepted })
                    .await
                    .map_err(|_| anyhow!("turn backend disconnected"))
            }
            IpcFrame::LivePublish {
                request_id,
                path,
                loop_playback,
                name,
                relay,
                video,
                quality,
            } => {
                handle_live_publish(
                    request_id,
                    &home.join(LIVE_DIR),
                    &path,
                    loop_playback,
                    name,
                    relay,
                    video,
                    quality,
                    live_ttl_secs,
                    &live_publishers,
                    out_tx.clone(),
                )
                .await
            }
            IpcFrame::LiveStop { request_id, id } => {
                handle_live_stop(request_id, id, &live_publishers, out_tx.clone()).await
            }
            IpcFrame::TicketIssue {
                request_id,
                subject,
                capabilities,
            } => {
                handle_ticket_issue(
                    request_id,
                    subject,
                    capabilities,
                    &key,
                    &transport,
                    &voice_route,
                    delegate_allow_file.as_deref(),
                    out_tx.clone(),
                )
                .await
            }
            IpcFrame::VoiceOptionsUpdate { options } => {
                // The live engine's real pipeline, forwarded by the bridge —
                // it becomes the advertised catalog the phone's pickers read.
                *engine_options.write().await = options;
                Ok(())
            }
            IpcFrame::Unknown => {
                // Forward compatibility: skip what this build does not know
                // instead of dropping the consumer connection.
                tracing::warn!(target: "idfon.holder", "unknown frame skipped");
                Ok(())
            }
            _ => Err(anyhow!("unexpected frame from the turn backend")),
        };
        if let Err(error) = result {
            let _ = out_tx.send(IpcFrame::request_failed(request_key, &error)).await;
        }
    }

    resend.abort();
    target_sweep.abort();
    transport_task.abort();
    let _ = transport_task.await;
    live_cleanup.abort();
    let _ = live_cleanup.await;
    stop_all_live_publishers(&live_publishers).await;
    let _ = blob_router.shutdown().await;
    blob_endpoint.close().await;
    // Flush buffered OTLP spans on a clean shutdown (no-op without the exporter).
    idfon_telemetry::shutdown();
    Ok(())
}

/// Static allow entries unioned with the allow-file's, sorted and deduped.
fn merge_allow(static_allow: &[String], file_allow: &[String]) -> Vec<String> {
    let mut merged = static_allow.to_vec();
    merged.extend_from_slice(file_allow);
    merged.sort();
    merged.dedup();
    merged
}

/// Trimmed, non-empty, sorted, deduped sender ids from an allow-file. A
/// missing file is empty (deny-all additions).
fn load_allow_file(path: &Path) -> Vec<String> {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut peers: Vec<String> = contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    peers.sort();
    peers.dedup();
    peers
}

/// What every inbound message handler shares: one clone per message.
#[derive(Clone)]
struct Inbound {
    targets: Targets,
    seen: Seen,
    rate_limits: RateLimits,
    out_tx: mpsc::Sender<IpcFrame>,
    // carried-state: scope=setting, ends=the --allow-file reload replaces it while the holder runs
    allow: Arc<RwLock<Vec<String>>>,
    holder_peer_id: String,
    transport: Arc<IrohTransport>,
    key: IdentityKey,
    live_registry: Arc<live::LiveCallRegistry>,
    live_params: serde_json::Value,
    journal: SharedJournal,
    stats: SharedStats,
    lanes: SharedLanes,
}

/// Puts a message in a group through the gate, and a group state in the
/// holder's copy (rooms.rs), before anything else reads either; sends the
/// sender the state they lack. Returns the turn for having been added.
fn judge_in_group(
    inbound: &Inbound,
    message: &MessageEnvelope,
    remote_endpoint_id: &str,
    admitted: bool,
) -> std::result::Result<Option<String>, HolderError> {
    let Some(group) = message.conversation.as_deref().filter(|id| rooms::is_group(id)) else {
        return Ok(None);
    };
    let MessageContent::Text { text } = &message.content;
    let sender = &message.sender.peer_id;
    let state = GroupState::decode(text).filter(|state| state.id == group);
    if state.is_none() && GroupState::is_state(text) {
        tracing::warn!(target: "idfon.holder", message_id = %message.message_id, peer_id = %sender, "group state not readable; ignored");
        return Ok(None);
    }
    let verdict = rooms::registry().judge(
        &inbound.holder_peer_id,
        &rooms::Said {
            group,
            sender,
            state: state.as_ref(),
            digest: message.group_digest.as_deref(),
            admitted,
        },
    );
    if state.is_some() || verdict.refused.is_some() || verdict.answer.is_some() {
        tracing::info!(
            target: "idfon.holder",
            message_id = %message.message_id,
            peer_id = %sender,
            group = %group,
            state = state.is_some(),
            refused = ?verdict.refused,
            joined = verdict.joined.is_some(),
            answered = verdict.answer.is_some(),
            "group message judged"
        );
    }
    if let Some(answer) = verdict.answer {
        send_state(inbound, sender.clone(), remote_endpoint_id, group.to_owned(), answer);
    }
    match verdict.refused {
        Some(rooms::Refusal::Out) => Err(HolderError::NotInGroup),
        Some(rooms::Refusal::NotYet) => Err(HolderError::NotInGroupYet),
        None => Ok(verdict.joined),
    }
}

/// Sends `peer` a group state in their own queue (lanes.rs), to the endpoint
/// their message came from: never to an address a state names.
fn send_state(inbound: &Inbound, peer: String, endpoint_id: &str, group: String, state: String) {
    let Ok(endpoint_id) = endpoint_id.parse::<EndpointId>() else {
        return;
    };
    let (key, transport) = (inbound.key.clone(), Arc::clone(&inbound.transport));
    let lane = peer.clone();
    locked(&inbound.lanes).run(&lane, async move {
        let message_id = next_message_id("eve_group_");
        let sent = match sign_message(
            &key,
            key.peer_id(),
            message_id.clone(),
            MessageContent::Text { text: state },
            message_id,
            Some(group.clone()),
        ) {
            Ok(envelope) => lanes::send(&*transport, &EndpointAddr::new(endpoint_id), &envelope)
                .await
                .map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };
        if let Err(error) = sent {
            tracing::warn!(target: "idfon.holder", peer_id = %peer, group = %group, error = %error, "group state not delivered");
            rooms::registry().unanswered(&group, &peer);
        }
    });
}

async fn handle_message(
    message: MessageEnvelope,
    remote_endpoint_id: String,
    inbound: Inbound,
) -> std::result::Result<MessageAck, TransportError> {
    let MessageContent::Text { text: wire_text } = &message.content;
    let is_state = GroupState::is_state(wire_text);
    // Who is in a group changes it, with the holder's ticket or without: a
    // state costs the agent no turn, and a member it can't hear from would
    // take someone out who then still writes to it.
    let from_member = is_state
        && message
            .conversation
            .as_deref()
            .is_some_and(|group| rooms::registry().is_member(group, &message.sender.peer_id));
    let Inbound {
        targets,
        seen,
        rate_limits,
        out_tx,
        allow,
        holder_peer_id,
        transport: transport_for_calls,
        key: key_for_calls,
        live_registry,
        live_params,
        journal,
        stats,
        ..
    } = inbound.clone();
    let decoded = message
        .capability_ticket
        .as_deref()
        .and_then(|token| CapabilityTicket::decode(token).ok());
    let ticket = {
        let allow = allow.read().await;
        let public = live_params
            .get("public")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        match validate_message(&message, &remote_endpoint_id, allow.as_slice(), &holder_peer_id, public) {
            Ok(ticket) => Some(ticket),
            // Signed, and from the endpoint it names: checked before these.
            Err(HolderError::CapabilityDenied | HolderError::ExpiredTicket) if from_member => None,
            Err(error) => {
                tracing::warn!(
                    target: "idfon.holder",
                    message_id = %message.message_id,
                    sender = %message.sender.peer_id,
                    signed_endpoint = %message.sender.endpoint_id,
                    remote_endpoint = %remote_endpoint_id,
                    ticket_issuer = ?decoded.as_ref().map(|ticket| ticket.issuer()),
                    ticket_subject = ?decoded.as_ref().and_then(|ticket| ticket.subject()),
                    error = %error,
                    "rejected message"
                );
                let _ = out_tx
                    .send(IpcFrame::Error {
                        code: error.code().into(),
                        message: error.to_string(),
                        request_id: None,
                    })
                    .await;
                return Ok(error.reject(message.message_id));
            }
        }
    };
    if is_state && !admit_message(&rate_limits, &message.sender.peer_id).await {
        return Ok(HolderError::RateLimited.reject(message.message_id));
    }
    let joined = match judge_in_group(&inbound, &message, &remote_endpoint_id, ticket.is_some()) {
        Ok(joined) => joined,
        Err(refused) => return Ok(refused.reject(message.message_id)),
    };
    let (wire_text, ticket) = match (joined, ticket) {
        // The state itself (people, addresses, a photo) is never a turn: the
        // agent answered it to the whole group at every rename. Only being
        // added is one, in words.
        (Some(note), Some(ticket)) => (note, ticket),
        (None, Some(ticket)) if !is_state => (wire_text.clone(), ticket),
        _ => {
            return Ok(MessageAck {
                message_id: message.message_id,
                status: AckStatus::Accepted,
            })
        }
    };
    // Presence, typing, receipts and the like are about the person, not a
    // turn: acknowledge and drop them before rate limits or the agent see
    // them (an agent answered every 100 s presence ping with a reply).
    if let Some(kind) = ambient_envelope(&wire_text) {
        tracing::debug!(
            target: "idfon.holder",
            message_id = %message.message_id,
            peer_id = %message.sender.peer_id,
            kind,
            "ambient envelope dropped"
        );
        return Ok(MessageAck {
            message_id: message.message_id,
            status: AckStatus::Accepted,
        });
    }
    let (text, a2a_depth) = parse_a2a_envelope(&wire_text)
        .map(|envelope| (envelope.text, Some(envelope.depth)))
        .unwrap_or((wire_text.clone(), None));
    let text = strip_annotation_envelopes(&text);
    if a2a_depth.is_some() && !ticket.capabilities().contains(&Capability::new("agent.receive")) {
        let error = HolderError::AgentCapabilityDenied;
        let _ = out_tx
            .send(IpcFrame::Error {
                code: error.code().into(),
                message: error.to_string(),
                request_id: None,
            })
            .await;
        return Ok(error.reject(message.message_id));
    }
    // Call controls are not turns: listeners tuning in cost no model call.
    let stranger_turn = ticket.subject().is_none() && live::capability_for_control(&text).is_none();
    if !admit_message(&rate_limits, &message.sender.peer_id).await
        || (stranger_turn && !admit_public_turn(&rate_limits).await)
    {
        let error = HolderError::RateLimited;
        let _ = out_tx
            .send(IpcFrame::Error {
                code: error.code().into(),
                message: error.to_string(),
                request_id: None,
            })
            .await;
        return Ok(error.reject(message.message_id));
    }
    let attachment = parse_data_envelope(&text);
    // Who writes in a conversation that is no group (rooms.rs): it gates voice
    // (1:1 only, and a threaded 1:1 sets `conversation` too).
    if let Some(conversation) = message.conversation.as_ref().filter(|id| !rooms::is_group(id)) {
        rooms::registry().observe(conversation, &message.sender.peer_id);
    }
    let key = (message.sender.peer_id.clone(), message.idempotency_key.clone());
    let admitted = seen.lock().await.admit(key.clone(), &wire_text, Instant::now());
    match admitted {
        seen::Seen::New => {}
        seen::Seen::Conflict => {
            let error = HolderError::IdempotencyConflict;
            let _ = out_tx
                .send(IpcFrame::Error {
                    code: error.code().into(),
                    message: error.to_string(),
                    request_id: None,
                })
                .await;
            return Ok(error.reject(message.message_id));
        }
        seen::Seen::Duplicate => {
            if text.starts_with(idfon_protocol::live_control::LIVE_PREFIX) {
                tracing::info!(
                    target: "idfon.holder",
                    peer_id = %message.sender.peer_id,
                    idempotency_key = %message.idempotency_key,
                    "duplicate live control ignored"
                );
            }
            return Ok(MessageAck {
                message_id: message.message_id,
                status: AckStatus::Duplicate,
            });
        }
    }
    let room = message
        .conversation
        .as_deref()
        .is_some_and(|conversation| rooms::registry().is_member(conversation, &message.sender.peer_id));

    // Canonical boundary event: one structured line per admitted crossing, so
    // triage can join daemon/agent/holder logs on message_id / peer_id.
    tracing::info!(
        target: "idfon.seam",
        direction = "in",
        kind = "message",
        message_id = %message.message_id,
        peer_id = %message.sender.peer_id,
        endpoint_id = %remote_endpoint_id,
        conversation = message.conversation.as_deref().unwrap_or(""),
        a2a_depth = a2a_depth.unwrap_or(0),
        attachment = attachment.is_some(),
        trace = ?message.trace,
        telemetry = ?message.telemetry,
        "boundary"
    );

    // Deduplicate call controls before they mutate the active session; transport
    // retries must not replace a call that is already running. Voice is 1:1
    // only; room membership is recorded per inbound message (below) and the
    // room check lives in the registered live-call handler, which falls through
    // to a text turn for a room.
    if let Some(capability) = live::capability_for_control(&text) {
        // Only a holder that terminates audio itself (native full-duplex or the
        // server-side cascade) may intercept a call; a text-only holder
        // (voice.mode = client-cascade) falls through to an ordinary text turn
        // so the caller's on-device STT/TTS drives it.
        let voice_mode = voice_route_from_live_params(&live_params).mode;
        if !matches!(
            voice_mode,
            VoiceMode::NativeDuplex | VoiceMode::ServerCascade | VoiceMode::Broadcast
        ) {
            tracing::info!(
                target: "idfon.holder",
                voice_mode = ?voice_mode,
                message_id = %message.message_id,
                "live control ignored (text turn)"
            );
        } else if let Some(handler) = live_registry.get(capability).cloned() {
            tracing::info!(
                target: "idfon.holder",
                capability = %capability,
                message_id = %message.message_id,
                idempotency_key = %message.idempotency_key,
                "dispatch live control"
            );
            let ctx = live::LiveCallContext {
                text: text.clone(),
                sender_peer_id: message.sender.peer_id.clone(),
                sender_endpoint_id: message.sender.endpoint_id.clone(),
                conversation: message.conversation.clone(),
                holder_endpoint_id: holder_peer_id.clone(),
                transport: Arc::clone(&transport_for_calls),
                key: key_for_calls.clone(),
                targets: Arc::clone(&targets),
                out_tx: out_tx.clone(),
                params: live_params.clone(),
            };
            match handler.handle(ctx).await {
                Ok(true) => {
                    return Ok(MessageAck {
                        message_id: message.message_id,
                        status: AckStatus::Accepted,
                    });
                }
                Ok(false) => {}
                Err(error) => {
                    return Err(TransportError::Failed(format!("live call failed: {error:#}")));
                }
            }
        }
    }

    if let Some((event, data)) = parse_status_envelope(&text) {
        out_tx
            .send(IpcFrame::StatusIn {
                message_id: message.message_id.clone(),
                peer_id: message.sender.peer_id.clone(),
                endpoint_id: remote_endpoint_id,
                conversation: message.conversation.clone(),
                event,
                data,
                trace: message.trace.clone(),
            })
            .await
            .map_err(|_| TransportError::Failed("turn backend disconnected".into()))?;
        return Ok(MessageAck {
            message_id: message.message_id,
            status: AckStatus::Accepted,
        });
    }

    if let Some(responses) = parse_input_response(&text) {
        out_tx
            .send(IpcFrame::InputIn {
                message_id: message.message_id.clone(),
                peer_id: message.sender.peer_id.clone(),
                endpoint_id: remote_endpoint_id,
                conversation: message.conversation.clone(),
                room,
                responses,
                capabilities: Some(
                    ticket
                        .capabilities()
                        .iter()
                        .map(|capability| capability.0.to_string())
                        .collect(),
                ),
                trace: message.trace.clone(),
            })
            .await
            .map_err(|_| TransportError::Failed("turn backend disconnected".into()))?;
        return Ok(MessageAck {
            message_id: message.message_id,
            status: AckStatus::Accepted,
        });
    }

    // Message ids are daemon-local, so two peers can legitimately both send
    // `msg_1`. The reply route must be globally unique within this holder.
    let reply_key = format!("{}:{}", message.sender.peer_id, message.message_id);
    let saved = journal::SavedTarget {
        peer_id: message.sender.peer_id.clone(),
        endpoint_id: remote_endpoint_id.clone(),
        conversation: message.conversation.clone(),
        a2a_depth,
        trace: message.trace.clone(),
    };
    let frame = IpcFrame::TurnIn {
        message_id: reply_key.clone(),
        peer_id: message.sender.peer_id.clone(),
        endpoint_id: remote_endpoint_id.clone(),
        idempotency_key: message.idempotency_key.clone(),
        conversation: message.conversation.clone(),
        room,
        // Keep the original envelope text when the attachment type has no
        // byte size (e.g. recordings carry duration_ms instead) so the
        // agent sees the full metadata rather than "0 bytes".
        text: match &attachment {
            Some((_, Some(size))) if *size > MAX_BLOB_FETCH_BYTES => {
                format!("Attached file ({size} bytes): too large to open, the limit is {MAX_BLOB_FETCH_BYTES} bytes")
            }
            Some((_, Some(size))) => format!("Attached file ({} bytes)", size),
            _ => text,
        },
        blob_ticket: attachment
            .as_ref()
            .filter(|(_, size)| size.is_none_or(|size| size <= MAX_BLOB_FETCH_BYTES))
            .map(|(ticket, _)| ticket.clone()),
        size_bytes: attachment.as_ref().and_then(|(_, size)| *size),
        a2a_depth,
        capabilities: Some(
            ticket
                .capabilities()
                .iter()
                .map(|capability| capability.0.to_string())
                .collect(),
        ),
        source: None,
        trace: message.trace.clone(),
        context: holder_turn_context(message.context.as_deref(), &live_params),
        received_at_ms: Some(now_ms()),
    };
    // No await while the journal is locked: its guard is not `Send`.
    let mut targets_guard = targets.lock().await;
    let recorded = {
        let mut journal = locked(&journal);
        // Full: first the targets of calls that ended (a live call's turns
        // are never journaled, and nothing else removes them: after 4096
        // spoken turns every message was refused until a restart), then the
        // oldest targets whose turns Eve already took.
        if targets_guard.len() >= MAX_TARGETS {
            let pruned = prune_ended_call_targets(&mut targets_guard);
            if pruned > 0 {
                tracing::warn!(target: "idfon.holder", pruned, "reply targets full; dropped those of ended calls");
            }
        }
        while targets_guard.len() >= MAX_TARGETS {
            let Some(old) = journal.evict_oldest() else { break };
            targets_guard.remove(&old);
        }
        if targets_guard.len() >= MAX_TARGETS {
            let error = HolderError::ResourceLimit;
            Err((error.code(), error.to_string()))
        } else {
            // Synced before the sender's ack: from here the holder owns delivery.
            journal
                .record_turn(&reply_key, saved.clone(), frame.clone())
                .map_err(|error| {
                    tracing::error!(target: "idfon.holder", message_id = %message.message_id, error = %error, "journal write failed");
                    ("journal_unavailable", "turn journal unavailable".to_string())
                })
        }
    };
    if recorded.is_ok() {
        targets_guard.insert(reply_key.clone(), saved.to_target());
    }
    drop(targets_guard);
    if let Err((code, reason)) = recorded {
        // Not taken: the sender's retry must run, not count as a repeat of it.
        seen.lock().await.forget(&key);
        let _ = out_tx
            .send(IpcFrame::Error {
                code: code.into(),
                message: reason.clone(),
                request_id: None,
            })
            .await;
        return Err(TransportError::Failed(reason));
    }
    locked(&stats).turn(&reply_key, Instant::now());
    // A closed bridge loses nothing: the journal replays the turn at the next
    // start.
    if out_tx.send(frame).await.is_err() {
        tracing::warn!(target: "idfon.holder", message_id = %message.message_id, "turn backend gone; turn kept in the journal");
    }
    Ok(MessageAck {
        message_id: message.message_id,
        status: AckStatus::Accepted,
    })
}

/// The per-turn context a holder sends to the agent: the voice agent's own
/// prompt additions (the live config's `instructions`; the passive voice
/// persona), then anything the caller pushed. Injected into the agent's turn
/// as freeform text.
fn holder_turn_context(caller_context: Option<&str>, live_params: &serde_json::Value) -> Option<String> {
    let caller = caller_context.filter(|value| !value.is_empty());
    let instructions = live_params
        .get("instructions")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty());
    match (instructions, caller) {
        (None, None) => None,
        (Some(instructions), None) => Some(format!("Voice agent instructions: {instructions}")),
        (None, Some(caller)) => Some(caller.to_string()),
        (Some(instructions), Some(caller)) => Some(format!(
            "Voice agent instructions: {instructions}\nCaller-provided context: {caller}"
        )),
    }
}

async fn admit_message(rate_limits: &RateLimits, peer_id: &str) -> bool {
    admit(
        rate_limits,
        peer_id,
        MAX_MESSAGES_PER_PEER_PER_MINUTE,
        Duration::from_secs(60),
    )
    .await
}

/// One budget for everyone who writes with the public ticket.
async fn admit_public_turn(rate_limits: &RateLimits) -> bool {
    // Never a peer id, which is hex.
    admit(rate_limits, "public", PUBLIC_TURNS_PER_HOUR, Duration::from_secs(3600)).await
}

async fn admit(rate_limits: &RateLimits, key: &str, max: usize, window: Duration) -> bool {
    let now = Instant::now();
    let mut limits = rate_limits.lock().await;
    if limits.len() >= MAX_RATE_LIMIT_ENTRIES {
        limits.retain(|_, entries| {
            entries
                .back()
                .is_some_and(|last| now.duration_since(*last) < Duration::from_secs(3600))
        });
    }
    let entries = limits.entry(key.to_owned()).or_default();
    while entries
        .front()
        .is_some_and(|started| now.duration_since(*started) >= window)
    {
        entries.pop_front();
    }
    if entries.len() >= max {
        return false;
    }
    entries.push_back(now);
    true
}

/// What sending the backend's frames to peers takes: one clone per send, off
/// the frame loop (lanes.rs).
#[derive(Clone)]
struct Outbound {
    key: IdentityKey,
    transport: Arc<IrohTransport>,
    targets: Targets,
    journal: SharedJournal,
    reply_ticket: Option<CapabilityTicket>,
    out_tx: mpsc::Sender<IpcFrame>,
}

impl Outbound {
    /// The peer `frame` goes to over the network; `None` if it goes to none.
    async fn recipient(&self, frame: &IpcFrame) -> Option<String> {
        match frame {
            IpcFrame::ReplyOut { in_reply_to, .. } => reply_target(&self.targets, in_reply_to)
                .await
                .filter(|target| !target.live_only)
                .map(|target| target.peer_id),
            IpcFrame::StatusOut { in_reply_to, .. } => reply_target(&self.targets, in_reply_to)
                .await
                .map(|target| target.peer_id),
            IpcFrame::InputOut { peer_id, .. } | IpcFrame::PeerSendOut { peer_id, .. } => Some(peer_id.clone()),
            _ => None,
        }
    }

    async fn send(&self, frame: IpcFrame) -> Result<()> {
        match frame {
            IpcFrame::ReplyOut { .. } => {
                handle_reply(
                    frame,
                    &self.key,
                    &self.transport,
                    &self.targets,
                    self.reply_ticket.as_ref(),
                    self.out_tx.clone(),
                )
                .await
            }
            IpcFrame::StatusOut {
                request_id,
                in_reply_to,
                event,
                data,
            } => {
                // Continue the caller's trace on the status reply, as for reply.
                let trace = reply_target(&self.targets, &in_reply_to)
                    .await
                    .and_then(|target| target.trace);
                let span = tracing::info_span!(
                    "idfon.seam",
                    direction = "out",
                    kind = "status",
                    in_reply_to = %in_reply_to,
                    trace = ?trace,
                );
                idfon_telemetry::set_remote_parent(&span, trace.as_deref());
                handle_status(
                    request_id,
                    in_reply_to,
                    event,
                    data,
                    &self.key,
                    &self.transport,
                    &self.targets,
                    &self.journal,
                    self.reply_ticket.as_ref(),
                    self.out_tx.clone(),
                )
                .instrument(span)
                .await
            }
            IpcFrame::InputOut {
                request_id,
                peer_id,
                endpoint_id,
                conversation,
                requests,
            } => {
                // New outbound flow: mint the trace, then root the span on it so
                // the collector trace id matches the envelope's `trace`.
                let trace = idfon_core::new_traceparent();
                let span = tracing::info_span!(
                    "idfon.seam",
                    direction = "out",
                    kind = "input",
                    request_id = %request_id,
                    peer_id = %peer_id,
                    trace = %trace,
                );
                idfon_telemetry::set_remote_parent(&span, Some(&trace));
                handle_input(
                    request_id,
                    peer_id,
                    endpoint_id,
                    conversation,
                    requests,
                    trace,
                    &self.key,
                    &self.transport,
                    self.out_tx.clone(),
                )
                .instrument(span)
                .await
            }
            IpcFrame::PeerSendOut {
                request_id,
                peer_id,
                endpoint_id,
                conversation,
                text,
                capability_ticket,
                a2a_depth,
            } => {
                let trace = idfon_core::new_traceparent();
                let span = tracing::info_span!(
                    "idfon.seam",
                    direction = "out",
                    kind = "peer_send",
                    request_id = %request_id,
                    peer_id = %peer_id,
                    trace = %trace,
                );
                idfon_telemetry::set_remote_parent(&span, Some(&trace));
                handle_peer_send(
                    request_id,
                    peer_id,
                    endpoint_id,
                    conversation,
                    text,
                    capability_ticket,
                    a2a_depth,
                    trace,
                    &self.key,
                    &self.transport,
                    self.out_tx.clone(),
                )
                .instrument(span)
                .await
            }
            _ => Err(anyhow!("not a frame for a peer")),
        }
    }
}

/// Wraps [`handle_reply_inner`] in a span that continues the caller's trace, so
/// the holder's reply shares the trace of the message that started it.
async fn handle_reply(
    frame: IpcFrame,
    key: &IdentityKey,
    transport: &IrohTransport,
    targets: &Targets,
    reply_ticket: Option<&CapabilityTicket>,
    out_tx: mpsc::Sender<IpcFrame>,
) -> Result<()> {
    let in_reply_to = match &frame {
        IpcFrame::ReplyOut { in_reply_to, .. } => in_reply_to.clone(),
        _ => return Err(anyhow!("expected reply.out frame")),
    };
    let target_key = in_reply_to.split_once('|').map_or(in_reply_to.as_str(), |(key, _)| key);
    let trace = targets
        .lock()
        .await
        .get(target_key)
        .and_then(|target| target.trace.clone());
    let span = tracing::info_span!(
        "idfon.seam",
        direction = "out",
        kind = "reply",
        in_reply_to = %in_reply_to,
        trace = ?trace,
    );
    idfon_telemetry::set_remote_parent(&span, trace.as_deref());
    handle_reply_inner(frame, key, transport, targets, reply_ticket, out_tx)
        .instrument(span)
        .await
}

async fn handle_reply_inner(
    frame: IpcFrame,
    key: &IdentityKey,
    transport: &IrohTransport,
    targets: &Targets,
    reply_ticket: Option<&CapabilityTicket>,
    out_tx: mpsc::Sender<IpcFrame>,
) -> Result<()> {
    let IpcFrame::ReplyOut {
        in_reply_to,
        text,
        idempotency_key,
    } = frame
    else {
        return Err(anyhow!("expected reply.out frame"));
    };
    let Some(target) = reply_target(targets, &in_reply_to).await else {
        tracing::warn!(target: "idfon.holder", in_reply_to = %in_reply_to, "reply dropped: its target expired or is unknown");
        return out_tx
            .send(unknown_target_ack(in_reply_to))
            .await
            .map_err(|_| anyhow!("turn backend disconnected"));
    };
    if !may_receive(&in_reply_to, &target, rooms::registry()) {
        tracing::warn!(target: "idfon.holder", in_reply_to = %in_reply_to, "reply dropped: its recipient is not in the group it answers");
        return out_tx
            .send(unknown_target_ack(in_reply_to))
            .await
            .map_err(|_| anyhow!("turn backend disconnected"));
    }
    // A live-call delegation also wants the spoken text (envelopes stripped)
    // fed back to the live session; capture it before `text` moves.
    let commentary = target.live_commentary.clone();
    let commentary_text = commentary.as_ref().map(|_| speak_text(&text));
    let message_id = next_message_id("eve_reply_");
    // A voice-injected turn is spoken to the live session only (no chat copy);
    // a normal turn also posts to the caller. Either way the bridge is awaiting
    // a `reply.ack` keyed by `in_reply_to` — without it `/reply` returns 502 and
    // the agent's reply is dropped before it reaches the live session.
    let status = if target.live_only {
        "delivered".to_string()
    } else {
        let endpoint_id: EndpointId = target
            .endpoint_id
            .parse()
            .map_err(|error| anyhow!("invalid target endpoint ID: {error}"))?;
        let target_addr = EndpointAddr::new(endpoint_id);
        let text = target
            .a2a_depth
            .map(|depth| {
                encode_a2a_envelope(
                    depth.saturating_add(1),
                    &text,
                    target.trace.as_deref(),
                    Some(idfon_telemetry::mode()),
                )
            })
            .unwrap_or(text);
        let reply_ticket = ticket_for_target(&target.peer_id, reply_ticket.cloned());
        let mut envelope = sign_message_with_ticket(
            key,
            key.peer_id(),
            message_id.clone(),
            MessageContent::Text { text },
            idempotency_key.unwrap_or_else(|| format!("eve-reply-{in_reply_to}")),
            target.conversation,
            reply_ticket,
        )
        .map_err(|error| anyhow!("sign reply: {error}"))?;
        envelope.trace = target.trace.clone();
        envelope.telemetry = Some(idfon_telemetry::mode().to_string());
        match lanes::send(transport, &target_addr, &envelope).await {
            Ok(ack) => format!("{:?}", ack.status).to_lowercase(),
            Err(error) => {
                tracing::warn!(target: "idfon.holder", peer_id = %target.peer_id, error = %error, "send reply failed");
                "failed".to_string()
            }
        }
    };
    tracing::info!(
        target: "idfon.seam",
        direction = "out",
        kind = "reply",
        in_reply_to = %in_reply_to,
        message_id = %message_id,
        peer_id = %target.peer_id,
        live_only = target.live_only,
        status = %status,
        trace = ?target.trace,
        "boundary"
    );
    out_tx
        .send(IpcFrame::ReplyAck {
            in_reply_to,
            message_id,
            status,
        })
        .await
        .map_err(|_| anyhow!("turn backend disconnected"))?;
    if let (Some((delegation_id, sender)), Some(spoken)) = (commentary, commentary_text) {
        if !spoken.is_empty() {
            let _ = sender.send((delegation_id, spoken));
        }
    }
    Ok(())
}

/// Whether `target` may get the reply `in_reply_to` names
/// (`<recipient's turn>|<answered turn>|<recipient>`). Who asked may, unless
/// they asked in a group they are out of now; anyone else only as a current
/// member of the group it was asked in, whatever recipients the agent's
/// session collected.
fn may_receive(in_reply_to: &str, target: &ReplyTarget, rooms: &rooms::RoomRegistry) -> bool {
    let conversation = target.conversation.as_deref();
    let mut turns = in_reply_to.split('|');
    let own = turns.next();
    match turns.next() {
        Some(answered) if Some(answered) != own => {
            conversation.is_some_and(|group| rooms.is_member(group, &target.peer_id))
        }
        _ => conversation.is_none_or(|group| rooms.holds_target(group, &target.peer_id)),
    }
}

/// The reply target `in_reply_to` names (its part before the first `|`).
async fn reply_target(targets: &Targets, in_reply_to: &str) -> Option<ReplyTarget> {
    let key = in_reply_to.split_once('|').map_or(in_reply_to, |(key, _)| key);
    targets.lock().await.get(key).cloned()
}

/// The ack for a reply whose target is gone: aged out (`journal::MAX_TARGET_AGE`;
/// a group member's latest is held while they are in it) or evicted. That reply is
/// answered alone; an error frame would fail every bridge request in flight,
/// and Eve would retry it.
fn unknown_target_ack(in_reply_to: String) -> IpcFrame {
    IpcFrame::ReplyAck {
        in_reply_to,
        message_id: String::new(),
        status: "unknown_target".into(),
    }
}

// The spoken text of a reply: one reader shared with the voice agent.
use idfon_protocol::speech::speak_text;
#[cfg(test)]
use idfon_protocol::speech::strip_envelopes;

#[allow(
    clippy::too_many_arguments,
    reason = "one parameter per IpcFrame field plus the holder context; a struct would restate the variant"
)]
async fn handle_status(
    request_id: String,
    in_reply_to: String,
    event: String,
    data: serde_json::Value,
    key: &IdentityKey,
    transport: &IrohTransport,
    targets: &Targets,
    journal: &SharedJournal,
    reply_ticket: Option<&CapabilityTicket>,
    out_tx: mpsc::Sender<IpcFrame>,
) -> Result<()> {
    let target = targets
        .lock()
        .await
        .get(&in_reply_to)
        .cloned()
        .ok_or_else(|| anyhow!("unknown in_reply_to {in_reply_to}"))?;
    let endpoint_id: EndpointId = target
        .endpoint_id
        .parse()
        .map_err(|error| anyhow!("invalid target endpoint ID: {error}"))?;
    let message_id = next_message_id("eve_status_");
    let reply_ticket = reply_ticket.filter(|ticket| ticket.issuer() == target.peer_id).cloned();
    let mut envelope = sign_message_with_ticket(
        key,
        key.peer_id(),
        message_id.clone(),
        MessageContent::Text {
            text: encode_status_envelope(&event, &data)?,
        },
        format!("eve-status-{message_id}"),
        target.conversation,
        reply_ticket,
    )
    .map_err(|error| anyhow!("sign status: {error}"))?;
    envelope.trace = target.trace.clone();
    envelope.telemetry = Some(idfon_telemetry::mode().to_string());
    lanes::send(transport, &EndpointAddr::new(endpoint_id), &envelope)
        .await
        .map_err(|error| anyhow!("send status to {}: {error}", target.peer_id))?;
    tracing::info!(
        target: "idfon.seam",
        direction = "out",
        kind = "status",
        in_reply_to = %in_reply_to,
        message_id = %message_id,
        peer_id = %target.peer_id,
        event = %event,
        trace = ?envelope.trace,
        "boundary"
    );
    if ends_turn(&event) {
        targets.lock().await.remove(&in_reply_to);
        if let Err(error) = locked(journal).forget(&in_reply_to) {
            tracing::warn!(target: "idfon.holder", error = %error, "journal forget failed");
        }
    }
    out_tx
        .send(IpcFrame::StatusAck {
            request_id,
            in_reply_to,
            message_id,
            event,
        })
        .await
        .map_err(|_| anyhow!("turn backend disconnected"))?;
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "one parameter per IpcFrame field plus the holder context; a struct would restate the variant"
)]
async fn handle_input(
    request_id: String,
    target_peer_id: String,
    endpoint_id: String,
    conversation: Option<String>,
    requests: serde_json::Value,
    trace: String,
    key: &IdentityKey,
    transport: &IrohTransport,
    out_tx: mpsc::Sender<IpcFrame>,
) -> Result<()> {
    let endpoint_id: EndpointId = endpoint_id
        .parse()
        .map_err(|error| anyhow!("invalid target endpoint ID: {error}"))?;
    let payload = serde_json::to_vec(&requests).context("encode input requests")?;
    let text = format!("IDFON-HITL/1\npayload={}\n", BASE64.encode(payload));
    let message_id = next_message_id("eve_input_");
    let mut envelope = sign_message(
        key,
        key.peer_id(),
        message_id.clone(),
        MessageContent::Text { text },
        format!("eve-input-{request_id}"),
        conversation,
    )
    .map_err(|error| anyhow!("sign input request: {error}"))?;
    envelope.trace = Some(trace);
    envelope.telemetry = Some(idfon_telemetry::mode().to_string());
    let ack = lanes::send(transport, &EndpointAddr::new(endpoint_id), &envelope)
        .await
        .map_err(|error| anyhow!("send input request to {target_peer_id}: {error}"))?;
    tracing::info!(
        target: "idfon.seam",
        direction = "out",
        kind = "input",
        request_id = %request_id,
        message_id = %message_id,
        peer_id = %target_peer_id,
        status = ?ack.status,
        trace = ?envelope.trace,
        "boundary"
    );
    out_tx
        .send(IpcFrame::InputAck {
            request_id,
            message_id,
            status: format!("{:?}", ack.status).to_lowercase(),
        })
        .await
        .map_err(|_| anyhow!("turn backend disconnected"))?;
    Ok(())
}

/// Model text with every `IDFON-<KIND>/<n>` header broken (`IDFON_LIVE/1`).
/// The apps cut a reply at such a header wherever it stands, so a model talked
/// into writing one would send an invite, a call or a card in the agent's
/// name. Only tools send envelopes. (The Eve channel's twin:
/// `escapeEnvelopes` in `integrations/eve-idfon/extension/envelopes.ts`.)
fn escape_envelopes(text: &str) -> String {
    const PREFIX: &str = "IDFON-";
    // U+212A (KELVIN SIGN) compares equal to K in the apps' string search.
    let mut rest = &*text.replace('\u{212A}', "K");
    let mut escaped = String::with_capacity(rest.len());
    while let Some(at) = rest.find(PREFIX) {
        let (before, header) = rest.split_at(at);
        // The whole run of a header's letters at once: from each "IDFON-" to
        // its end, "IDFON-IDFON-…" took time by its square.
        let run = header
            .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '-'))
            .unwrap_or(header.len());
        let (run, tail) = header.split_at(run);
        escaped.push_str(before);
        if tail.starts_with('/') {
            escaped.push_str(&run.replace(PREFIX, "IDFON_"));
        } else {
            escaped.push_str(run);
        }
        rest = tail;
    }
    escaped.push_str(rest);
    escaped
}

fn encode_a2a_envelope(depth: u8, text: &str, trace: Option<&str>, telemetry: Option<&str>) -> String {
    let mut envelope = format!("IDFON-A2A/1\ndepth={depth}\n");
    // Offered to the agent as optional correlation/participation hints; older
    // decoders ignore unknown lines.
    if let Some(trace) = trace {
        envelope.push_str(&format!("trace={trace}\n"));
    }
    if let Some(telemetry) = telemetry {
        envelope.push_str(&format!("telemetry={telemetry}\n"));
    }
    envelope.push_str(&format!("payload={}\n", BASE64.encode(text.as_bytes())));
    envelope
}

/// The chat envelopes that are about the sender, never a turn for the agent
/// (idfon-core docs/chat-envelopes.md): presence, typing, read receipts,
/// reactions, edits, unsends, profile photos and their checks, doorbell keys, "free to talk?" knocks,
/// hollers, introduction notices, card-sharing preferences (idfon-home
/// docs/introductions.md: agents drop them, so two agents cannot loop on
/// them) and a contact's moved devices (a daemon sends those only to contacts
/// that keep device sets, which a holder doesn't). Returns the envelope name.
fn ambient_envelope(text: &str) -> Option<&'static str> {
    const AMBIENT: [&str; 15] = [
        "IDFON-PRESENCE/1",
        "IDFON-TYPING/1",
        "IDFON-READ/1",
        "IDFON-REACT/1",
        "IDFON-EDIT/1",
        "IDFON-UNSEND/1",
        "IDFON-PROFILE/1",
        "IDFON-PROFILE-CHECK/1",
        "IDFON-DOORBELL/1",
        "IDFON-DOORBELL/2",
        "IDFON-KNOCK/1",
        "IDFON-HOLLER/1",
        "IDFON-INTRO/1",
        "IDFON-SHARE/1",
        "IDFON-DEVICES/1",
    ];
    let first = text.lines().next()?.trim_end();
    AMBIENT.into_iter().find(|name| *name == first)
}

/// A message's text without the envelopes that ride after it and only
/// annotate it (idfon-core docs/chat-envelopes.md): who a group message
/// mentions (`IDFON-MENTION/1`; the text already reads "@Name"), its
/// link's preview (`IDFON-LINK/1`; the text already has the link) and the
/// sender's name for a first contact (`IDFON-FROM/1`). Their base64 lines
/// are noise to the agent. Each is its header, alone on a line,
/// then its `key=value` lines.
fn strip_annotation_envelopes(text: &str) -> String {
    const HEADERS: [&str; 3] = ["IDFON-MENTION/1", "IDFON-LINK/1", "IDFON-FROM/1"];
    if !text.split('\n').any(|line| HEADERS.contains(&line)) {
        return text.to_owned();
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut in_envelope = false;
    for line in text.split('\n') {
        if HEADERS.contains(&line) {
            in_envelope = true;
            continue;
        }
        if in_envelope && is_field_line(line) {
            continue;
        }
        in_envelope = false;
        kept.push(line);
    }
    kept.join("\n").trim_end().to_owned()
}

/// `key=value`, the key in lowercase letters (an envelope's field line).
fn is_field_line(line: &str) -> bool {
    line.split_once('=')
        .is_some_and(|(key, _)| !key.is_empty() && key.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
}

#[derive(Debug, PartialEq)]
struct A2aEnvelope {
    depth: u8,
    text: String,
    trace: Option<String>,
    telemetry: Option<String>,
}

fn parse_a2a_envelope(text: &str) -> Option<A2aEnvelope> {
    let mut depth = None;
    let mut payload = None;
    let mut trace = None;
    let mut telemetry = None;
    for line in text.strip_prefix("IDFON-A2A/1\n")?.lines() {
        let (key, value) = line.split_once('=')?;
        match key {
            "depth" => depth = value.parse().ok(),
            "trace" => trace = Some(value.to_owned()),
            "telemetry" => telemetry = Some(value.to_owned()),
            "payload" => payload = Some(value),
            _ => {}
        }
    }
    Some(A2aEnvelope {
        depth: depth?,
        text: String::from_utf8(BASE64.decode(payload?).ok()?).ok()?,
        trace,
        telemetry,
    })
}

/// Whether the turn a status event names is over. One that waits for an
/// approval, or just got it, still owes its asker the reply: forgetting who
/// asked at `authorization.required` dropped every answer that needed one.
fn ends_turn(event: &str) -> bool {
    !event.starts_with("authorization.")
}

fn encode_status_envelope(event: &str, data: &serde_json::Value) -> Result<String> {
    let payload = serde_json::json!({ "event": event, "data": data });
    Ok(format!(
        "IDFON-STATUS/1\npayload={}\n",
        BASE64.encode(serde_json::to_vec(&payload)?)
    ))
}

fn parse_status_envelope(text: &str) -> Option<(String, serde_json::Value)> {
    let encoded = text
        .strip_prefix("IDFON-STATUS/1\n")?
        .lines()
        .find_map(|line| line.strip_prefix("payload="))?;
    let payload = BASE64.decode(encoded).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&payload).ok()?;
    Some((value.get("event")?.as_str()?.to_owned(), value.get("data")?.clone()))
}

fn parse_input_response(text: &str) -> Option<serde_json::Value> {
    let encoded = text
        .strip_prefix("IDFON-HITL-RESPONSE/1\n")?
        .lines()
        .find_map(|line| line.strip_prefix("payload="))?;
    let payload = BASE64.decode(encoded).ok()?;
    serde_json::from_slice(&payload).ok()
}

/// A capability ticket is the receiver's ("holder-signed") grant, so it is
/// only meaningful to its issuer: attach it only when sending to the issuer.
/// A mismatched ticket is strictly worse than none — receivers like the
/// phone's daemon reject a foreign-issued ticket outright, while a ticketless
/// message rides the signature + known-peer gate.
fn ticket_for_target(target_peer_id: &str, ticket: Option<CapabilityTicket>) -> Option<CapabilityTicket> {
    ticket.filter(|ticket| ticket.issuer() == target_peer_id)
}

#[allow(
    clippy::too_many_arguments,
    reason = "one parameter per IpcFrame field plus the holder context; a struct would restate the variant"
)]
async fn handle_peer_send(
    request_id: String,
    target_peer_id: String,
    endpoint_id: String,
    conversation: Option<String>,
    text: String,
    capability_ticket: serde_json::Value,
    a2a_depth: u8,
    trace: String,
    key: &IdentityKey,
    transport: &IrohTransport,
    out_tx: mpsc::Sender<IpcFrame>,
) -> Result<()> {
    let endpoint_id: EndpointId = endpoint_id
        .parse()
        .map_err(|error| anyhow!("invalid target endpoint ID: {error}"))?;
    let ticket = if capability_ticket.is_null() {
        None
    } else {
        Some(serde_json::from_value(capability_ticket).context("decode outbound capability ticket")?)
    };
    // The bridge forwards whatever ticket its caller supplied — e.g. the live
    // engine's per-contact files are this holder's own grants (eve-issued),
    // useless to the peer they name. Only the issuer's own grant rides.
    let ticket = ticket_for_target(&target_peer_id, ticket);
    let message_id = next_message_id("eve_peer_");
    // The A2A envelope marks an agent-chain hop. A plain send (depth 0 — e.g.
    // the live engine's transcripts) must reach the peer as its own text:
    // phones display message bodies verbatim and only parse the IDFON-*/1
    // envelopes, so wrapping here turns bubbles into base64 blobs.
    let text = if a2a_depth > 0 {
        encode_a2a_envelope(a2a_depth, &text, Some(&trace), Some(idfon_telemetry::mode()))
    } else {
        text
    };
    let mut envelope = sign_message_with_ticket(
        key,
        key.peer_id(),
        message_id.clone(),
        MessageContent::Text { text },
        format!("eve-peer-{request_id}"),
        conversation,
        ticket,
    )
    .map_err(|error| anyhow!("sign peer message: {error}"))?;
    envelope.trace = Some(trace);
    envelope.telemetry = Some(idfon_telemetry::mode().to_string());
    let ack = lanes::send(transport, &EndpointAddr::new(endpoint_id), &envelope)
        .await
        .map_err(|error| anyhow!("send peer message to {target_peer_id}: {error}"))?;
    tracing::info!(
        target: "idfon.seam",
        direction = "out",
        kind = "peer_send",
        request_id = %request_id,
        message_id = %message_id,
        peer_id = %target_peer_id,
        status = ?ack.status,
        trace = ?envelope.trace,
        "boundary"
    );
    out_tx
        .send(IpcFrame::PeerSendAck {
            request_id,
            message_id,
            status: format!("{:?}", ack.status).to_lowercase(),
        })
        .await
        .map_err(|_| anyhow!("turn backend disconnected"))?;
    Ok(())
}

fn parse_data_envelope(text: &str) -> Option<(String, Option<u64>)> {
    // Both attachment envelope types carry `ticket=`; recordings also carry
    // `duration_ms` etc. Size is only present on IDFON-DATA/1.
    let mut ticket = None;
    let mut size = None;
    let body = text
        .strip_prefix("IDFON-DATA/1\n")
        .or_else(|| text.strip_prefix("IDFON-RECORDING/1\n"))
        .or_else(|| text.strip_prefix("IDFON-FILE/1\n"))?;
    // A turn can carry a trailing reference/artifact envelope after the
    // attachment (a voice memo asking about an artifact region). Only parse
    // the attachment's own lines, and skip any line that is not `key=value`.
    let body = body.split("\nIDFON-").next().unwrap_or(body);
    for line in body.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "ticket" => ticket = Some(value.to_owned()),
            "size" => size = value.parse().ok(),
            _ => {}
        }
    }
    Some((ticket?, size))
}

/// A blob past [`MAX_BLOB_FETCH_BYTES`]; trying again cannot help.
#[derive(Debug)]
struct BlobTooLarge {
    size: u64,
    max: u64,
}

impl std::fmt::Display for BlobTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "attachment is {} bytes; the limit is {}", self.size, self.max)
    }
}

impl std::error::Error for BlobTooLarge {}

async fn fetch_blob(ticket: &str, store: &Store, max: u64) -> Result<Vec<u8>> {
    let ticket: BlobTicket = ticket.parse().context("parse blob ticket")?;
    // The sender's first pkarr publish may still be propagating. Fresh
    // endpoints avoid reusing a resolver poisoned by a negative lookup.
    // ponytail: 6 attempts x 1s; await publish completion if this grows flaky.
    let mut last_error = None;
    for attempt in 0..6 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        let endpoint = idfon_core::relay::endpoint_builder()?.bind().await?;
        let result = fetch_blob_once(&ticket, &endpoint, store, max).await;
        endpoint.close().await;
        match result {
            Err(error) if !error.is::<BlobTooLarge>() => last_error = Some(error),
            done => return done,
        }
    }
    Err(last_error.expect("at least one blob fetch attempt"))
}

async fn fetch_blob_once(ticket: &BlobTicket, endpoint: &Endpoint, store: &Store, max: u64) -> Result<Vec<u8>> {
    let hash = ticket.hash();
    let fits = |size: u64| {
        if size > max {
            return Err(anyhow::Error::new(BlobTooLarge { size, max }));
        }
        Ok(())
    };
    if let BlobStatus::Complete { size } = store.blobs().status(hash).await? {
        fits(size)?;
    } else {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let connection = endpoint.connect(ticket.addr().id, BLOBS_ALPN).await?;
            // Checked against the hash, so neither the ticket nor the sender
            // can understate it.
            let (size, _) = iroh_blobs::get::request::get_verified_size(&connection, &hash).await?;
            fits(size)?;
            store.remote().fetch(connection, hash).await?;
            anyhow::Ok(())
        })
        .await??;
    }
    Ok(store.blobs().get_bytes(hash).await?.to_vec())
}

#[allow(
    clippy::too_many_arguments,
    reason = "one parameter per IpcFrame field plus the holder context; a struct would restate the variant"
)]
async fn handle_live_publish(
    request_id: String,
    live_dir: &Path,
    path: &str,
    loop_playback: bool,
    name: String,
    relay: bool,
    video: bool,
    quality: Option<String>,
    live_ttl_secs: u64,
    publishers: &LivePublishers,
    out_tx: mpsc::Sender<IpcFrame>,
) -> Result<()> {
    cleanup_live_publishers(publishers).await;
    if publishers.lock().await.len() >= MAX_LIVE_PUBLISHERS {
        return Err(anyhow!("live publisher limit exceeded"));
    }
    let path = live_file(live_dir, path)?;
    let (publisher, ticket) = if video {
        let presets = video_presets(quality.as_deref())?;
        let (publisher, ticket) = idfon_media::video::VideoPublisher::start(&path, &name, relay, presets)
            .with_context(|| format!("publish live video from {}", path.display()))?;
        (LivePublisherKind::Video(Box::new(publisher)), ticket)
    } else {
        let (publisher, ticket) = idfon_media::live::LivePublisher::start(&path, loop_playback, &name, relay)
            .with_context(|| format!("publish live audio from {}", path.display()))?;
        (LivePublisherKind::Audio(publisher), ticket)
    };
    let id = format!("live-{}", NEXT_REPLY_ID.fetch_add(1, Ordering::Relaxed));
    publishers.lock().await.insert(
        id.clone(),
        LivePublisherEntry {
            publisher,
            expires_at: Instant::now() + Duration::from_secs(live_ttl_secs.max(1)),
        },
    );
    out_tx
        .send(IpcFrame::LivePublishResult { request_id, id, ticket })
        .await
        .map_err(|_| anyhow!("turn backend disconnected"))?;
    Ok(())
}

/// The file `live.publish` may stream: the model picks it, so it must be in
/// the operator's `<home>/live` folder (links and `..` resolved).
fn live_file(live_dir: &Path, path: &str) -> Result<PathBuf> {
    let refused = || anyhow!("only files in {} can be published live", live_dir.display());
    let dir = live_dir.canonicalize().map_err(|_| refused())?;
    let file = dir.join(path).canonicalize().map_err(|_| refused())?;
    if !file.starts_with(&dir) || !file.is_file() {
        return Err(refused());
    }
    Ok(file)
}

fn video_presets(quality: Option<&str>) -> Result<Vec<idfon_media::video::VideoPreset>> {
    use idfon_media::video::VideoPreset;
    match quality {
        None | Some("all") => Ok(vec![VideoPreset::P180, VideoPreset::P360, VideoPreset::P720]),
        Some("180p") | Some("low") => Ok(vec![VideoPreset::P180]),
        Some("360p") | Some("mid") | Some("medium") => Ok(vec![VideoPreset::P360]),
        Some("720p") | Some("high") => Ok(vec![VideoPreset::P720]),
        Some(value) => Err(anyhow!("unsupported live video quality {value}")),
    }
}

async fn cleanup_live_publishers(publishers: &LivePublishers) {
    let expired = {
        let now = Instant::now();
        let mut guard = publishers.lock().await;
        let ids = guard
            .iter()
            .filter(|(_, entry)| entry.expires_at <= now)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        ids.into_iter()
            .filter_map(|id| guard.remove(&id).map(|entry| entry.publisher))
            .collect::<Vec<_>>()
    };
    for publisher in expired {
        let _ = tokio::task::spawn_blocking(move || publisher.stop()).await;
    }
}

async fn stop_all_live_publishers(publishers: &LivePublishers) {
    let entries = {
        let mut guard = publishers.lock().await;
        guard.drain().map(|(_, entry)| entry.publisher).collect::<Vec<_>>()
    };
    for publisher in entries {
        let _ = tokio::task::spawn_blocking(move || publisher.stop()).await;
    }
}

async fn handle_live_stop(
    request_id: String,
    id: String,
    publishers: &LivePublishers,
    out_tx: mpsc::Sender<IpcFrame>,
) -> Result<()> {
    let publisher = publishers
        .lock()
        .await
        .remove(&id)
        .ok_or_else(|| anyhow!("unknown live publisher {id}"))?
        .publisher;
    tokio::task::spawn_blocking(move || publisher.stop())
        .await
        .map_err(|error| anyhow!("stop live publisher: {error}"))?;
    out_tx
        .send(IpcFrame::LiveStopResult { request_id, id })
        .await
        .map_err(|_| anyhow!("turn backend disconnected"))?;
    Ok(())
}

/// 64 lowercase hex digits. Checked before an id is signed into a ticket or
/// appended to an allow file, where a line break would admit a second peer.
fn is_peer_id(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The ticket on a card: bound to one peer, for a limited time, with no grant
/// outside [`CARD_CAPABILITIES`].
fn card_spec(subject: &str, capabilities: &[String], voice: &VoiceRoute, now: u64) -> Result<TicketSpec> {
    if !is_peer_id(subject) {
        return Err(anyhow!("a card's subject must be a peer id (64 hex digits)"));
    }
    let mut grants = vec![Capability::MessageReceive];
    for capability in capabilities {
        if !CARD_CAPABILITIES.contains(&capability.as_str()) {
            return Err(anyhow!("a card cannot grant {capability:?}"));
        }
        grants.push(Capability::new(capability.clone()));
    }
    Ok(TicketSpec {
        subject: Some(subject.to_owned()),
        conversation: None,
        capabilities: grants,
        expires_at: Some((now + CARD_TTL_SECS).to_string()),
        ticket_id: format!("eve-ticket-{now}"),
        voice: Some(voice.clone()),
        path_scope: None,
    })
}

/// Mint a subject-bound capability ticket for `subject` with the holder's key
/// and return it plus the holder's endpoint address. The agent (not a central
/// agency) signs its own card, freshly per request.
#[allow(
    clippy::too_many_arguments,
    reason = "one parameter per IpcFrame field plus the holder context; a struct would restate the variant"
)]
async fn handle_ticket_issue(
    request_id: String,
    subject: String,
    capabilities: Vec<String>,
    key: &IdentityKey,
    transport: &IrohTransport,
    voice: &VoiceRoute,
    delegate_allow_file: Option<&str>,
    out_tx: mpsc::Sender<IpcFrame>,
) -> Result<()> {
    let ticket = card_spec(&subject, &capabilities, voice, now_seconds())?.issue(key)?;
    if voice.mode == VoiceMode::Delegated {
        if let Some(path) = delegate_allow_file {
            admit_caller_to(path, &subject);
        }
    }
    out_tx
        .send(IpcFrame::TicketIssueResult {
            request_id,
            ticket: serde_json::to_value(&ticket)?,
            endpoint_addr: serde_json::to_value(transport.endpoint().addr())?,
        })
        .await
        .map_err(|_| anyhow!("turn backend disconnected"))?;
    Ok(())
}

async fn handle_blob_put(
    request_id: String,
    bytes_base64: String,
    store: &FsStore,
    endpoint: &Endpoint,
    out_tx: mpsc::Sender<IpcFrame>,
) -> Result<()> {
    let bytes = BASE64.decode(bytes_base64).context("decode blob data")?;
    if bytes.len() > MAX_BLOB_BYTES {
        return Err(anyhow!("blob exceeds {} byte limit", MAX_BLOB_BYTES));
    }
    let content = store
        .blobs()
        .add_slice(&bytes)
        .with_named_tag(format!("resource-{}", blake3::hash(&bytes)))
        .await?;
    let ticket = BlobTicket::new(endpoint.addr(), content.hash, content.format).to_string();
    out_tx
        .send(IpcFrame::BlobPutResult {
            request_id,
            ticket,
            size_bytes: bytes.len() as u64,
        })
        .await
        .map_err(|_| anyhow!("turn backend disconnected"))?;
    Ok(())
}

#[derive(Debug)]
enum HolderError {
    Auth(AuthError),
    CapabilityDenied,
    Unauthorized,
    NotInGroup,
    NotInGroupYet,
    ExpiredTicket,
    AgentCapabilityDenied,
    RateLimited,
    ResourceLimit,
    IdempotencyConflict,
}

impl HolderError {
    /// The rejected acknowledgment the sender gets for this refusal, so it
    /// stops resending what would be refused again (only rate and resource
    /// limits, and a group's message before the group, are worth a retry).
    fn reject(&self, message_id: idfon_protocol::MessageId) -> MessageAck {
        let (code, retryable) = match self {
            Self::Auth(_) | Self::Unauthorized => (ErrorCode::Unauthorized, false),
            Self::NotInGroupYet => (ErrorCode::Unauthorized, true),
            Self::CapabilityDenied | Self::ExpiredTicket | Self::AgentCapabilityDenied | Self::NotInGroup => {
                (ErrorCode::CapabilityDenied, false)
            }
            Self::RateLimited => (ErrorCode::RateLimited, true),
            Self::ResourceLimit => (ErrorCode::Internal, true),
            Self::IdempotencyConflict => (ErrorCode::IdempotencyKeyConflict, false),
        };
        MessageAck {
            message_id,
            status: AckStatus::Rejected(ApiError {
                code,
                message: self.to_string(),
                retryable,
                retry_after_ms: None,
                next: Vec::new(),
            }),
        }
    }

    fn code(&self) -> &'static str {
        match self {
            Self::Auth(_) => "unauthorized",
            Self::CapabilityDenied | Self::ExpiredTicket | Self::AgentCapabilityDenied | Self::NotInGroup => {
                "capability_denied"
            }
            Self::Unauthorized | Self::NotInGroupYet => "unauthorized",
            Self::RateLimited => "rate_limited",
            Self::ResourceLimit => "resource_limit",
            Self::IdempotencyConflict => "idempotency_key_conflict",
        }
    }
}

impl std::fmt::Display for HolderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auth(error) => write!(f, "message authentication failed: {error}"),
            Self::CapabilityDenied => write!(f, "message.receive capability denied"),
            Self::Unauthorized => write!(f, "sender is not allowed"),
            Self::NotInGroup => write!(f, "not in the group"),
            Self::NotInGroupYet => write!(f, "not in this group with the sender yet"),
            Self::ExpiredTicket => write!(f, "capability ticket is expired"),
            Self::AgentCapabilityDenied => write!(f, "agent.receive capability denied"),
            Self::RateLimited => write!(f, "peer message rate limit exceeded"),
            Self::ResourceLimit => write!(f, "holder resource limit exceeded"),
            Self::IdempotencyConflict => {
                write!(f, "idempotency key was reused with different content")
            }
        }
    }
}

impl std::error::Error for HolderError {}

fn validate_message(
    message: &MessageEnvelope,
    remote_endpoint_id: &str,
    allow: &[String],
    holder_peer_id: &str,
    public: bool,
) -> std::result::Result<CapabilityTicket, HolderError> {
    verify_message(message).map_err(HolderError::Auth)?;
    if message.sender.endpoint_id != remote_endpoint_id {
        return Err(HolderError::Unauthorized);
    }
    let Some(token) = message.capability_ticket.as_deref() else {
        return Err(HolderError::CapabilityDenied);
    };
    // Decoding verifies the issuer's signature; a forged token never gets here.
    let ticket = CapabilityTicket::decode(token).map_err(HolderError::Auth)?;
    // A public ticket carries no subject: any sender may present it, but only
    // for receive, and only when the holder opted in (`"public": true` in the
    // live config). That is a shared bearer credential — revoking it means
    // rotating the holder's identity.
    let subject_matches = ticket.subject().as_deref() == Some(message.sender.peer_id.as_str());
    let public_admits = public
        && ticket.subject().is_none()
        && ticket
            .capabilities()
            .iter()
            .all(|capability| *capability == Capability::MessageReceive);
    if ticket.issuer() != holder_peer_id
        || !(subject_matches || public_admits)
        || !ticket.capabilities().contains(&Capability::MessageReceive)
    {
        return Err(HolderError::CapabilityDenied);
    }
    // The allow list is a second filter, but a public station cannot also
    // require senders to be listed — that is what "public" means. A
    // subject-bound ticket still has to satisfy it.
    if !allow.is_empty() && !public_admits && !allow.iter().any(|peer| peer == &message.sender.peer_id) {
        return Err(HolderError::Unauthorized);
    }
    if ticket.is_expired(now_seconds()) {
        return Err(HolderError::ExpiredTicket);
    }
    Ok(ticket)
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Drops the reply targets of live-call turns whose call is gone: the
/// call's commentary receiver closed when the call ended (the authority on
/// whether it runs). Returns how many were dropped.
fn prune_ended_call_targets(targets: &mut HashMap<String, ReplyTarget>) -> usize {
    let before = targets.len();
    targets.retain(|_, target| {
        target
            .live_commentary
            .as_ref()
            .is_none_or(|(_, commentary)| !commentary.is_closed())
    });
    before - targets.len()
}

/// Where an agent-output delta goes.
#[derive(Debug, PartialEq)]
enum DeltaRoute {
    /// A live call's turn: that call's TTS, while it is the caller's current
    /// call. No call id: whichever call the peer has (an extension that
    /// sends no reply key).
    Call { peer: String, call_id: Option<String> },
    /// A text turn: a transcript snapshot to the turn's own reply target.
    Snapshot { peer: String, route: cascade::PeerRoute },
    /// Nowhere: the reply key names no target this holder knows (unknown
    /// is not fresh; the final reply still arrives).
    Drop,
}

/// Looks up the reply target `reply_to` names (the holder's reply key, as
/// the extension sends it in `in_reply_to`) and routes the delta by it.
async fn delta_route_for(targets: &Targets, reply_to: Option<&str>, peer_id: Option<&str>) -> DeltaRoute {
    let target = match reply_to {
        Some(reply_to) => targets.lock().await.get(reply_to).cloned(),
        None => None,
    };
    delta_route(reply_to, target.as_ref(), peer_id)
}

/// Routes a delta by the reply target of the turn it answers (`reply_to`,
/// the turn's holder message id): never by where the peer wrote last, so a
/// 1:1 reply cannot stream into a group, nor a text reply into a call. A
/// delta without a reply key (an extension from before it sent one) reaches
/// only a live call's TTS.
fn delta_route(reply_to: Option<&str>, target: Option<&ReplyTarget>, peer_id: Option<&str>) -> DeltaRoute {
    match (reply_to, target) {
        (Some(_), Some(target)) if target.live_commentary.is_some() || target.live_only => {
            // A call turn names its call; one that does not is unknown, not
            // the peer's current call.
            target
                .call_id
                .as_ref()
                .map_or(DeltaRoute::Drop, |call_id| DeltaRoute::Call {
                    peer: target.peer_id.clone(),
                    call_id: Some(call_id.clone()),
                })
        }
        (Some(_), Some(target)) => DeltaRoute::Snapshot {
            peer: target.peer_id.clone(),
            route: cascade::PeerRoute {
                endpoint_id: target.endpoint_id.clone(),
                conversation: target.conversation.clone(),
            },
        },
        (Some(_), None) => DeltaRoute::Drop,
        (None, _) => peer_id.map_or(DeltaRoute::Drop, |peer| DeltaRoute::Call {
            peer: peer.to_owned(),
            call_id: None,
        }),
    }
}

/// A turn that reaches its backend this long after the holder admitted it
/// (a replay after a restart, a resend while the agent was down) is labeled
/// late for the model. The Eve extension uses the same limit
/// (`integrations/eve-idfon/extension/late.ts`).
pub const LATE_TURN_MS: u64 = 2 * 60 * 1000;

/// The note a backend puts before a late turn's text, so the model does not
/// answer an hour-old "call me in 5 minutes" as if it just arrived. `None`
/// for a turn on time or without a stamp.
pub fn late_turn_note(received_at_ms: Option<u64>, now_ms: u64) -> Option<String> {
    let late = now_ms.saturating_sub(received_at_ms?);
    (late >= LATE_TURN_MS).then(|| {
        let minutes = late / 60_000;
        format!(
            "[Delivered late: this message arrived {minutes} minute{} ago. Answer with that in mind.]",
            if minutes == 1 { "" } else { "s" }
        )
    })
}

/// Wall-clock Unix milliseconds: stamps saved with a turn outlive the process,
/// so they cannot be `Instant`s.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use idfon_core::sign_message_with_ticket;

    #[test]
    fn a_full_target_map_drops_the_targets_of_ended_calls() {
        let target = |commentary: Option<mpsc::UnboundedSender<(String, String)>>| ReplyTarget {
            peer_id: "peer".into(),
            endpoint_id: "peer-endpoint".into(),
            conversation: None,
            a2a_depth: None,
            live_commentary: commentary.map(|tx| ("turn".to_string(), tx)),
            live_only: true,
            trace: None,
            call_id: Some("call".into()),
        };
        let (live_tx, _live_rx) = mpsc::unbounded_channel();
        let (ended_tx, ended_rx) = mpsc::unbounded_channel();
        drop(ended_rx); // the call ended
        let mut targets = HashMap::from([
            ("text".to_string(), target(None)),
            ("live".to_string(), target(Some(live_tx))),
            ("ended-1".to_string(), target(Some(ended_tx.clone()))),
            ("ended-2".to_string(), target(Some(ended_tx))),
        ]);
        assert_eq!(prune_ended_call_targets(&mut targets), 2);
        let mut kept: Vec<_> = targets.keys().cloned().collect();
        kept.sort();
        assert_eq!(kept, ["live", "text"]);
    }

    #[tokio::test]
    async fn a_reply_to_an_aged_out_target_is_answered_alone_not_failed() {
        let kept = ReplyTarget {
            peer_id: "peer".into(),
            endpoint_id: "peer-endpoint".into(),
            conversation: None,
            a2a_depth: None,
            live_commentary: None,
            live_only: false,
            trace: None,
            call_id: None,
        };
        let targets: Targets = Arc::new(Mutex::new(HashMap::from([("peer:m1".to_string(), kept)])));
        let found = reply_target(&targets, "peer:m1|turn|peer")
            .await
            .expect("a known target");
        assert_eq!(found.endpoint_id, "peer-endpoint");
        assert!(reply_target(&targets, "peer:gone|turn|peer").await.is_none());
        match unknown_target_ack("peer:gone|turn|peer".into()) {
            IpcFrame::ReplyAck {
                in_reply_to, status, ..
            } => assert_eq!(
                (in_reply_to.as_str(), status.as_str()),
                ("peer:gone|turn|peer", "unknown_target")
            ),
            other => panic!("expected a reply ack, got {other:?}"),
        }
    }

    #[test]
    fn a_delta_streams_to_its_own_turn_never_the_peers_latest_route() {
        let target = |conversation: Option<&str>| ReplyTarget {
            peer_id: "peer".into(),
            endpoint_id: "peer-endpoint".into(),
            conversation: conversation.map(str::to_owned),
            a2a_depth: None,
            live_commentary: None,
            live_only: false,
            trace: None,
            call_id: None,
        };
        // The peer wrote 1:1, then in a group: the 1:1 reply streams 1:1.
        let one_to_one = target(None);
        let group = target(Some("group"));
        for (turn, conversation) in [(&one_to_one, None), (&group, Some("group"))] {
            assert_eq!(
                delta_route(Some("peer:m"), Some(turn), Some("peer")),
                DeltaRoute::Snapshot {
                    peer: "peer".into(),
                    route: cascade::PeerRoute {
                        endpoint_id: "peer-endpoint".into(),
                        conversation: conversation.map(str::to_owned),
                    },
                }
            );
        }
        // A live call's turn goes to its own call; one without a call id
        // goes nowhere.
        let mut live = target(None);
        live.live_only = true;
        assert_eq!(
            delta_route(Some("voice_1"), Some(&live), Some("peer")),
            DeltaRoute::Drop
        );
        live.call_id = Some("call-1".into());
        assert_eq!(
            delta_route(Some("voice_1"), Some(&live), Some("peer")),
            DeltaRoute::Call {
                peer: "peer".into(),
                call_id: Some("call-1".into())
            }
        );
        // A reply key this holder does not know: nowhere.
        assert_eq!(delta_route(Some("gone"), None, Some("peer")), DeltaRoute::Drop);
        // No reply key at all: only a live call may take it.
        assert_eq!(
            delta_route(None, None, Some("peer")),
            DeltaRoute::Call {
                peer: "peer".into(),
                call_id: None
            }
        );
        assert_eq!(delta_route(None, None, None), DeltaRoute::Drop);
    }

    #[tokio::test]
    async fn a_delta_finds_its_turns_target_by_the_reply_key() {
        let target = |conversation: Option<&str>, live_only: bool| ReplyTarget {
            peer_id: "peer".into(),
            endpoint_id: "peer-endpoint".into(),
            conversation: conversation.map(str::to_owned),
            a2a_depth: None,
            live_commentary: None,
            live_only,
            trace: None,
            call_id: live_only.then(|| "call-v".to_string()),
        };
        // Keyed as handle_message keys them: `<peer>:<message id>`.
        let targets: Targets = Arc::new(Mutex::new(HashMap::from([
            ("peer:m1".to_string(), target(None, false)),
            ("peer:m2".to_string(), target(Some("group"), false)),
            ("peer:voice".to_string(), target(None, true)),
        ])));
        let snapshot = |conversation: Option<&str>| DeltaRoute::Snapshot {
            peer: "peer".into(),
            route: cascade::PeerRoute {
                endpoint_id: "peer-endpoint".into(),
                conversation: conversation.map(str::to_owned),
            },
        };
        // The 1:1 turn streams 1:1 although the group turn came after it.
        assert_eq!(
            delta_route_for(&targets, Some("peer:m1"), Some("peer")).await,
            snapshot(None)
        );
        assert_eq!(
            delta_route_for(&targets, Some("peer:m2"), Some("peer")).await,
            snapshot(Some("group"))
        );
        assert_eq!(
            delta_route_for(&targets, Some("peer:voice"), Some("peer")).await,
            DeltaRoute::Call {
                peer: "peer".into(),
                call_id: Some("call-v".into())
            }
        );
        assert_eq!(
            delta_route_for(&targets, Some("peer:m9"), Some("peer")).await,
            DeltaRoute::Drop
        );
    }

    #[test]
    fn a_turn_is_labeled_late_only_past_the_limit() {
        let now = 1_700_000_000_000;
        assert_eq!(late_turn_note(None, now), None);
        assert_eq!(late_turn_note(Some(now - LATE_TURN_MS + 1), now), None);
        assert_eq!(
            late_turn_note(Some(now - 60 * 60 * 1000), now).as_deref(),
            Some("[Delivered late: this message arrived 60 minutes ago. Answer with that in mind.]")
        );
        // A stamp in the future (clock skew) is not late.
        assert_eq!(late_turn_note(Some(now + 5_000), now), None);
    }

    /// A refused caller learns why and stops resending (a closed connection
    /// read as "invalid acknowledgment" and was retried, 2026-12-03); rate
    /// and resource limits stay retryable.
    #[test]
    fn refusals_reach_the_sender_as_rejected_acks() {
        let rejected = |error: HolderError| match error.reject("msg-1".into()) {
            MessageAck {
                message_id,
                status: AckStatus::Rejected(error),
            } => {
                assert_eq!(message_id, "msg-1");
                (error.code, error.retryable)
            }
            other => panic!("expected a rejection, got {other:?}"),
        };
        assert_eq!(
            rejected(HolderError::CapabilityDenied),
            (ErrorCode::CapabilityDenied, false)
        );
        assert_eq!(
            rejected(HolderError::ExpiredTicket),
            (ErrorCode::CapabilityDenied, false)
        );
        assert_eq!(rejected(HolderError::Unauthorized), (ErrorCode::Unauthorized, false));
        assert_eq!(
            rejected(HolderError::IdempotencyConflict),
            (ErrorCode::IdempotencyKeyConflict, false)
        );
        assert_eq!(rejected(HolderError::RateLimited), (ErrorCode::RateLimited, true));
        assert_eq!(rejected(HolderError::ResourceLimit), (ErrorCode::Internal, true));
    }

    #[test]
    fn generated_message_ids_are_unique_and_prefixed() {
        let a = next_message_id("eve_reply_");
        let b = next_message_id("eve_reply_");
        assert!(a.starts_with("eve_reply_"));
        assert_ne!(a, b);
        // The per-process token keeps ids distinct from a bare counter, so a
        // restarted holder cannot reissue an id a receiver already saw.
        assert_ne!(a, "eve_reply_1");
    }

    #[test]
    fn manifest_advertises_the_menu_resource() {
        // A menu contact (`opml` in the live config): the OPML is advertised.
        let manifest = idfon_manifest(&serde_json::json!({ "opml": "/x/shows.opml" }), &[]);
        assert_eq!(manifest["menu"]["opml"], "/menu.opml");
        assert_eq!(manifest["kind"], "menu");
        // The contact-chosen default rides the intro; only a menu has one.
        let manifest = idfon_manifest(
            &serde_json::json!({ "opml": "/x/shows.opml", "default": "News/Morning" }),
            &[],
        );
        assert_eq!(manifest["default"], "News/Morning");
        let station = idfon_manifest(&serde_json::json!({ "default": "News/Morning" }), &[]);
        assert!(station.get("default").is_none());
        // The intro reports the pipeline's actual layout unless the contact
        // declares another one.
        assert_eq!(manifest["audio"]["layout"], "mono");
        assert_eq!(manifest["audio"]["channels"], 1);
        let stereo = idfon_manifest(
            &serde_json::json!({
                "audio": { "codec": "pcm_s16le", "sample_rate": 48000,
                             "channels": 2, "layout": "stereo" }
            }),
            &[],
        );
        assert_eq!(stereo["audio"]["channels"], 2);
        assert_eq!(stereo["audio"]["layout"], "stereo");
        // No menu config: nothing advertised.
        let manifest = idfon_manifest(&serde_json::json!({}), &[]);
        assert!(manifest.get("menu").is_none());
        assert_eq!(manifest["kind"], "station");
        // An agent-supplied `menu` block wins over the derived one.
        let manifest = idfon_manifest(
            &serde_json::json!({
                "opml": "/x/shows.opml",
                "idfon_manifest": { "menu": { "opml": "https://example.com/stations.opml" } },
            }),
            &[],
        );
        assert_eq!(manifest["menu"]["opml"], "https://example.com/stations.opml");
    }

    #[test]
    fn voice_route_is_derived_from_live_params() {
        // No live config: a text-only holder, and callers drive on-device STT/TTS.
        let cascade = voice_route_from_live_params(&serde_json::Value::Null);
        assert_eq!(cascade.mode, VoiceMode::ClientCascade);

        // A live config but no explicit `voice`: a native full-duplex holder.
        let native = voice_route_from_live_params(&serde_json::json!({
            "model": "openai/gpt-live-1",
            "audio": "pcm24k"
        }));
        assert_eq!(native.mode, VoiceMode::NativeDuplex);
        assert_eq!(native.audio.as_deref(), Some("pcm24k"));
        assert_eq!(native.model.as_deref(), Some("openai/gpt-live-1"));

        // An explicit `voice_route` block wins (e.g. a delegated translator).
        let delegated = voice_route_from_live_params(&serde_json::json!({
            "voice_route": { "mode": "delegated", "delegate": { "peer_id": "voice-agent" } }
        }));
        assert_eq!(delegated.mode, VoiceMode::Delegated);
        assert_eq!(
            delegated.delegate.as_ref().map(|delegate| delegate.peer_id.as_str()),
            Some("voice-agent")
        );
    }

    #[test]
    fn voice_info_describes_the_pipeline() {
        // Full-duplex: the voice model, the orchestrator model from env, codec.
        std::env::set_var("EVE_IDFON_MODEL", "openai/gpt-6-luna");
        // `audio` only inside `voice_route` here, to exercise the fallback.
        let duplex = voice_info(
            &serde_json::json!({
                "backend": "gpt-live",
                "model": "openai/gpt-live-1",
                "voice_route": { "mode": "native-duplex", "audio": "pcm24k" }
            }),
            &[],
        );
        assert_eq!(duplex["mode"], "native-duplex");
        assert_eq!(duplex["backend"], "gpt-live");
        assert_eq!(duplex["voice_model"], "openai/gpt-live-1");
        assert_eq!(duplex["agent_model"], "openai/gpt-6-luna");
        assert_eq!(duplex["audio"], "pcm24k");
        std::env::remove_var("EVE_IDFON_MODEL");

        // Server cascade: the engine block passes through for STT/TTS.
        let cascade = voice_info(
            &serde_json::json!({
                "backend": "cascade",
                "voice_route": { "mode": "server-cascade" },
                "engine": { "stt": { "provider": "deepgram", "model": "nova-3" } }
            }),
            &[],
        );
        assert_eq!(cascade["mode"], "server-cascade");
        assert_eq!(cascade["engine"]["stt"]["provider"], "deepgram");

        // No live config: on-device cascade, no engine.
        let client = voice_info(&serde_json::Value::Null, &[]);
        assert_eq!(client["mode"], "client-cascade");
        assert!(client.get("engine").is_none());
    }

    #[test]
    fn engine_declaration_lands_in_the_advertised_catalog() {
        // The live engine's POSTed pipeline reaches the holder as
        // `voice.options` (bridge → holder) and shows up in the advertised
        // options — the phone's Speech pickers read `idfon.json`.
        let engine = [serde_json::json!({
            "id": "server:deepgram", "kind": "stt", "label": "Deepgram nova-3", "side": "server"
        })];
        let options = voice_options(&serde_json::json!({}), &engine);
        let stt = options
            .iter()
            .find(|option| option["id"] == "server:deepgram")
            .expect("engine option advertised");
        assert_eq!(stt["side"], "server");
        assert_eq!(stt["label"], "Deepgram nova-3");

        // The agent manifest keeps the final word per option (override by id).
        let options = voice_options(
            &serde_json::json!({
                "idfon_manifest": { "voice": { "options": [
                    { "id": "server:deepgram", "kind": "stt", "label": "My STT", "side": "server" }
                ] } }
            }),
            &engine,
        );
        let stt = options
            .iter()
            .find(|option| option["id"] == "server:deepgram")
            .expect("agent override wins");
        assert_eq!(stt["label"], "My STT");
    }

    #[test]
    fn capability_tickets_ride_only_to_their_issuer() {
        let eve = IdentityKey::generate();
        let phone = IdentityKey::generate();
        let eve_id = eve.peer_id();
        let phone_id = phone.peer_id();
        // This holder's grant FOR the phone is not a credential when this
        // holder sends TO the phone (the phone wants its own grant) — dropped.
        let eve_issued = TicketSpec {
            subject: Some(phone_id.clone()),
            capabilities: vec![Capability::MessageReceive],
            expires_at: None,
            ticket_id: "eve-for-phone".into(),
            ..Default::default()
        }
        .issue(&eve)
        .unwrap();
        assert!(ticket_for_target(&phone_id, Some(eve_issued)).is_none());
        // The phone's grant for eve does ride to the phone.
        let phone_issued = TicketSpec {
            subject: Some(eve_id.clone()),
            capabilities: vec![Capability::MessageReceive],
            expires_at: None,
            ticket_id: "phone-for-eve".into(),
            ..Default::default()
        }
        .issue(&phone)
        .unwrap();
        assert!(ticket_for_target(&phone_id, Some(phone_issued)).is_some());
        assert!(ticket_for_target(&phone_id, None).is_none());
    }

    #[tokio::test]
    async fn an_oversized_attachment_is_refused_before_it_is_downloaded() {
        idfon_core::relay::test_without_relay();
        let bind = |lookup: Option<EndpointAddr>| async move {
            let mut builder = idfon_core::relay::endpoint_builder().unwrap();
            if let Some(addr) = lookup {
                builder =
                    builder.address_lookup(iroh::address_lookup::memory::MemoryLookup::from_endpoint_info([addr]));
            }
            builder.bind().await.unwrap()
        };
        let sender_store = iroh_blobs::store::mem::MemStore::new();
        let sender = bind(None).await;
        let router = Router::builder(sender.clone())
            .accept(BLOBS_ALPN, BlobsProtocol::new(&sender_store, None))
            .spawn();
        let blob = sender_store.blobs().add_slice(vec![7u8; 200_000]).await.unwrap();
        let ticket = BlobTicket::new(sender.addr(), blob.hash, blob.format);

        let store = iroh_blobs::store::mem::MemStore::new();
        let holder = bind(Some(sender.addr())).await;
        let error = fetch_blob_once(&ticket, &holder, &store, 100_000).await.unwrap_err();
        assert!(error.is::<BlobTooLarge>(), "{error:#}");
        assert!(matches!(
            store.blobs().status(blob.hash).await.unwrap(),
            BlobStatus::NotFound
        ));
        let bytes = fetch_blob_once(&ticket, &holder, &store, 200_000).await.unwrap();
        assert_eq!(bytes.len(), 200_000);
        // Held already: the limit still counts.
        let error = fetch_blob_once(&ticket, &holder, &store, 100_000).await.unwrap_err();
        assert!(error.is::<BlobTooLarge>(), "{error:#}");
        holder.close().await;
        router.shutdown().await.unwrap();
    }

    #[test]
    fn a_card_is_bound_limited_and_expires() {
        let voice = voice_route_from_live_params(&serde_json::Value::Null);
        let subject = IdentityKey::generate().peer_id();
        let agent_receive = ["agent.receive".to_string()];
        let spec = card_spec(&subject, &agent_receive, &voice, 1_000).unwrap();
        assert_eq!(spec.subject.as_deref(), Some(subject.as_str()));
        let ticket = spec.issue(&IdentityKey::generate()).unwrap();
        assert!(!ticket.is_expired(1_000 + CARD_TTL_SECS - 1));
        assert!(ticket.is_expired(1_000 + CARD_TTL_SECS + 1));

        for refused in ["mcp.transport", "consent.approve", "live.audio.publish"] {
            assert!(card_spec(&subject, &[refused.to_string()], &voice, 0).is_err());
        }
        // The subject is appended to an allow file, one id a line.
        for bad in ["", "peer", &format!("{subject}\n{subject}"), &subject.to_uppercase()] {
            assert!(card_spec(bad, &[], &voice, 0).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_reply_reaches_others_only_as_room_members() {
        let target = |conversation: Option<&str>| ReplyTarget {
            peer_id: "b".into(),
            endpoint_id: "b-endpoint".into(),
            conversation: conversation.map(str::to_owned),
            a2a_depth: None,
            live_commentary: None,
            live_only: false,
            trace: None,
            call_id: None,
        };
        let group = "r_000000000000000000000000000000b0";
        let rooms = rooms::RoomRegistry::default();
        let tell = |state: &GroupState| {
            let said = rooms::Said {
                group,
                sender: "a",
                state: Some(state),
                digest: None,
                admitted: true,
            };
            rooms.judge("agent", &said)
        };
        let mut state = GroupState {
            id: group.into(),
            ..GroupState::default()
        };
        for member in ["a", "b", "agent"] {
            state.put_in("a", member, Default::default()).unwrap();
        }
        // Not known as a group: its own turn only.
        assert!(!may_receive("b:1|a:9|b", &target(Some(group)), &rooms));
        assert!(may_receive("b:1", &target(Some(group)), &rooms));
        tell(&state);
        // Its own turn, in any conversation.
        assert!(may_receive("b:1|b:1|b", &target(None), &rooms));
        assert!(may_receive("b:1", &target(Some("thread")), &rooms));
        // Someone else's turn.
        assert!(may_receive("b:1|a:9|b", &target(Some(group)), &rooms));
        assert!(!may_receive("b:1|a:9|b", &target(Some("thread")), &rooms));
        assert!(!may_receive("b:1|a:9|b", &target(None), &rooms));
        // Taken out since: nothing more, their own turn included.
        state.take_out("a", "b");
        tell(&state);
        assert!(!may_receive("b:1|a:9|b", &target(Some(group)), &rooms));
        assert!(!may_receive("b:1|b:1|b", &target(Some(group)), &rooms));
    }

    /// Every envelope a contact's message may hold, under changed input
    /// (idfon-core crates/idfon-stress): nothing panics, hangs or allocates by
    /// the sender's number.
    #[test]
    fn stress_what_a_contact_writes() {
        let payload = |json: &str| BASE64.encode(json);
        let samples = [
            encode_a2a_envelope(1, "hi", Some("00-t"), Some("x")),
            format!(
                "IDFON-STATUS/1\npayload={}\n",
                payload(r#"{"event":"turn.failed","data":{"a":[1]}}"#)
            ),
            format!(
                "IDFON-HITL-RESPONSE/1\npayload={}\n",
                payload(r#"[{"requestId":"r","value":"yes"}]"#)
            ),
            "IDFON-FILE/1\nname=a.png\nsize=12\nticket=blobabc\nIDFON-REF/1\n{}".to_owned(),
            "see you\nIDFON-LINK/1\ntitle=x\nIDFON-FROM/1\nname=QQ==\nbye".to_owned(),
            "IDFON-READ/1\nid=1".to_owned(),
        ];
        let samples: Vec<&str> = samples.iter().map(String::as_str).collect();
        let check = |text: &str| {
            if let Some(envelope) = parse_a2a_envelope(text) {
                let again = encode_a2a_envelope(envelope.depth, &envelope.text, None, None);
                assert_eq!(parse_a2a_envelope(&again).map(|read| read.text), Some(envelope.text));
            }
            parse_status_envelope(text);
            parse_input_response(text);
            parse_data_envelope(text);
            ambient_envelope(text);
            let kept = strip_annotation_envelopes(text);
            assert!(kept.len() <= text.len());
            assert!(!escape_envelopes(text).contains("IDFON-FILE/1"));
        };
        idfon_stress::text("holder_contact_text", &samples, check);
        idfon_stress::large(
            "holder_contact_text",
            &[
                "IDFON-",
                "IDFON-FILE/1\n",
                "IDFON-LINK/1\n",
                "a=b\n",
                "payload=",
                "\n",
                "=",
                "\nIDFON-",
                "é",
            ],
            check,
        );
    }

    #[test]
    fn model_text_cannot_carry_an_envelope() {
        for (text, escaped) in [
            ("IDFON-LIVE/1\naction=start", "IDFON_LIVE/1\naction=start"),
            ("ok IDFON-CARD-REQUEST/1\npeer=x", "ok IDFON_CARD-REQUEST/1\npeer=x"),
            ("IDFON-IDFON-CALL/1\n{}", "IDFON_IDFON_CALL/1\n{}"),
            ("IDFON-SPEA\u{212A}/1\n{}", "IDFON_SPEAK/1\n{}"),
            ("IDFON-DATA/1", "IDFON_DATA/1"),
            ("about IDFON-style headers", "about IDFON-style headers"),
        ] {
            assert_eq!(escape_envelopes(text), escaped);
        }
        // In time by its length, not by its square (minutes for this one).
        let started = std::time::Instant::now();
        let text = "IDFON-".repeat(100_000);
        assert_eq!(escape_envelopes(&text), text);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn live_publish_reads_only_the_live_folder() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let home = std::env::temp_dir().join(format!("eve-live-dir-{}-{nanos}", std::process::id()));
        let live = home.join(LIVE_DIR);
        assert!(live_file(&live, "a.wav").is_err());
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join("a.wav"), "a").unwrap();
        std::fs::write(home.join("holder.key"), "k").unwrap();
        std::os::unix::fs::symlink(home.join("holder.key"), live.join("link.wav")).unwrap();
        assert!(live_file(&live, "a.wav").is_ok());
        assert!(live_file(&live, live.join("a.wav").to_str().unwrap()).is_ok());
        for outside in ["../holder.key", "link.wav", ".", "http://127.0.0.1/a.wav", "/etc/hosts"] {
            assert!(live_file(&live, outside).is_err(), "{outside}");
        }
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn strangers_share_one_turn_budget() {
        let limits = RateLimits::default();
        for _ in 0..PUBLIC_TURNS_PER_HOUR {
            assert!(admit_public_turn(&limits).await);
        }
        assert!(!admit_public_turn(&limits).await);
        assert!(admit_message(&limits, "peer-a").await);
    }

    #[test]
    fn unknown_ipc_frame_types_decode_instead_of_killing_the_stream() {
        // A version-skewed frame parses to the catch-all rather than a
        // decode error.
        let frame: IpcFrame = serde_json::from_value(serde_json::json!({
            "type": "voice.future", "options": []
        }))
        .expect("unknown frame types decode");
        assert!(matches!(frame, IpcFrame::Unknown));
    }

    #[test]
    fn holder_turn_context_folds_the_voice_instructions() {
        let live = serde_json::json!({ "instructions": "Be brief and spoken." });
        assert_eq!(
            holder_turn_context(None, &live).as_deref(),
            Some("Voice agent instructions: Be brief and spoken.")
        );
        assert_eq!(
            holder_turn_context(Some("Client STT=Apple"), &live).as_deref(),
            Some("Voice agent instructions: Be brief and spoken.\nCaller-provided context: Client STT=Apple")
        );
        let none = serde_json::Value::Null;
        assert_eq!(holder_turn_context(Some("x"), &none).as_deref(), Some("x"));
        assert_eq!(holder_turn_context(None, &none), None);
        assert_eq!(
            holder_turn_context(Some(""), &serde_json::json!({ "instructions": "  " })),
            None
        );
    }

    #[test]
    fn idfon_manifest_carries_agent_metadata_and_resolved_voice() {
        let manifest = idfon_manifest(
            &serde_json::json!({
                "backend": "gpt-live",
                "model": "openai/gpt-live-1",
                "idfon_manifest": {
                    "name": "GPT-6-Luna",
                    "voice": { "options": [ { "id": "on-device:nemotron", "kind": "stt", "label": "Nemotron", "side": "client" } ] }
                }
            }),
            &[],
        );
        assert_eq!(manifest["name"], "GPT-6-Luna");
        assert_eq!(manifest["voice"]["mode"], "native-duplex");
        assert_eq!(manifest["voice"]["voice_model"], "openai/gpt-live-1");
        // Config-derived full-duplex option plus the agent's client option.
        let options = manifest["voice"]["options"].as_array().unwrap();
        assert!(options.iter().any(|o| o["kind"] == "full-duplex"));
        assert!(options.iter().any(|o| o["id"] == "on-device:nemotron"));
    }

    #[test]
    fn voice_options_merge_agent_overrides_over_config_defaults() {
        // Split engine -> one option per half.
        let split = voice_options(
            &serde_json::json!({
                "engine": { "stt": { "provider": "deepgram", "model": "nova-3" },
                            "tts": { "provider": "elevenlabs", "model": "eleven_turbo_v2_5" } }
            }),
            &[],
        );
        assert_eq!(split.len(), 2);
        assert_eq!(split[0]["kind"], "stt");
        assert_eq!(split[0]["id"], "deepgram:nova-3");
        assert_eq!(split[0]["label"], "nova-3 (cloud)");
        assert_eq!(split[1]["kind"], "tts");
        assert_eq!(split[1]["label"], "eleven_turbo_v2_5 (cloud)");

        // One unsplit provider serves both halves.
        let single = voice_options(
            &serde_json::json!({
                "engine": { "provider": "openai-compatible", "model": "gpt-audio" }
            }),
            &[],
        );
        assert_eq!(single.len(), 2);
        assert_eq!(single[0]["kind"], "stt");
        assert_eq!(single[1]["kind"], "tts");

        // A full-duplex model with no engine -> one full-duplex option.
        let duplex = voice_options(
            &serde_json::json!({
                "backend": "gpt-live", "model": "openai/gpt-live-1"
            }),
            &[],
        );
        assert_eq!(duplex.len(), 1);
        assert_eq!(duplex[0]["kind"], "full-duplex");
        assert_eq!(duplex[0]["backend"], "gpt-live");
        assert_eq!(duplex[0]["label"], "openai/gpt-live-1 (cloud)");

        // The agent manifest overrides by id and adds new options.
        let merged = voice_options(
            &serde_json::json!({
                "engine": { "stt": { "provider": "deepgram", "model": "nova-3" },
                            "tts": { "provider": "elevenlabs", "model": "eleven_turbo_v2_5" } },
                "idfon_manifest": { "voice": { "options": [
                    { "id": "deepgram:nova-3", "kind": "stt", "label": "Deepgram (fast)" },
                    { "id": "on-device:nemotron", "kind": "stt", "label": "Nemotron", "side": "client" }
                ] } }
            }),
            &[],
        );
        assert_eq!(merged.len(), 3);
        let deepgram = merged.iter().find(|o| o["id"] == "deepgram:nova-3").unwrap();
        assert_eq!(deepgram["label"], "Deepgram (fast)");
        assert!(merged.iter().any(|o| o["id"] == "on-device:nemotron"));
    }

    /// A holder's message handler with one admitted sender.
    struct Door {
        inbound: Inbound,
        backend: mpsc::Receiver<IpcFrame>,
        sender: IdentityKey,
        ticket: CapabilityTicket,
        home: PathBuf,
    }

    impl Door {
        async fn open(name: &str) -> Self {
            idfon_core::relay::test_without_relay();
            let home = std::env::temp_dir().join(format!("eve-idfon-door-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&home);
            std::fs::create_dir_all(&home).unwrap();
            let (key, sender) = (IdentityKey::generate(), IdentityKey::generate());
            let ticket = TicketSpec {
                subject: Some(sender.peer_id()),
                capabilities: vec![Capability::MessageReceive],
                expires_at: None,
                ticket_id: "ticket-1".into(),
                ..Default::default()
            }
            .issue(&key)
            .unwrap();
            let (out_tx, backend) = mpsc::channel(64);
            let inbound = Inbound {
                targets: Targets::default(),
                seen: Seen::default(),
                rate_limits: RateLimits::default(),
                out_tx,
                allow: Arc::default(),
                holder_peer_id: key.peer_id(),
                transport: Arc::new(IrohTransport::builder().bind().await.unwrap()),
                key,
                live_registry: Arc::default(),
                live_params: serde_json::json!({}),
                journal: Arc::new(std::sync::Mutex::new(journal::Journal::open(&home).unwrap())),
                stats: Arc::new(std::sync::Mutex::new(stats::Stats::new(home.join("stats.jsonl")))),
                lanes: SharedLanes::default(),
            };
            Self {
                inbound,
                backend,
                sender,
                ticket,
                home,
            }
        }

        async fn say(
            &self,
            key: &str,
            room: Option<&str>,
            text: &str,
        ) -> std::result::Result<MessageAck, TransportError> {
            self.say_with(Some(self.ticket.clone()), key, room, text).await
        }

        async fn say_with(
            &self,
            ticket: Option<CapabilityTicket>,
            key: &str,
            room: Option<&str>,
            text: &str,
        ) -> std::result::Result<MessageAck, TransportError> {
            let sender = self.sender.peer_id();
            let message = sign_message_with_ticket(
                &self.sender,
                sender.clone(),
                next_message_id("msg_"),
                MessageContent::Text { text: text.into() },
                key,
                room.map(str::to_owned),
                ticket,
            )
            .unwrap();
            handle_message(message, sender, self.inbound.clone()).await
        }

        /// The refusal of a message the holder must not take: its code and
        /// whether to try again.
        async fn refused(
            &self,
            ticket: Option<CapabilityTicket>,
            key: &str,
            room: &str,
            text: &str,
        ) -> (ErrorCode, bool) {
            let ack = self.say_with(ticket, key, Some(room), text).await.unwrap();
            match ack.status {
                AckStatus::Rejected(error) => (error.code, error.retryable),
                taken => panic!("{text}: {taken:?}"),
            }
        }

        /// The texts of the turns the agent got since the last look.
        fn turns(&mut self) -> Vec<String> {
            std::iter::from_fn(|| self.backend.try_recv().ok())
                .filter_map(|frame| match frame {
                    IpcFrame::TurnIn { text, .. } => Some(text),
                    _ => None,
                })
                .collect()
        }
    }

    impl Drop for Door {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    #[tokio::test]
    async fn a_message_the_holder_could_not_save_is_taken_when_it_comes_again() {
        let mut door = Door::open("disk-full").await;
        let turns = door.home.join("turns-open");
        std::fs::remove_dir_all(&turns).unwrap();
        assert!(door.say("k1", None, "are you there?").await.is_err());
        assert!(door.turns().is_empty());

        // The sender's app tries again; its message was never taken.
        std::fs::create_dir_all(&turns).unwrap();
        let again = door.say("k1", None, "are you there?").await.unwrap();
        assert!(matches!(again.status, AckStatus::Accepted), "{:?}", again.status);
        assert_eq!(door.turns(), ["are you there?"]);
    }

    #[tokio::test]
    async fn the_agent_hears_it_joined_a_group_not_every_change_to_it() {
        let mut door = Door::open("groups").await;
        let (me, agent) = (door.sender.peer_id(), door.inbound.holder_peer_id.clone());
        let id = "r_000000000000000000000000000000d1";
        let room = Some(id);
        let mut state = GroupState {
            id: id.into(),
            ..GroupState::default()
        };
        state.set_name(&me, Some("Trip".into())).unwrap();
        for member in [me.as_str(), agent.as_str(), "ann"] {
            state.put_in(&me, member, Default::default()).unwrap();
        }
        door.say("k1", room, &state.encode().unwrap()).await.unwrap();
        assert_eq!(door.turns(), ["I added you to the group \"Trip\" (2 other members)."]);
        state.set_name(&me, Some("Trip to Rome".into())).unwrap();
        state.put_in(&me, "bob", Default::default()).unwrap();
        state.set_photo(&me, "aGk=".into()).unwrap();
        let text = state.encode().unwrap();
        door.say("k2", room, &text).await.unwrap();
        // Nor is one that is broken, or sent where it doesn't belong.
        door.say("k3", room, &text[..text.len() - 9]).await.unwrap();
        door.say("k4", None, &text).await.unwrap();
        assert!(door.turns().is_empty());
        door.say("k5", room, "which train?").await.unwrap();
        assert_eq!(door.turns(), ["which train?"]);
    }

    #[tokio::test]
    async fn someone_out_of_a_group_never_reaches_the_agent_in_it() {
        let mut door = Door::open("gate").await;
        let (me, agent) = (door.sender.peer_id(), door.inbound.holder_peer_id.clone());
        let ticket = Some(door.ticket.clone());
        let id = "r_000000000000000000000000000000d2";
        // Not heard of yet: refused for now, and taken once the state came.
        assert_eq!(
            door.refused(ticket.clone(), "k1", id, "hi").await,
            (ErrorCode::Unauthorized, true)
        );
        let mut state = GroupState {
            id: id.into(),
            ..GroupState::default()
        };
        for member in [me.as_str(), agent.as_str(), "ann"] {
            state.put_in(&me, member, Default::default()).unwrap();
        }
        let first = state.encode().unwrap();
        // Adding the agent takes its ticket.
        assert_eq!(
            door.refused(None, "k2", id, &first).await,
            (ErrorCode::CapabilityDenied, false)
        );
        door.say("k3", Some(id), &first).await.unwrap();
        door.say("k1", Some(id), "hi").await.unwrap();
        assert_eq!(door.turns().last().map(String::as_str), Some("hi"));

        // A member changes the group without one, and writes no turn.
        state.take_out(&me, &me);
        door.say_with(None, "k4", Some(id), &state.encode().unwrap())
            .await
            .unwrap();
        for (key, text) in [("k5", "still here"), ("k6", "IDFON-TYPING/1\n"), ("k7", first.as_str())] {
            assert_eq!(
                door.refused(ticket.clone(), key, id, text).await,
                (ErrorCode::CapabilityDenied, false),
                "{text}"
            );
        }
        assert!(door.turns().is_empty());
        // In their own chat with the agent nothing changed.
        door.say("k8", None, "hello").await.unwrap();
        assert_eq!(door.turns(), ["hello"]);
    }

    #[test]
    fn validation_requires_a_holder_ticket_and_real_remote_endpoint() {
        let holder = IdentityKey::generate();
        let sender = IdentityKey::generate();
        let sender_id = sender.peer_id();
        let holder_id = holder.peer_id();
        let ticket = TicketSpec {
            subject: Some(sender_id.clone()),
            capabilities: vec![Capability::MessageReceive],
            expires_at: None,
            ticket_id: "ticket-1".into(),
            ..Default::default()
        }
        .issue(&holder)
        .unwrap();
        let message = sign_message_with_ticket(
            &sender,
            sender_id.clone(),
            "msg-1",
            MessageContent::Text { text: "hello".into() },
            "key-1",
            None,
            Some(ticket),
        )
        .unwrap();
        assert!(validate_message(&message, &sender_id, &[], &holder_id, false).is_ok());

        let no_ticket = sign_message(
            &sender,
            sender_id.clone(),
            "msg-2",
            MessageContent::Text { text: "hello".into() },
            "key-2",
            None,
        )
        .unwrap();
        assert!(matches!(
            validate_message(&no_ticket, &sender_id, &[], &holder_id, false),
            Err(HolderError::CapabilityDenied)
        ));
        assert!(matches!(
            validate_message(&message, "wrong-endpoint", &[], &holder_id, false),
            Err(HolderError::Unauthorized)
        ));

        let expired = TicketSpec {
            subject: Some(sender_id.clone()),
            capabilities: vec![Capability::MessageReceive],
            expires_at: Some("2000-01-01T00:00:00Z".into()),
            ticket_id: "ticket-2".into(),
            ..Default::default()
        }
        .issue(&holder)
        .unwrap();
        let expired_message = sign_message_with_ticket(
            &sender,
            sender_id.clone(),
            "msg-3",
            MessageContent::Text { text: "hello".into() },
            "key-3",
            None,
            Some(expired),
        )
        .unwrap();
        assert!(matches!(
            validate_message(&expired_message, &sender_id, &[], &holder_id, false),
            Err(HolderError::ExpiredTicket)
        ));

        // A public ticket has no subject: admitted only by an opted-in holder,
        // and only while it grants nothing beyond receive.
        let public_ticket = TicketSpec {
            subject: None,
            capabilities: vec![Capability::MessageReceive],
            expires_at: None,
            ticket_id: "ticket-public".into(),
            ..Default::default()
        }
        .issue(&holder)
        .unwrap();
        let public_message = sign_message_with_ticket(
            &sender,
            sender_id.clone(),
            "msg-4",
            MessageContent::Text { text: "hello".into() },
            "key-4",
            None,
            Some(public_ticket.clone()),
        )
        .unwrap();
        assert!(validate_message(&public_message, &sender_id, &[], &holder_id, true).is_ok());
        // ... and the allow list must not undo it, or a public station could
        // never be reached by anyone it has not pre-listed.
        assert!(validate_message(&public_message, &sender_id, &["someone".into()], &holder_id, true).is_ok());
        assert!(matches!(
            validate_message(&public_message, &sender_id, &[], &holder_id, false),
            Err(HolderError::CapabilityDenied)
        ));
        let public_write = TicketSpec {
            subject: None,
            capabilities: vec![Capability::MessageReceive, Capability::MessageSend],
            expires_at: None,
            ticket_id: "ticket-public-wide".into(),
            ..Default::default()
        }
        .issue(&holder)
        .unwrap();
        let wide_message = sign_message_with_ticket(
            &sender,
            sender_id.clone(),
            "msg-5",
            MessageContent::Text { text: "hello".into() },
            "key-5",
            None,
            Some(public_write),
        )
        .unwrap();
        assert!(matches!(
            validate_message(&wide_message, &sender_id, &[], &holder_id, true),
            Err(HolderError::CapabilityDenied)
        ));
    }

    #[tokio::test]
    async fn rate_limit_is_per_peer_and_bounded() {
        let limits = RateLimits::default();
        for _ in 0..MAX_MESSAGES_PER_PEER_PER_MINUTE {
            assert!(admit_message(&limits, "peer-a").await);
        }
        assert!(!admit_message(&limits, "peer-a").await);
        assert!(admit_message(&limits, "peer-b").await);
    }

    #[test]
    fn input_response_extracts_json_payload() {
        let encoded = BASE64.encode(r#"[{"requestId":"req","optionId":"approve"}]"#);
        let text = format!("IDFON-HITL-RESPONSE/1\npayload={encoded}");
        assert_eq!(
            parse_input_response(&text),
            Some(serde_json::json!([{"requestId": "req", "optionId": "approve"}]))
        );
    }

    #[test]
    fn blob_key_is_created_once_and_kept() {
        use std::os::unix::fs::PermissionsExt as _;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = std::env::temp_dir().join(format!("eve-blob-key-{}-{nanos}", std::process::id()));
        let first = blob_key(&home).unwrap();
        let second = blob_key(&home).unwrap();
        assert_eq!(first.public(), second.public());
        let mode = std::fs::metadata(home.join("blob.key")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::write(home.join("blob.key"), "not hex").unwrap();
        assert!(blob_key(&home).is_err());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn data_envelope_extracts_blob_ticket_and_size() {
        assert_eq!(
            parse_data_envelope("IDFON-DATA/1\nticket=blob-ticket\nsize=42"),
            Some(("blob-ticket".into(), Some(42)))
        );
        assert_eq!(parse_data_envelope("hello"), None);
    }

    #[test]
    fn recording_envelope_extracts_blob_ticket() {
        let text = "IDFON-RECORDING/1\nid=x\ncodec=opus\nchannels=1\nsample_rate=48000\nduration_ms=1200\nsender_id=peer\nticket=blob-rec";
        assert_eq!(parse_data_envelope(text), Some(("blob-rec".into(), None)));
    }

    #[test]
    fn a2a_envelope_round_trips_and_rejects_plain_text() {
        let trace = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let encoded = encode_a2a_envelope(1, "hello\npeer", Some(trace), Some("correlate"));
        assert_eq!(
            parse_a2a_envelope(&encoded),
            Some(A2aEnvelope {
                depth: 1,
                text: "hello\npeer".into(),
                trace: Some(trace.into()),
                telemetry: Some("correlate".into()),
            })
        );
        // Older payloads without trace/telemetry still parse.
        assert_eq!(
            parse_a2a_envelope(&encode_a2a_envelope(1, "x", None, None)),
            Some(A2aEnvelope {
                depth: 1,
                text: "x".into(),
                trace: None,
                telemetry: None,
            })
        );
        assert_eq!(parse_a2a_envelope("hello"), None);
    }

    #[test]
    fn a_turn_waiting_for_approval_keeps_its_asker() {
        // What the Eve channel sends (`extension/channels/idfon.ts`).
        assert!(!ends_turn("authorization.required"));
        assert!(!ends_turn("authorization.completed"));
        assert!(ends_turn("turn.failed"));
        assert!(ends_turn("turn.cancelled"));
    }

    #[test]
    fn status_envelope_round_trips_and_rejects_plain_text() {
        let encoded = encode_status_envelope("turn.cancelled", &serde_json::json!({"reason": "user"})).unwrap();
        assert_eq!(
            parse_status_envelope(&encoded),
            Some(("turn.cancelled".into(), serde_json::json!({"reason": "user"}),))
        );
        assert_eq!(parse_status_envelope("hello"), None);
    }

    #[test]
    fn data_envelope_ignores_a_trailing_reference() {
        // A voice memo can carry a trailing reference envelope (ask about an
        // artifact region); attachment parsing must stop at its header.
        let combined = "IDFON-RECORDING/1\nid=a\ncodec=pcm\nduration_ms=2500\nticket=tkt-2\nIDFON-REF/1\n{\"text\":\"\",\"refs\":[]}";
        assert_eq!(parse_data_envelope(combined), Some(("tkt-2".into(), None)));
        assert_eq!(
            parse_data_envelope("IDFON-DATA/1\nticket=t\nsize=12\n"),
            Some(("t".into(), Some(12)))
        );
        assert_eq!(parse_data_envelope("plain text"), None);
    }

    /// Frames cross the holder's channels as values, but the journal keeps
    /// them as JSON and the bridge posts them to Eve as JSON.
    fn json_round_trip(frame: &IpcFrame) -> IpcFrame {
        serde_json::from_slice(&serde_json::to_vec(frame).unwrap()).unwrap()
    }

    #[test]
    fn turn_frame_round_trips_as_json() {
        let frame = IpcFrame::TurnIn {
            message_id: "msg-1".into(),
            peer_id: "peer".into(),
            endpoint_id: "endpoint".into(),
            idempotency_key: "key".into(),
            conversation: Some("thread".into()),
            room: false,
            text: "hello".into(),
            blob_ticket: None,
            size_bytes: None,
            a2a_depth: None,
            capabilities: None,
            source: None,
            trace: Some("00-trace-1".into()),
            context: Some("Client STT=Apple Built-in".into()),
            received_at_ms: Some(1_700_000_000_000),
        };
        assert!(
            matches!(json_round_trip(&frame), IpcFrame::TurnIn { text, trace, context, received_at_ms, .. } if text == "hello" && trace.as_deref() == Some("00-trace-1") && context.as_deref() == Some("Client STT=Apple Built-in") && received_at_ms == Some(1_700_000_000_000))
        );
    }

    #[test]
    fn ticket_issue_frame_round_trips_as_json() {
        let frame = IpcFrame::TicketIssue {
            request_id: "r1".into(),
            subject: "peer-a".into(),
            capabilities: vec!["agent.receive".into()],
        };
        match json_round_trip(&frame) {
            IpcFrame::TicketIssue {
                request_id,
                subject,
                capabilities,
            } => {
                assert_eq!(request_id, "r1");
                assert_eq!(subject, "peer-a");
                assert_eq!(capabilities, vec!["agent.receive".to_string()]);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn allow_file_parses_dedupes_and_missing_is_empty() {
        let dir = std::env::temp_dir().join(format!("eve-allow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("allow");
        std::fs::write(&path, "peer-a\n\n peer-b \npeer-a\n").unwrap();
        assert_eq!(load_allow_file(&path), vec!["peer-a", "peer-b"]);
        assert!(load_allow_file(&dir.join("missing")).is_empty());
        // Static --allow entries survive the file reload (union, not replace).
        assert_eq!(
            merge_allow(&["daemon".to_string()], &load_allow_file(&path)),
            vec!["daemon", "peer-a", "peer-b"]
        );
    }

    #[test]
    fn ambient_envelopes_are_not_turns() {
        assert_eq!(
            ambient_envelope("IDFON-PRESENCE/1\nstate=online\n"),
            Some("IDFON-PRESENCE/1")
        );
        assert_eq!(ambient_envelope("IDFON-TYPING/1\r\nstate=on"), Some("IDFON-TYPING/1"));
        assert_eq!(ambient_envelope("IDFON-DOORBELL/1\nkey=abc"), Some("IDFON-DOORBELL/1"));
        // What the apps send now, to agents too: on pairing and at each new key.
        assert_eq!(ambient_envelope("IDFON-DOORBELL/2\nkey=abc"), Some("IDFON-DOORBELL/2"));
        assert_eq!(
            ambient_envelope("IDFON-HOLLER/1\naction=allow\nlevel=all"),
            Some("IDFON-HOLLER/1")
        );
        assert_eq!(
            ambient_envelope("IDFON-INTRO/1\nto=abc\nname=Bob"),
            Some("IDFON-INTRO/1")
        );
        assert_eq!(ambient_envelope("IDFON-SHARE/1\nshare=ask"), Some("IDFON-SHARE/1"));
        assert_eq!(ambient_envelope("IDFON-UNSEND/1\nref=k1"), Some("IDFON-UNSEND/1"));
        assert_eq!(ambient_envelope("IDFON-DEVICES/1\n"), Some("IDFON-DEVICES/1"));
        assert_eq!(
            ambient_envelope("IDFON-PROFILE-CHECK/1\nhave="),
            Some("IDFON-PROFILE-CHECK/1")
        );
        assert_eq!(ambient_envelope("hello"), None);
        assert_eq!(ambient_envelope("IDFON-LIVE/1\naction=start"), None);
        assert_eq!(ambient_envelope("IDFON-UI-ACTION/1\nid=x"), None);
        assert_eq!(ambient_envelope("IDFON-PRESENCE/10\nstate=online"), None);
        assert_eq!(ambient_envelope(""), None);
    }

    #[test]
    fn annotation_envelopes_are_stripped_from_the_turn() {
        let wire = "@Ann lunch?\nIDFON-MENTION/1\npayload=W3siaWQiOiJhIn1d";
        assert_eq!(strip_annotation_envelopes(wire), "@Ann lunch?");
        assert_eq!(
            strip_annotation_envelopes("@Ann see this\nIDFON-MENTION/1\npayload=x\nIDFON-REF/1\n{}"),
            "@Ann see this\nIDFON-REF/1\n{}"
        );
        let link = "look https://example.com\nIDFON-LINK/1\nurl=https://example.com\ntitle=QQ==\nimage=/9j/4A==";
        assert_eq!(strip_annotation_envelopes(link), "look https://example.com");
        let both =
            "@Ann https://a.example\nIDFON-MENTION/1\npayload=x\nIDFON-LINK/1\nurl=https://a.example\ntitle=QQ==";
        assert_eq!(strip_annotation_envelopes(both), "@Ann https://a.example");
        assert_eq!(
            strip_annotation_envelopes("hi, it's Maya\nIDFON-FROM/1\nname=TWF5YQ=="),
            "hi, it's Maya"
        );
        assert_eq!(strip_annotation_envelopes("plain text"), "plain text");
        assert_eq!(
            strip_annotation_envelopes("quoting IDFON-MENTION/1\nnot one"),
            "quoting IDFON-MENTION/1\nnot one",
            "only alone on a line"
        );
    }

    #[test]
    fn strip_envelopes_keeps_only_spoken_text() {
        assert_eq!(strip_envelopes("Pong."), "Pong.");
        assert_eq!(
            strip_envelopes("Here you go.\nIDFON-ARTIFACT/1\n{\"a\":1}"),
            "Here you go."
        );
        assert_eq!(strip_envelopes("IDFON-DATA/1\n{}"), "");
    }
}

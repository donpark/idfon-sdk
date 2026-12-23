//! The holder's side of its Eve agent (`serve --eve-url`), in process. It did
//! this as a separate Node process (`bridge.mjs`) until hosting step 3
//! (idfon-home `docs/agent-hosting-plan.md`).
//!
//! - Turns, input responses and status events the holder admits are posted
//!   to Eve's `POST {eve_url}/idfon/turn|input|status`, and each turn's
//!   outcome goes back to the holder's journal as `turn.ack`.
//! - `127.0.0.1:PORT` serves the routes the Eve extension
//!   (`integrations/eve-idfon/extension/bridge.ts`) and voice engines call:
//!   replies, blobs, sends, cards, live publishing, the caller-audio SSE
//!   stream. Every route but `/health` needs `x-idfon-channel-secret`.
//!
//! Frames stay [`IpcFrame`] values on the holder's two channels; nothing is
//! serialized in between. The chat backend (`chat.rs`) takes the same two
//! channels in its place. Log lines keep the
//! old bridge's messages under target `idfon.bridge` (scripts grep them).

use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use anyhow::{anyhow, Context, Result};
use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::{stream, StreamExt};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::{
    net::TcpListener,
    sync::{broadcast, mpsc, oneshot},
};

use crate::{locked, IpcFrame};

const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
/// Turn ids kept for speak correlation. An answer does not remove its turn's
/// id (a reply comes in parts, and once per member in a room), so each id
/// ages out [`TURN_ID_TTL`] after its turn reached the bridge, and past this
/// many the oldest goes first.
const MAX_TURN_IDS: usize = 5000;
/// How long a turn's id answers its replies: a run's replies come well
/// within it; a reply after it loses only its correlation id.
const TURN_ID_TTL: Duration = Duration::from_secs(60 * 60);
const SECRET_HEADER: &str = "x-idfon-channel-secret";
/// When a person's answer to a prompt goes to Eve again after Eve was down (a
/// restart, a rebuild) or failed. The journal resends turns; an answer has no
/// other copy, its sender's app has been told it arrived, and without it the
/// turn that asked waits for good.
const ANSWER_PAUSES: [Duration; 6] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(20),
    Duration::from_secs(40),
];
const DEFAULT_SSE_HEARTBEAT_MS: f64 = 25_000.0;
const DEFAULT_REPLY_TIMEOUT_MS: f64 = 60_000.0;
/// Caller-audio frames buffered per SSE subscriber (about 20 s of 20 ms
/// frames) before a slow reader starts losing them.
const AUDIO_BUFFER_FRAMES: usize = 1024;
const POST_ROUTES: &[&str] = &[
    "/reply",
    "/blob",
    "/blob/put",
    "/records/drain",
    "/voice/info",
    "/stream/append",
    "/live/audio",
    "/input",
    "/send",
    "/card",
    "/status",
    "/live/publish",
    "/files/publish",
    "/live/stop",
];

/// What the in-process bridge needs besides the holder's channels.
pub struct BridgeConfig {
    /// The agent's Eve server, without a trailing slash.
    pub eve_url: String,
    /// Shared with the agent's extension: sent to Eve, required on every route.
    pub secret: String,
    /// Comment line interval on `GET /live/stream`.
    pub sse_heartbeat: Duration,
}

impl BridgeConfig {
    /// Builds the config from `--eve-url` and the environment. Fails closed:
    /// no `IDFON_BRIDGE_SECRET`, no bridge (there is no default secret).
    pub fn from_env(eve_url: &str) -> Result<Self> {
        Self::new(
            eve_url,
            std::env::var("IDFON_BRIDGE_SECRET").ok(),
            std::env::var("IDFON_BRIDGE_SSE_HEARTBEAT_MS").ok().as_deref(),
        )
    }

    fn new(eve_url: &str, secret: Option<String>, heartbeat: Option<&str>) -> Result<Self> {
        let secret = secret.filter(|secret| !secret.is_empty()).ok_or_else(|| {
            anyhow!("--eve-url needs IDFON_BRIDGE_SECRET in the environment (never on the command line)")
        })?;
        reqwest::Url::parse(eve_url).with_context(|| format!("invalid --eve-url {eve_url}"))?;
        Ok(Self {
            eve_url: eve_url.trim_end_matches('/').to_owned(),
            secret,
            sse_heartbeat: sse_heartbeat(heartbeat),
        })
    }
}

/// `Number(IDFON_BRIDGE_SSE_HEARTBEAT_MS) || 25000`, at least 1 ms.
fn sse_heartbeat(value: Option<&str>) -> Duration {
    let ms = value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|ms| *ms != 0.0 && !ms.is_nan())
        .unwrap_or(DEFAULT_SSE_HEARTBEAT_MS);
    Duration::from_millis(ms.clamp(1.0, u32::MAX as f64) as u64)
}

/// Starts the bridge: the dispatcher that takes the holder's frames, and the
/// HTTP routes on `listener`. Both keep their channel ends for the life of
/// the process, so the holder's frame loop never ends.
pub(crate) fn spawn(
    config: BridgeConfig,
    listener: TcpListener,
    from_holder: mpsc::Receiver<IpcFrame>,
    to_holder: mpsc::Sender<IpcFrame>,
) -> Result<()> {
    let port = listener.local_addr().context("bridge address")?.port();
    let http = reqwest::Client::builder()
        // undici's defaults, which bridge.mjs ran with.
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(300))
        .build()
        .context("bridge HTTP client")?;
    let bridge = Arc::new(Bridge {
        eve_url: config.eve_url,
        secret: config.secret,
        http,
        to_holder,
        pending: Waiters::default(),
        replies: Waiters::default(),
        turn_of: Mutex::default(),
        voice_info: Mutex::default(),
        audio: broadcast::channel(AUDIO_BUFFER_FRAMES).0,
        next_request: AtomicU64::new(1),
        sse_heartbeat: config.sse_heartbeat,
    });
    tokio::spawn(Arc::clone(&bridge).dispatch(from_holder));
    let app = axum::Router::new().fallback(handle).with_state(bridge);
    tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app).await {
            tracing::error!(target: "idfon.bridge", error = %error, "bridge server stopped");
        }
    });
    tracing::info!(target: "idfon.bridge", port, "bridge listening");
    Ok(())
}

type Outcome<T> = std::result::Result<T, String>;
type Waiter<T> = oneshot::Sender<Outcome<T>>;

/// Requests waiting on an answer, by key. Each waiter has an id, so a stale
/// request cleaning up never removes a newer waiter under the same key.
struct Waiters<T> {
    next: AtomicU64,
    // carried-state: scope=request, ends=the answer or the request's own timeout removes its waiter
    map: Mutex<HashMap<String, (u64, Waiter<T>)>>,
}

impl<T> Default for Waiters<T> {
    fn default() -> Self {
        Self {
            next: AtomicU64::new(1),
            map: Mutex::default(),
        }
    }
}

impl<T> Waiters<T> {
    fn add(&self, key: &str) -> (u64, oneshot::Receiver<Outcome<T>>) {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        locked(&self.map).insert(key.to_owned(), (id, tx));
        (id, rx)
    }

    fn take(&self, key: &str) -> Option<Waiter<T>> {
        locked(&self.map).remove(key).map(|(_, tx)| tx)
    }

    fn remove(&self, key: &str, id: u64) -> Option<Waiter<T>> {
        let mut map = locked(&self.map);
        if map.get(key).is_some_and(|(owner, _)| *owner == id) {
            map.remove(key).map(|(_, tx)| tx)
        } else {
            None
        }
    }
}

/// Caller turn ids by the turn's message id ([`MAX_TURN_IDS`],
/// [`TURN_ID_TTL`]).
#[derive(Default)]
struct TurnIds {
    map: HashMap<String, (String, Instant)>,
}

impl TurnIds {
    fn insert(&mut self, message_id: &str, turn_id: &str, now: Instant) {
        self.map
            .retain(|_, (_, at)| now.saturating_duration_since(*at) < TURN_ID_TTL);
        self.map.insert(message_id.to_owned(), (turn_id.to_owned(), now));
        while self.map.len() > MAX_TURN_IDS {
            let Some(oldest) = self
                .map
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.map.remove(&oldest);
        }
    }

    fn get(&self, message_id: &str, now: Instant) -> Option<String> {
        self.map
            .get(message_id)
            .filter(|(_, at)| now.saturating_duration_since(*at) < TURN_ID_TTL)
            .map(|(turn_id, _)| turn_id.clone())
    }
}

struct Bridge {
    eve_url: String,
    secret: String,
    http: reqwest::Client,
    to_holder: mpsc::Sender<IpcFrame>,
    /// Holder requests awaiting their result frame: by `request_id`, or by
    /// `in_reply_to` for a reply.
    pending: Waiters<IpcFrame>,
    /// Sends awaiting a reply turn. An intro asks the target agent for a
    /// card and holds the caller's turn open until it arrives (keyed by the
    /// `reply_to` id the two agents carry in the text); a local send waits
    /// for this instance's own agent to POST `/reply`.
    replies: Waiters<Value>,
    /// Reply correlation (`docs/voice-agent-loop-contract.md`): a turn whose
    /// context has `Turn: <id>` is answered with that id as the reply's
    /// `speak.correlation_id`, applied here, never left to the model. Keyed
    /// by the turn's message id ([`answered_turn`]).
    // carried-state: scope=session, ends=each entry expires TURN_ID_TTL after its turn reached the bridge; past MAX_TURN_IDS the oldest is dropped (a lost entry costs only the correlation id)
    turn_of: Mutex<TurnIds>,
    /// The pipeline this holder runs (`voice.info` at startup), merged with
    /// what a live engine declares on `/voice/info`.
    voice_info: Mutex<Option<Value>>,
    /// Caller-audio `data:` lines for the `/live/stream` subscribers.
    audio: broadcast::Sender<Bytes>,
    next_request: AtomicU64,
    sse_heartbeat: Duration,
}

/// What Eve did with a turn, for the holder's journal (`turn.ack`): accepted
/// closes it, rejected closes it for good (it can never succeed), failed
/// leaves it to be resent. Eve drops a resent turn by its idempotency key.
fn turn_status(http_status: u16) -> &'static str {
    match http_status {
        200..=299 => "accepted",
        400 | 413 | 422 => "rejected",
        _ => "failed",
    }
}

impl Bridge {
    fn next_id(&self) -> u64 {
        self.next_request.fetch_add(1, Ordering::Relaxed)
    }

    async fn dispatch(self: Arc<Self>, mut from_holder: mpsc::Receiver<IpcFrame>) {
        while let Some(frame) = from_holder.recv().await {
            match frame {
                IpcFrame::TurnIn { .. } | IpcFrame::InputIn { .. } | IpcFrame::StatusIn { .. } => self.forward(frame),
                IpcFrame::AudioFrameOut { .. } | IpcFrame::LiveCallEnd { .. } => {
                    // No subscriber is not an error: frames between readers drop.
                    // A call end can drop too (a lagging reader); the engine
                    // then ends the call when its frames stop.
                    let _ = self
                        .audio
                        .send(Bytes::from(format!("data: {}\n\n", frame_json(&frame))));
                }
                IpcFrame::VoiceInfo { info } => {
                    let info = (!info.is_null()).then_some(info);
                    tracing::info!(
                        target: "idfon.bridge",
                        mode = %field_text(info.as_ref(), "mode"),
                        backend = %field_text(info.as_ref(), "backend"),
                        "voice pipeline info received"
                    );
                    *locked(&self.voice_info) = info;
                }
                IpcFrame::ReplyAck { ref in_reply_to, .. } => {
                    let key = in_reply_to.clone();
                    self.resolve(&key, frame);
                }
                IpcFrame::BlobResult { ref request_id, .. }
                | IpcFrame::BlobPutResult { ref request_id, .. }
                | IpcFrame::RecordsDrainResult { ref request_id, .. }
                | IpcFrame::StreamAppendResult { ref request_id, .. }
                | IpcFrame::AudioAppendResult { ref request_id, .. }
                | IpcFrame::TicketIssueResult { ref request_id, .. }
                | IpcFrame::InputAck { ref request_id, .. }
                | IpcFrame::PeerSendAck { ref request_id, .. }
                | IpcFrame::StatusAck { ref request_id, .. }
                | IpcFrame::LivePublishResult { ref request_id, .. }
                | IpcFrame::LiveStopResult { ref request_id, .. } => {
                    let key = request_id.clone();
                    self.resolve(&key, frame);
                }
                IpcFrame::Error {
                    code,
                    message,
                    request_id,
                } => {
                    // Only the request that failed: a stranger's refused
                    // message must not fail the replies under way.
                    if let Some(waiter) = request_id.and_then(|key| self.pending.take(&key)) {
                        let _ = waiter.send(Err(format!("Error: {code}: {message}")));
                    }
                    // `message` is the event's own field in tracing; the holder's
                    // text goes in `error`.
                    tracing::error!(target: "idfon.bridge", code = %code, error = %message, "holder error");
                }
                _ => {}
            }
        }
    }

    fn resolve(&self, key: &str, frame: IpcFrame) {
        if let Some(waiter) = self.pending.take(key) {
            let _ = waiter.send(Ok(frame));
        }
    }

    /// Posts an inbound turn, input response or status event to Eve. Never
    /// blocks the dispatcher: the holder may be waiting to hand it a frame.
    fn forward(self: &Arc<Self>, frame: IpcFrame) {
        let (kind, path, message_id, peer_id, conversation, trace) = match &frame {
            IpcFrame::TurnIn {
                message_id,
                peer_id,
                conversation,
                trace,
                ..
            } => ("turn.in", "/idfon/turn", message_id, peer_id, conversation, trace),
            IpcFrame::InputIn {
                message_id,
                peer_id,
                conversation,
                trace,
                ..
            } => ("input.in", "/idfon/input", message_id, peer_id, conversation, trace),
            IpcFrame::StatusIn {
                message_id,
                peer_id,
                conversation,
                trace,
                ..
            } => ("status.in", "/idfon/status", message_id, peer_id, conversation, trace),
            _ => return,
        };
        let (message_id, peer_id, trace) = (message_id.clone(), peer_id.clone(), trace.clone());
        tracing::info!(
            target: "idfon.bridge",
            r#type = kind,
            message_id = %message_id,
            peer_id = %peer_id,
            conversation = conversation.as_deref().unwrap_or(""),
            trace = trace.as_deref().unwrap_or(""),
            "forwarding to agent"
        );
        let is_turn = kind == "turn.in";
        if let IpcFrame::TurnIn {
            text, context, peer_id, ..
        } = &frame
        {
            // A reply to an in-flight intro is consumed here, not forwarded:
            // only from the peer it was asked of, or a stranger who guessed
            // the id would answer with a card of their own.
            let key = reply_to_of(text).map(|reply_to| intro_key(peer_id, reply_to));
            if let Some(waiter) = key.and_then(|key| self.replies.take(&key)) {
                let _ = waiter.send(Ok(serde_json::to_value(&frame).unwrap_or(Value::Null)));
                self.ack_turn(message_id, "accepted");
                return;
            }
            if !message_id.is_empty() {
                if let Some(turn_id) = context.as_deref().and_then(turn_id_of) {
                    locked(&self.turn_of).insert(&message_id, turn_id, Instant::now());
                }
            }
        }
        let bridge = Arc::clone(self);
        tokio::spawn(async move {
            let mut pauses = if kind == "input.in" { &ANSWER_PAUSES[..] } else { &[] }.iter();
            let sent = loop {
                let sent = bridge
                    .http
                    .post(format!("{}{path}", bridge.eve_url))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(SECRET_HEADER, &bridge.secret)
                    .body(frame_json(&frame))
                    .send()
                    .await;
                let taken = sent.as_ref().is_ok_and(|response| !response.status().is_server_error());
                match pauses.next() {
                    Some(pause) if !taken => tokio::time::sleep(*pause).await,
                    _ => break sent,
                }
            };
            let trace = trace.as_deref().unwrap_or("");
            match sent {
                Ok(response) => {
                    let status = response.status().as_u16();
                    // Boundary event: the agent edge's outcome. A non-2xx here
                    // is the usual cause of "the holder got a turn but no
                    // reply came back".
                    if !response.status().is_success() {
                        let body = response.text().await.unwrap_or_default();
                        tracing::error!(
                            target: "idfon.bridge",
                            r#type = kind,
                            message_id = %message_id,
                            peer_id = %peer_id,
                            trace,
                            status,
                            body = %truncate(&body, 500),
                            "agent rejected turn"
                        );
                    }
                    if is_turn {
                        bridge.ack_turn(message_id, turn_status(status));
                    }
                }
                Err(error) => {
                    tracing::error!(
                        target: "idfon.bridge",
                        r#type = kind,
                        message_id = %message_id,
                        peer_id = %peer_id,
                        trace,
                        error = %error,
                        "delivery failed"
                    );
                    if is_turn {
                        bridge.ack_turn(message_id, "failed");
                    }
                }
            }
        });
    }

    fn ack_turn(&self, message_id: String, status: &str) {
        let to_holder = self.to_holder.clone();
        let frame = IpcFrame::TurnAck {
            message_id: message_id.clone(),
            status: status.to_owned(),
        };
        tokio::spawn(async move {
            if to_holder.send(frame).await.is_err() {
                tracing::error!(target: "idfon.bridge", message_id = %message_id, error = "holder stopped", "turn ack failed");
            }
        });
    }

    fn authorized(&self, headers: &HeaderMap) -> bool {
        // Repeated headers join with ", ", as Node presented them.
        let mut values = headers.get_all(SECRET_HEADER).iter();
        let Some(first) = values.next() else {
            return false;
        };
        let mut provided = first.as_bytes().to_vec();
        for value in values {
            provided.extend_from_slice(b", ");
            provided.extend_from_slice(value.as_bytes());
        }
        provided.ct_eq(self.secret.as_bytes()).into()
    }

    /// Hands `frame` to the holder and waits for the frame that answers `key`.
    async fn request(&self, key: &str, frame: IpcFrame) -> Outcome<IpcFrame> {
        let (id, rx) = self.pending.add(key);
        let outcome = match self.to_holder.send(frame).await {
            Ok(()) => rx.await.unwrap_or_else(|_| Err("Error: request superseded".into())),
            Err(_) => Err("Error: holder stopped".into()),
        };
        if outcome.is_err() {
            self.pending.remove(key, id);
        }
        outcome
    }

    async fn round_trip(&self, key: &str, frame: IpcFrame) -> Response {
        match self.request(key, frame).await {
            Ok(result) => json_response(StatusCode::OK, frame_json(&result)),
            Err(error) => text(StatusCode::BAD_GATEWAY, format!("{error}\n")),
        }
    }

    /// Waits for a reply under `key`, failing after `timeout`.
    fn wait_reply(self: &Arc<Self>, key: &str, timeout: Duration) -> (u64, oneshot::Receiver<Outcome<Value>>) {
        let (id, rx) = self.replies.add(key);
        let bridge = Arc::clone(self);
        let key = key.to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            if let Some(waiter) = bridge.replies.remove(&key, id) {
                let _ = waiter.send(Err("Error: timed out waiting for reply".into()));
            }
        });
        (id, rx)
    }

    fn live_stream(&self) -> Response {
        let audio = self.audio.subscribe();
        let period = self.sse_heartbeat;
        let mut heartbeat = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Between calls the stream carries nothing, and Node's fetch drops a
        // body silent for 300 s (the voice relay died and reloaded its models
        // every 5 minutes). A comment line keeps it alive; readers skip events
        // without a `data:` line.
        let events = stream::unfold((audio, heartbeat), |(mut audio, mut heartbeat)| async move {
            loop {
                tokio::select! {
                    line = audio.recv() => match line {
                        Ok(line) => return Some((Ok::<_, Infallible>(line), (audio, heartbeat))),
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(target: "idfon.bridge", skipped, "live stream reader lagged; frames dropped");
                        }
                        Err(broadcast::error::RecvError::Closed) => return None,
                    },
                    _ = heartbeat.tick() => {
                        return Some((Ok(Bytes::from_static(b": keepalive\n\n")), (audio, heartbeat)));
                    }
                }
            }
        });
        let body = stream::once(async { Ok(Bytes::from_static(b": connected\n\n")) }).chain(events);
        (
            [
                (header::CONTENT_TYPE, "text/event-stream"),
                (header::CACHE_CONTROL, "no-cache"),
                (header::CONNECTION, "keep-alive"),
            ],
            Body::from_stream(body),
        )
            .into_response()
    }

    async fn send(self: &Arc<Self>, body: Value) -> Response {
        // The capability ticket is optional: holders attach only grants whose
        // issuer is the target, and a ticketless message rides the receiver's
        // signature + known-peer gate. When present it is an object or token.
        let ticket = match present(&body, "capability_ticket") {
            None => Some(Value::Null),
            Some(ticket @ (Value::Object(_) | Value::String(_))) => Some(ticket.clone()),
            Some(_) => None,
        };
        let (Some(peer_id), Some(endpoint_id), Some(message), Some(capability_ticket)) = (
            string(&body, "peer_id"),
            string(&body, "endpoint_id"),
            nonempty(&body, "text"),
            ticket,
        ) else {
            return bad_request("invalid peer send\n");
        };
        let request_id = format!("peer-{}", self.next_id());
        let await_reply = field(&body, "await_reply") == Some(&Value::Bool(true));
        let reply_to = nonempty(&body, "reply_to");
        if await_reply && reply_to.is_none() {
            return bad_request("reply_to is required with await_reply\n");
        }
        let mut reply = None;
        if let (true, Some(reply_to)) = (await_reply, reply_to) {
            let timeout = reply_timeout(field(&body, "reply_timeout_ms"));
            // `local: true`: the voice engine wraps THIS instance's agent. The
            // carrier refuses "Connecting to ourself is not supported", so the
            // turn goes to the local agent and resolves when it POSTs `/reply`
            // (keyed by the agent's in_reply_to compound).
            let local_id = format!("local-{}", self.next_id());
            if field(&body, "local") == Some(&Value::Bool(true)) {
                let key = format!("{local_id}|{local_id}|{peer_id}");
                let (id, rx) = self.wait_reply(&key, timeout);
                return self.send_local(&body, &local_id, &key, id, rx).await;
            }
            let key = intro_key(peer_id, reply_to);
            let waiting = self.wait_reply(&key, timeout);
            reply = Some((key, waiting));
        }
        // Typed here; bridge.mjs passed them through and a mistyped one broke
        // the holder's frame decoding.
        let conversation = optional_string(&body, "conversation");
        let a2a_depth = match present(&body, "a2a_depth") {
            None => Some(0),
            Some(depth) => depth.as_u64().and_then(|depth| u8::try_from(depth).ok()),
        };
        let (Ok(conversation), Some(a2a_depth)) = (conversation, a2a_depth) else {
            if let Some((key, (id, _))) = &reply {
                self.replies.remove(key, *id);
            }
            return bad_request("invalid peer send\n");
        };
        let frame = IpcFrame::PeerSendOut {
            request_id: request_id.clone(),
            peer_id: peer_id.to_owned(),
            endpoint_id: endpoint_id.to_owned(),
            conversation,
            text: message.to_owned(),
            capability_ticket,
            a2a_depth,
        };
        let outcome = match (self.request(&request_id, frame).await, reply.as_mut()) {
            (Err(error), _) => Err(error),
            (Ok(ack), None) => Ok(frame_value(&ack)),
            (Ok(ack), Some((_, (_, rx)))) => match rx.await {
                Ok(Ok(turn)) => {
                    let mut result = frame_value(&ack);
                    if let Value::Object(result) = &mut result {
                        result.insert("reply".into(), turn);
                    }
                    Ok(result)
                }
                Ok(Err(error)) => Err(error),
                Err(_) => Err("Error: reply superseded".into()),
            },
        };
        match outcome {
            Ok(result) => json_response(StatusCode::OK, result.to_string()),
            Err(error) => {
                if let Some((key, (id, _))) = &reply {
                    self.replies.remove(key, *id);
                }
                text(StatusCode::BAD_GATEWAY, format!("{error}\n"))
            }
        }
    }

    async fn send_local(
        &self,
        body: &Value,
        local_id: &str,
        key: &str,
        id: u64,
        rx: oneshot::Receiver<Outcome<Value>>,
    ) -> Response {
        let mut turn = Map::new();
        turn.insert("message_id".into(), Value::from(local_id));
        for name in ["peer_id", "endpoint_id"] {
            turn.insert(name.into(), field(body, name).cloned().unwrap_or(Value::Null));
        }
        turn.insert("idempotency_key".into(), Value::from(local_id));
        turn.insert("text".into(), field(body, "text").cloned().unwrap_or(Value::Null));
        for name in ["trace", "context"] {
            if let Some(value) = field(body, name) {
                turn.insert(name.into(), value.clone());
            }
        }
        // Before the post (bridge.mjs set it after): an agent that answers
        // fast must still get its reply correlated.
        if let Some(turn_id) = string(body, "context").and_then(turn_id_of) {
            locked(&self.turn_of).insert(local_id, turn_id, Instant::now());
        }
        let sent = self
            .http
            .post(format!("{}/idfon/turn", self.eve_url))
            .header(header::CONTENT_TYPE, "application/json")
            .header(SECRET_HEADER, &self.secret)
            .body(Value::Object(turn).to_string())
            .send()
            .await;
        match sent {
            Ok(response) if !response.status().is_success() => {
                let status = response.status().as_u16();
                let body = response.text().await.unwrap_or_default();
                tracing::error!(target: "idfon.bridge", status, body = %truncate(&body, 300), "local turn rejected");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!(target: "idfon.bridge", error = %error, "local turn delivery failed");
            }
        }
        match rx.await {
            Ok(Ok(reply)) => json_response(StatusCode::OK, json!({ "ok": true, "reply": reply }).to_string()),
            outcome => {
                self.replies.remove(key, id);
                let error = match outcome {
                    Ok(Err(error)) => error,
                    _ => "Error: reply superseded".into(),
                };
                json_response(StatusCode::GATEWAY_TIMEOUT, json!({ "error": error }).to_string())
            }
        }
    }

    /// The agent's own holder signs a fresh, subject-bound "business card"
    /// (endpoint address + capability ticket) for `subject`.
    async fn card(&self, body: Value) -> Response {
        let Some(subject) = nonempty(&body, "subject") else {
            return bad_request("invalid card request\n");
        };
        let capabilities = match field(&body, "capabilities") {
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>(),
            _ => Some(Vec::new()),
        };
        let Some(capabilities) = capabilities else {
            return bad_request("invalid card request\n");
        };
        let request_id = format!("card-{}", self.next_id());
        self.round_trip(
            &request_id.clone(),
            IpcFrame::TicketIssue {
                request_id,
                subject: subject.to_owned(),
                capabilities,
            },
        )
        .await
    }

    async fn live_publish(&self, body: Value) -> Response {
        let invalid = || bad_request("invalid live publish request\n");
        let (Some(path), Some(name)) = (nonempty(&body, "path"), nonempty(&body, "name")) else {
            return invalid();
        };
        let flag = |key, default| match present(&body, key) {
            None => Some(default),
            Some(value) => value.as_bool(),
        };
        let (Some(loop_playback), Some(relay), Some(video), Ok(quality)) = (
            flag("loop_playback", false),
            flag("relay", true),
            flag("video", false),
            optional_string(&body, "quality"),
        ) else {
            return invalid();
        };
        let request_id = format!("live-publish-{}", self.next_id());
        self.round_trip(
            &request_id.clone(),
            IpcFrame::LivePublish {
                request_id,
                path: path.to_owned(),
                loop_playback,
                name: name.to_owned(),
                relay,
                video,
                quality,
            },
        )
        .await
    }

    async fn live_stop(&self, body: Value) -> Response {
        let Some(id) = nonempty(&body, "id") else {
            return bad_request("invalid live stop request\n");
        };
        let request_id = format!("live-stop-{}", self.next_id());
        self.round_trip(
            &request_id.clone(),
            IpcFrame::LiveStop {
                request_id,
                id: id.to_owned(),
            },
        )
        .await
    }

    async fn status(&self, body: Value) -> Response {
        let (Some(in_reply_to), Some(event), Some(data)) = (
            string(&body, "in_reply_to"),
            string(&body, "event"),
            field(&body, "data"),
        ) else {
            return bad_request("invalid status\n");
        };
        let request_id = format!("status-{}", self.next_id());
        self.round_trip(
            &request_id.clone(),
            IpcFrame::StatusOut {
                request_id,
                in_reply_to: in_reply_to.to_owned(),
                event: event.to_owned(),
                data: data.clone(),
            },
        )
        .await
    }

    async fn input(&self, body: Value) -> Response {
        let (Some(request_id), Some(peer_id), Some(endpoint_id), Some(requests @ Value::Array(_)), Ok(conversation)) = (
            string(&body, "request_id"),
            string(&body, "peer_id"),
            string(&body, "endpoint_id"),
            field(&body, "requests"),
            optional_string(&body, "conversation"),
        ) else {
            return bad_request("invalid input request\n");
        };
        self.round_trip(
            request_id,
            IpcFrame::InputOut {
                request_id: request_id.to_owned(),
                peer_id: peer_id.to_owned(),
                endpoint_id: endpoint_id.to_owned(),
                conversation,
                requests: requests.clone(),
            },
        )
        .await
    }

    /// Durable publish: the agent's bytes go straight to the edge with the
    /// operator's tokens (the bridge is local and trusted; an agent has no
    /// daemon socket). The edge enforces the 2 MB / 24 h policy and the
    /// permanent ops pin, not this.
    async fn publish_file(&self, body: Value) -> Response {
        let base = env_text("IDFON_EDGE_URL").trim_end_matches('/').to_owned();
        let permanent = field(&body, "permanent") == Some(&Value::Bool(true));
        let token_name = if permanent {
            "IDFON_FILES_OPS_TOKEN"
        } else {
            "IDFON_FILES_TOKEN"
        };
        let token = env_text(token_name);
        if base.is_empty() {
            return bad_request("IDFON_EDGE_URL is not set on the bridge\n");
        }
        if token.is_empty() {
            return bad_request(format!("{token_name} is not set on the bridge\n"));
        }
        let Some(encoded) = nonempty(&body, "bytes_base64") else {
            return bad_request("invalid file data\n");
        };
        if permanent && present(&body, "expires_in").is_some() {
            return bad_request("permanent and expires_in are exclusive\n");
        }
        let name = nonempty(&body, "name");
        if name.is_some_and(|name| !valid_file_name(name)) {
            return bad_request("invalid name\n");
        }
        let bytes = decode_base64_like_node(encoded);
        if bytes.is_empty() {
            return bad_request("invalid file data\n");
        }
        let sha256 = hex(&Sha256::digest(&bytes));
        let dir = name.and_then(|name| name.rsplit_once('/')).map(|(dir, _)| dir);
        let content_path = match dir {
            Some(dir) => format!("/files/{dir}/sha256/{sha256}"),
            None => format!("/files/sha256/{sha256}"),
        };
        let auth = format!("Bearer {token}");
        let mut extras = Vec::new();
        if permanent {
            extras.push(("x-idfon-pin", "permanent".to_owned()));
        }
        if let Some(seconds) = present(&body, "expires_in").and_then(positive_integer) {
            extras.push(("x-idfon-expires-in", seconds.to_string()));
        }
        let put = |url: String| {
            let mut request = self
                .http
                .put(url)
                .header(header::AUTHORIZATION, &auth)
                .body(bytes.clone());
            for (name, value) in &extras {
                request = request.header(*name, value);
            }
            request.send()
        };
        let published: std::result::Result<Response, reqwest::Error> = async {
            let head = self
                .http
                .head(format!("{base}{content_path}"))
                .header(header::AUTHORIZATION, &auth)
                .send()
                .await?;
            let existed = head.status().is_success();
            let mut expires_at = None;
            if !existed {
                let response = put(format!("{base}{content_path}")).await?;
                if !response.status().is_success() {
                    return edge_error(response).await;
                }
                let created: Value = serde_json::from_slice(&response.bytes().await?).unwrap_or(Value::Null);
                expires_at = created.get("expires_at").filter(|value| !value.is_null()).cloned();
            }
            if let Some(name) = name {
                let response = put(format!("{base}/files/{name}")).await?;
                if !response.status().is_success() {
                    return edge_error(response).await;
                }
            }
            let cdn = env_text("IDFON_FILES_CDN_URL").trim_end_matches('/').to_owned();
            let mut result = json!({
                "url": format!("{base}{content_path}"),
                "sha256": sha256,
                "size": bytes.len(),
                "existed": existed,
            });
            if let Some(expires_at) = expires_at {
                result["expires_at"] = expires_at;
            }
            if !cdn.is_empty() {
                result["cdn_url"] = Value::from(format!("{cdn}{content_path}"));
            }
            if let Some(name) = name {
                result["name_url"] = Value::from(format!("{base}/files/{name}"));
            }
            Ok(json_response(StatusCode::OK, result.to_string()))
        }
        .await;
        published.unwrap_or_else(|error| text(StatusCode::BAD_GATEWAY, format!("publish failed: {error}\n")))
    }

    async fn blob_put(&self, body: Value) -> Response {
        let Some(bytes_base64) = nonempty(&body, "bytes_base64") else {
            return bad_request("invalid blob data\n");
        };
        let request_id = format!("blob-put-{}", self.next_id());
        self.round_trip(
            &request_id.clone(),
            IpcFrame::BlobPut {
                request_id,
                bytes_base64: bytes_base64.to_owned(),
            },
        )
        .await
    }

    async fn stream_append(&self, body: Value) -> Response {
        let invalid = || bad_request("invalid stream append\n");
        let (Some(turn_id), Some(step_index), Some(sequence), Some(text)) = (
            string(&body, "turn_id"),
            field(&body, "step_index").filter(|value| value.is_number()),
            field(&body, "sequence").filter(|value| value.is_number()),
            string(&body, "text"),
        ) else {
            return invalid();
        };
        let (Some(step_index), Some(sequence)) = (step_index.as_u64(), sequence.as_u64()) else {
            return invalid();
        };
        let request_id = format!("stream-append-{}", self.next_id());
        self.round_trip(
            &request_id.clone(),
            IpcFrame::StreamAppend {
                request_id,
                peer_id: string(&body, "peer_id").map(str::to_owned),
                reply_to: string(&body, "in_reply_to").map(str::to_owned),
                turn_id: turn_id.to_owned(),
                step_index,
                sequence,
                text: text.to_owned(),
            },
        )
        .await
    }

    async fn live_audio(&self, body: Value) -> Response {
        let (Some(peer_id), Some(pcm_base64)) = (string(&body, "peer_id"), string(&body, "pcm_base64")) else {
            return bad_request("invalid audio append\n");
        };
        let request_id = format!("audio-append-{}", self.next_id());
        self.round_trip(
            &request_id.clone(),
            IpcFrame::AudioAppend {
                request_id,
                peer_id: peer_id.to_owned(),
                call_id: string(&body, "call_id").map(str::to_owned),
                pcm_base64: pcm_base64.to_owned(),
            },
        )
        .await
    }

    /// The holder's startup push lists the client's on-device options; a live
    /// engine POSTs its real pipeline here so the info screen is the truth.
    async fn voice_info(&self, body: Value) -> Response {
        let options = field(&body, "options");
        if options.is_some_and(truthy) || field(&body, "engine").is_some_and(truthy) {
            {
                let mut info = locked(&self.voice_info);
                let mut merged = match info.take() {
                    Some(Value::Object(merged)) => merged,
                    _ => Map::new(),
                };
                if let Value::Object(update) = &body {
                    merged.extend(update.clone());
                }
                *info = Some(Value::Object(merged));
            }
            tracing::info!(
                target: "idfon.bridge",
                engine = %field(&body, "engine").map(|engine| engine.to_string()).unwrap_or_default(),
                "voice pipeline updated by engine"
            );
            // One hop to the truth: the holder's advertised `idfon.json` is
            // what the phone's Speech pickers read.
            if let Some(Value::Array(options)) = options {
                let to_holder = self.to_holder.clone();
                let frame = IpcFrame::VoiceOptionsUpdate {
                    options: options.clone(),
                };
                tokio::spawn(async move {
                    if to_holder.send(frame).await.is_err() {
                        tracing::warn!(target: "idfon.bridge", error = "holder stopped", "voice options forward failed");
                    }
                });
            }
        }
        let info = locked(&self.voice_info).clone().unwrap_or_else(|| json!({}));
        json_response(StatusCode::OK, info.to_string())
    }

    async fn records_drain(&self, body: Value) -> Response {
        let (Some(peer_id), Some(turn_id)) = (nonempty(&body, "peer_id"), string(&body, "turn_id")) else {
            return bad_request("invalid records drain request\n");
        };
        let request_id = format!("records-drain-{}", self.next_id());
        self.round_trip(
            &request_id.clone(),
            IpcFrame::RecordsDrain {
                request_id,
                peer_id: peer_id.to_owned(),
                turn_id: turn_id.to_owned(),
            },
        )
        .await
    }

    async fn blob(&self, body: Value) -> Response {
        let Some(ticket) = string(&body, "ticket") else {
            return bad_request("invalid blob request\n");
        };
        let request_id = format!("blob-{}", self.next_id());
        self.round_trip(
            &request_id.clone(),
            IpcFrame::BlobFetch {
                request_id,
                ticket: ticket.to_owned(),
            },
        )
        .await
    }

    async fn reply(&self, body: Value) -> Response {
        let (Some(in_reply_to), Some(text)) = (nonempty(&body, "in_reply_to"), string(&body, "text")) else {
            return bad_request("invalid reply\n");
        };
        // Boundary event: the agent produced a reply for a turn. Its absence
        // after a `forwarding to agent` is "the agent never finished".
        tracing::info!(
            target: "idfon.bridge",
            in_reply_to = %in_reply_to,
            chars = text.encode_utf16().count(),
            "agent replied"
        );
        let turn_id = locked(&self.turn_of).get(answered_turn(in_reply_to), Instant::now());
        let reply_text = with_speak_correlation(text, turn_id.as_deref());
        // A local turn (a voice engine wrapping this instance's agent) waits
        // on the reply itself: resolve it here, skipping the holder.
        if let Some(waiter) = self.replies.take(in_reply_to) {
            let _ = waiter.send(Ok(json!({ "text": reply_text })));
            return json_response(StatusCode::OK, "{}".into());
        }
        self.round_trip(
            in_reply_to,
            IpcFrame::ReplyOut {
                in_reply_to: in_reply_to.to_owned(),
                text: reply_text,
                idempotency_key: None,
            },
        )
        .await
    }
}

async fn handle(State(bridge): State<Arc<Bridge>>, request: Request) -> Response {
    // The raw request target, as Node's `request.url` (a query string means
    // no route).
    let url = request.uri().to_string();
    if request.method() == Method::GET && url == "/live/stream" {
        // Caller audio: same secret as every POST route (loopback is not auth).
        if !bridge.authorized(request.headers()) {
            return text(StatusCode::UNAUTHORIZED, "unauthorized\n");
        }
        return bridge.live_stream();
    }
    if request.method() != Method::POST || !POST_ROUTES.contains(&url.as_str()) {
        return if url == "/health" {
            text(StatusCode::OK, "ok\n")
        } else {
            text(StatusCode::NOT_FOUND, "not found\n")
        };
    }
    if !bridge.authorized(request.headers()) {
        return text(StatusCode::UNAUTHORIZED, "unauthorized\n");
    }
    let bytes = match read_body(request.into_body()).await {
        Ok(bytes) => bytes,
        Err(BodyError::TooLarge) => return text(StatusCode::PAYLOAD_TOO_LARGE, "request too large\n"),
        Err(BodyError::Read) => return bad_request("request body read failed\n"),
    };
    let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
        return bad_request("invalid JSON\n");
    };
    match url.as_str() {
        "/send" => bridge.send(body).await,
        "/card" => bridge.card(body).await,
        "/live/publish" => bridge.live_publish(body).await,
        "/live/stop" => bridge.live_stop(body).await,
        "/status" => bridge.status(body).await,
        "/input" => bridge.input(body).await,
        "/files/publish" => bridge.publish_file(body).await,
        "/blob/put" => bridge.blob_put(body).await,
        "/stream/append" => bridge.stream_append(body).await,
        "/live/audio" => bridge.live_audio(body).await,
        "/voice/info" => bridge.voice_info(body).await,
        "/records/drain" => bridge.records_drain(body).await,
        "/blob" => bridge.blob(body).await,
        _ => bridge.reply(body).await,
    }
}

enum BodyError {
    TooLarge,
    Read,
}

async fn read_body(body: Body) -> std::result::Result<Vec<u8>, BodyError> {
    let mut chunks = body.into_data_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|_| BodyError::Read)?;
        if bytes.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(BodyError::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn edge_error(response: reqwest::Response) -> std::result::Result<Response, reqwest::Error> {
    let status = StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let body = response.text().await?;
    Ok(json_response(status, json!({ "error": body.trim() }).to_string()))
}

fn text(status: StatusCode, body: impl Into<String>) -> Response {
    (status, body.into()).into_response()
}

fn bad_request(body: impl Into<String>) -> Response {
    text(StatusCode::BAD_REQUEST, body)
}

fn json_response(status: StatusCode, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

fn frame_json(frame: &IpcFrame) -> String {
    serde_json::to_string(frame).unwrap_or_else(|_| "{}".into())
}

fn frame_value(frame: &IpcFrame) -> Value {
    serde_json::to_value(frame).unwrap_or(Value::Null)
}

/// `body[key]` as JavaScript reads it: a field of a non-object is absent.
fn field<'a>(body: &'a Value, key: &str) -> Option<&'a Value> {
    body.as_object().and_then(|object| object.get(key))
}

/// `body[key] ?? default`: absent and null are both "not given".
fn present<'a>(body: &'a Value, key: &str) -> Option<&'a Value> {
    field(body, key).filter(|value| !value.is_null())
}

fn string<'a>(body: &'a Value, key: &str) -> Option<&'a str> {
    field(body, key).and_then(Value::as_str)
}

fn nonempty<'a>(body: &'a Value, key: &str) -> Option<&'a str> {
    string(body, key).filter(|value| !value.is_empty())
}

/// An optional string field; any other type is an error.
fn optional_string(body: &Value, key: &str) -> std::result::Result<Option<String>, ()> {
    match present(body, key) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(()),
    }
}

/// JavaScript truthiness.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0 && !number.is_nan()),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// A field of the voice info, for a log line.
fn field_text(info: Option<&Value>, key: &str) -> String {
    match info.and_then(|info| info.get(key)) {
        Some(Value::String(value)) => value.clone(),
        Some(value) if !value.is_null() => value.to_string(),
        _ => String::new(),
    }
}

fn env_text(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

/// The first `max` UTF-16 units, as JavaScript's `slice(0, max)` (never
/// splitting a character).
fn truncate(text: &str, max: usize) -> &str {
    let mut units = 0;
    for (at, character) in text.char_indices() {
        units += character.len_utf16();
        if units > max {
            return &text[..at];
        }
    }
    text
}

/// `Number(value) || 60000`, then `setTimeout`'s rule: a delay outside
/// 1..=2^31-1 ms runs after 1 ms.
fn reply_timeout(value: Option<&Value>) -> Duration {
    let ms = match value {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0),
        Some(Value::String(text)) => match text.trim() {
            "" => 0.0,
            text => text.parse::<f64>().unwrap_or(f64::NAN),
        },
        Some(Value::Bool(true)) => 1.0,
        _ => 0.0,
    };
    let ms = if ms == 0.0 || ms.is_nan() {
        DEFAULT_REPLY_TIMEOUT_MS
    } else {
        ms
    };
    let ms = if (1.0..=2_147_483_647.0).contains(&ms) { ms } else { 1.0 };
    Duration::from_millis(ms as u64)
}

/// `Number.isInteger(value) && value > 0`.
fn positive_integer(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|number| number.fract() == 0.0 && *number >= 1.0 && *number < 9.0e15)
                .map(|number| number as u64)
        })
        .filter(|number| *number > 0)
}

/// Each `/`-separated segment is non-empty, not `.`/`..`, and `[A-Za-z0-9._-]+`.
fn valid_file_name(name: &str) -> bool {
    name.split('/').all(|segment| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    })
}

/// Decodes base64 as Node's `Buffer.from(text, "base64")`: both alphabets,
/// other characters skipped, `=` ends the data, a dangling sextet dropped.
fn decode_base64_like_node(text: &str) -> Vec<u8> {
    let mut sextets = Vec::with_capacity(text.len());
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        sextets.push(value);
    }
    let mut bytes = Vec::with_capacity(sextets.len() * 3 / 4);
    for group in sextets.chunks(4) {
        let mut word = 0u32;
        for (index, sextet) in group.iter().enumerate() {
            word |= u32::from(*sextet) << (18 - 6 * index);
        }
        let produced = match group.len() {
            4 => 3,
            3 => 2,
            2 => 1,
            _ => 0,
        };
        bytes.extend_from_slice(&word.to_be_bytes()[1..1 + produced]);
    }
    bytes
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The message id of the turn a reply answers. The channel posts
/// `<member's message>|<turn's message>|<member>` (one key per recipient of a
/// room reply); the turn is the middle part, or the first when the channel
/// has no turn yet (`null`). A bare id is the turn itself.
fn answered_turn(in_reply_to: &str) -> &str {
    let mut parts = in_reply_to.splitn(3, '|');
    let member = parts.next().unwrap_or_default();
    match parts.next() {
        Some(turn) if !turn.is_empty() && turn != "null" => turn,
        _ => member,
    }
}

/// `^Turn: <id>` or `\nTurn: <id>` in a turn's context: the caller's turn id.
fn turn_id_of(context: &str) -> Option<&str> {
    line_value(context, "Turn: ", |character| !character.is_whitespace())
}

/// Where the wait for `peer_id`'s answer to `reply_to` is kept.
fn intro_key(peer_id: &str, reply_to: &str) -> String {
    format!("{peer_id} {reply_to}")
}

/// `reply_to=<id>` at the start of a line: the intro this turn answers.
fn reply_to_of(text: &str) -> Option<&str> {
    line_value(text, "reply_to=", |character| {
        character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
    })
}

/// The first `prefix` at the start of `text` or after a newline that is
/// followed by at least one `allowed` character, and those characters.
fn line_value<'a>(text: &'a str, prefix: &str, allowed: impl Fn(char) -> bool) -> Option<&'a str> {
    let starts = std::iter::once(0).chain(text.match_indices('\n').map(|(at, _)| at + 1));
    for start in starts {
        let Some(rest) = text[start..].strip_prefix(prefix) else {
            continue;
        };
        let end = rest
            .char_indices()
            .find(|(_, character)| !allowed(*character))
            .map_or(rest.len(), |(at, _)| at);
        if end > 0 {
            return Some(&rest[..end]);
        }
    }
    None
}

/// Sets `correlation_id` on every `IDFON-SPEAK/1` envelope in a reply that
/// lacks one. Envelope bodies are compact single-line JSON from the tool
/// emitters: the body runs from the `{` after the header line to the last
/// `}` on its line.
fn with_speak_correlation(text: &str, correlation_id: Option<&str>) -> String {
    const HEADER: &str = "IDFON-SPEAK/1\n";
    let Some(correlation_id) = correlation_id.filter(|id| !id.is_empty()) else {
        return text.to_owned();
    };
    let mut out = String::with_capacity(text.len() + correlation_id.len() + 20);
    let mut rest = text;
    while let Some(at) = rest.find(HEADER) {
        let body = &rest[at + HEADER.len()..];
        let line = &body[..body.find('\n').unwrap_or(body.len())];
        let json_end = line.starts_with('{').then(|| line.rfind('}')).flatten();
        let Some(json_end) = json_end else {
            out.push_str(&rest[..at + 1]);
            rest = &rest[at + 1..];
            continue;
        };
        let json = &line[..=json_end];
        out.push_str(&rest[..at]);
        match serde_json::from_str::<Value>(json) {
            Ok(Value::Object(mut envelope)) => {
                if envelope.get("correlation_id").is_none_or(Value::is_null) {
                    envelope.insert("correlation_id".into(), Value::from(correlation_id));
                }
                out.push_str(HEADER);
                out.push_str(&Value::Object(envelope).to_string());
            }
            _ => {
                out.push_str(HEADER);
                out.push_str(json);
            }
        }
        rest = &body[json_end + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU16;

    const SECRET: &str = "test-secret";

    /// Eve's channel routes: records each post, answers with a set status.
    struct FakeEve {
        url: String,
        status: Arc<AtomicU16>,
        posts: mpsc::UnboundedReceiver<(String, Value)>,
    }

    async fn fake_eve() -> FakeEve {
        let status = Arc::new(AtomicU16::new(202));
        let (tx, posts) = mpsc::unbounded_channel();
        let app = axum::Router::new().fallback({
            let status = Arc::clone(&status);
            move |request: Request| {
                let status = Arc::clone(&status);
                let tx = tx.clone();
                async move {
                    assert_eq!(request.headers()[SECRET_HEADER], SECRET);
                    let path = request.uri().path().to_owned();
                    let body = axum::body::to_bytes(request.into_body(), usize::MAX).await.unwrap();
                    let _ = tx.send((path, serde_json::from_slice(&body).unwrap()));
                    StatusCode::from_u16(status.load(Ordering::Relaxed)).unwrap()
                }
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        FakeEve { url, status, posts }
    }

    /// A bridge between test channels and a fake Eve; the test plays the holder.
    struct Harness {
        api: Api,
        eve: FakeEve,
        holder_in: mpsc::Receiver<IpcFrame>,
        holder_out: mpsc::Sender<IpcFrame>,
    }

    /// The bridge's HTTP side, as the agent calls it.
    #[derive(Clone)]
    struct Api {
        url: String,
        client: reqwest::Client,
    }

    async fn harness_with(eve: FakeEve, heartbeat: Duration) -> Harness {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (holder_out, from_holder) = mpsc::channel(64);
        let (to_holder, holder_in) = mpsc::channel(64);
        let config = BridgeConfig {
            eve_url: eve.url.clone(),
            secret: SECRET.into(),
            sse_heartbeat: heartbeat,
        };
        spawn(config, listener, from_holder, to_holder).unwrap();
        Harness {
            api: Api {
                url,
                client: reqwest::Client::new(),
            },
            eve,
            holder_in,
            holder_out,
        }
    }

    /// The JSON of a lone `IDFON-SPEAK/1` envelope, parsed: its key order is
    /// serde_json's, not part of the format.
    fn speak_envelope(text: &str) -> Value {
        let body = text.strip_prefix("IDFON-SPEAK/1\n").expect("a speak envelope");
        serde_json::from_str(body).unwrap()
    }

    async fn harness() -> Harness {
        harness_with(fake_eve().await, Duration::from_secs(25)).await
    }

    impl Api {
        fn post(&self, path: &str, body: impl Into<reqwest::Body>) -> reqwest::RequestBuilder {
            self.client
                .post(format!("{}{path}", self.url))
                .header(SECRET_HEADER, SECRET)
                .body(body)
        }

        async fn post_json(&self, path: &str, body: Value) -> (u16, String) {
            let response = self.post(path, body.to_string()).send().await.unwrap();
            (response.status().as_u16(), response.text().await.unwrap())
        }
    }

    impl Harness {
        async fn next_frame(&mut self) -> IpcFrame {
            tokio::time::timeout(Duration::from_secs(5), self.holder_in.recv())
                .await
                .expect("a frame for the holder")
                .unwrap()
        }

        async fn next_post(&mut self) -> (String, Value) {
            tokio::time::timeout(Duration::from_secs(5), self.eve.posts.recv())
                .await
                .expect("a post to Eve")
                .unwrap()
        }
    }

    #[tokio::test]
    async fn an_answer_given_while_eve_restarts_still_reaches_it() {
        let mut h = harness().await;
        h.eve.status.store(503, Ordering::Relaxed);
        let answer = IpcFrame::InputIn {
            message_id: "m1".into(),
            peer_id: "peer-a".into(),
            endpoint_id: "peer-a".into(),
            conversation: None,
            room: false,
            responses: serde_json::json!([{"requestId": "r1", "optionId": "approve"}]),
            capabilities: None,
            trace: None,
        };
        h.holder_out.send(answer).await.unwrap();
        let first = h.next_post().await;
        h.eve.status.store(202, Ordering::Relaxed);
        assert_eq!(h.next_post().await, first);
        // Taken: not sent again.
        tokio::time::sleep(ANSWER_PAUSES[1] + Duration::from_millis(500)).await;
        assert!(h.eve.posts.try_recv().is_err());
    }

    fn turn(message_id: &str, text: &str, context: Option<&str>) -> IpcFrame {
        IpcFrame::TurnIn {
            message_id: message_id.into(),
            peer_id: "peer-a".into(),
            endpoint_id: "peer-a".into(),
            idempotency_key: "key".into(),
            conversation: None,
            room: false,
            text: text.into(),
            blob_ticket: None,
            size_bytes: None,
            a2a_depth: None,
            capabilities: None,
            source: None,
            trace: None,
            context: context.map(str::to_owned),
            received_at_ms: None,
        }
    }

    #[tokio::test]
    async fn routes_need_the_secret_except_health() {
        let h = harness().await;
        let api = h.api.clone();
        let health = api.client.get(format!("{}/health", api.url)).send().await.unwrap();
        assert_eq!(health.status().as_u16(), 200);
        assert_eq!(health.text().await.unwrap(), "ok\n");
        for (secret, expected) in [
            (None, 401),
            (Some("wrong"), 401),
            (Some("test-secret, test-secret"), 401),
        ] {
            let mut request = api.client.post(format!("{}/reply", api.url)).body("{}");
            if let Some(secret) = secret {
                request = request.header(SECRET_HEADER, secret);
            }
            let response = request.send().await.unwrap();
            assert_eq!(response.status().as_u16(), expected, "secret {secret:?}");
            assert_eq!(response.text().await.unwrap(), "unauthorized\n");
        }
        let stream = api.client.get(format!("{}/live/stream", api.url)).send().await.unwrap();
        assert_eq!(stream.status().as_u16(), 401);
        let unknown = api.post("/nope", "{}").send().await.unwrap();
        assert_eq!(unknown.status().as_u16(), 404);
        let wrong_method = api
            .client
            .get(format!("{}/reply", api.url))
            .header(SECRET_HEADER, SECRET)
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_method.status().as_u16(), 404);
    }

    #[tokio::test]
    async fn bodies_over_8_mb_are_refused() {
        let h = harness().await;
        let api = h.api.clone();
        let response = api
            .post("/blob/put", vec![b' '; MAX_BODY_BYTES + 1])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 413);
        assert_eq!(response.text().await.unwrap(), "request too large\n");
    }

    #[tokio::test]
    async fn bad_bodies_are_400() {
        let h = harness().await;
        let api = h.api.clone();
        let (status, text) = api
            .post("/reply", "not json")
            .send()
            .await
            .map(|r| (r.status().as_u16(), r))
            .unwrap();
        assert_eq!(status, 400);
        assert_eq!(text.text().await.unwrap(), "invalid JSON\n");
        let cases = [
            ("/reply", json!({ "text": "hi" }), "invalid reply\n"),
            ("/reply", json!({ "in_reply_to": 7, "text": "hi" }), "invalid reply\n"),
            (
                "/send",
                json!({ "peer_id": "p", "endpoint_id": "e", "text": "" }),
                "invalid peer send\n",
            ),
            (
                "/send",
                json!({ "peer_id": "p", "endpoint_id": "e", "text": "t", "capability_ticket": [1] }),
                "invalid peer send\n",
            ),
            (
                "/send",
                json!({ "peer_id": "p", "endpoint_id": "e", "text": "t", "a2a_depth": 300 }),
                "invalid peer send\n",
            ),
            (
                "/send",
                json!({ "peer_id": "p", "endpoint_id": "e", "text": "t", "await_reply": true }),
                "reply_to is required with await_reply\n",
            ),
            ("/card", json!({ "subject": "" }), "invalid card request\n"),
            (
                "/card",
                json!({ "subject": "s", "capabilities": [1] }),
                "invalid card request\n",
            ),
            (
                "/live/publish",
                json!({ "path": "a.wav" }),
                "invalid live publish request\n",
            ),
            (
                "/live/publish",
                json!({ "path": "a.wav", "name": "n", "video": "yes" }),
                "invalid live publish request\n",
            ),
            ("/live/stop", json!({}), "invalid live stop request\n"),
            (
                "/status",
                json!({ "in_reply_to": "m", "event": "e" }),
                "invalid status\n",
            ),
            (
                "/input",
                json!({ "request_id": "r", "peer_id": "p", "endpoint_id": "e", "requests": {} }),
                "invalid input request\n",
            ),
            ("/blob/put", json!({ "bytes_base64": "" }), "invalid blob data\n"),
            (
                "/stream/append",
                json!({ "turn_id": "t", "step_index": 1, "sequence": -1, "text": "x" }),
                "invalid stream append\n",
            ),
            ("/live/audio", json!({ "peer_id": "p" }), "invalid audio append\n"),
            (
                "/records/drain",
                json!({ "peer_id": "", "turn_id": "t" }),
                "invalid records drain request\n",
            ),
            ("/blob", json!({ "ticket": 5 }), "invalid blob request\n"),
            ("/reply", json!(null), "invalid reply\n"),
        ];
        for (path, body, expected) in cases {
            assert_eq!(
                api.post_json(path, body.clone()).await,
                (400, expected.to_owned()),
                "{path} {body}"
            );
        }
    }

    #[test]
    fn turn_status_maps_eve_answers_to_journal_outcomes() {
        assert_eq!(turn_status(200), "accepted");
        assert_eq!(turn_status(202), "accepted");
        assert_eq!(turn_status(400), "rejected");
        assert_eq!(turn_status(413), "rejected");
        assert_eq!(turn_status(422), "rejected");
        assert_eq!(turn_status(401), "failed");
        assert_eq!(turn_status(404), "failed");
        assert_eq!(turn_status(500), "failed");
        assert_eq!(turn_status(503), "failed");
    }

    #[tokio::test]
    async fn turns_go_to_eve_and_their_outcome_back_to_the_journal() {
        let mut h = harness().await;
        for (status, expected) in [(202, "accepted"), (422, "rejected"), (500, "failed")] {
            h.eve.status.store(status, Ordering::Relaxed);
            let id = format!("peer-a:m{status}");
            h.holder_out.send(turn(&id, "hello", None)).await.unwrap();
            let (path, body) = h.next_post().await;
            assert_eq!(path, "/idfon/turn");
            assert_eq!(body["type"], "turn.in");
            assert_eq!(body["message_id"], id.as_str());
            assert_eq!(body["text"], "hello");
            match h.next_frame().await {
                IpcFrame::TurnAck { message_id, status } => {
                    assert_eq!(message_id, id);
                    assert_eq!(
                        status,
                        expected,
                        "Eve answered {}",
                        h.eve.status.load(Ordering::Relaxed)
                    );
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        // Input and status events go to their own routes and are not acked.
        h.eve.status.store(202, Ordering::Relaxed);
        h.holder_out
            .send(IpcFrame::StatusIn {
                message_id: "s1".into(),
                peer_id: "peer-a".into(),
                endpoint_id: "peer-a".into(),
                conversation: None,
                event: "typing".into(),
                data: json!({}),
                trace: None,
            })
            .await
            .unwrap();
        assert_eq!(h.next_post().await.0, "/idfon/status");
        assert!(tokio::time::timeout(Duration::from_millis(200), h.holder_in.recv())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn eve_down_is_a_failed_delivery() {
        // A port nothing listens on: bind one, then drop it.
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
        let mut eve = fake_eve().await;
        eve.url = format!("http://{closed}");
        let mut h = harness_with(eve, Duration::from_secs(25)).await;
        h.holder_out.send(turn("peer-a:m1", "hello", None)).await.unwrap();
        match h.next_frame().await {
            IpcFrame::TurnAck { message_id, status } => {
                assert_eq!(message_id, "peer-a:m1");
                assert_eq!(status, "failed");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn replies_carry_the_turn_id_as_speak_correlation() {
        let mut h = harness().await;
        let api = h.api.clone();
        h.holder_out
            .send(turn("peer-a:m1", "hi", Some("Client STT=Apple\nTurn: t-42")))
            .await
            .unwrap();
        h.next_post().await;
        let IpcFrame::TurnAck { .. } = h.next_frame().await else {
            panic!("expected turn.ack")
        };
        // The channel's key: member's message | turn's message | member.
        let reply = api.post_json(
            "/reply",
            json!({ "in_reply_to": "peer-a:m1|peer-a:m1|peer-a", "text": "IDFON-SPEAK/1\n{\"text\":\"hello\"}" }),
        );
        // `/reply` waits for the holder's reply.ack; play the holder meanwhile.
        let holder = async {
            let frame = h.holder_in.recv().await.unwrap();
            let IpcFrame::ReplyOut { in_reply_to, text, .. } = frame else {
                panic!("expected reply.out, got {frame:?}")
            };
            assert_eq!(in_reply_to, "peer-a:m1|peer-a:m1|peer-a");
            assert_eq!(
                speak_envelope(&text),
                json!({ "text": "hello", "correlation_id": "t-42" })
            );
            h.holder_out
                .send(IpcFrame::ReplyAck {
                    in_reply_to,
                    message_id: "r1".into(),
                    status: "accepted".into(),
                })
                .await
                .unwrap();
        };
        let ((status, body), ()) = tokio::join!(reply, holder);
        assert_eq!(status, 200);
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["type"], "reply.ack");

        // A second part of the same reply (a bare id) is correlated too.
        let reply = api.post_json(
            "/reply",
            json!({ "in_reply_to": "peer-a:m1", "text": "Sure.\nIDFON-SPEAK/1\n{\"text\":\"hello\"}\nIDFON-SPEAK/1\n{\"text\":\"again\",\"correlation_id\":\"kept\"}" }),
        );
        let holder = async {
            let IpcFrame::ReplyOut { in_reply_to, text, .. } = h.holder_in.recv().await.unwrap() else {
                panic!()
            };
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(lines[..2], ["Sure.", "IDFON-SPEAK/1"]);
            assert_eq!(lines[3], "IDFON-SPEAK/1");
            let speak = |line: &str| serde_json::from_str::<Value>(line).unwrap();
            assert_eq!(speak(lines[2]), json!({ "text": "hello", "correlation_id": "t-42" }));
            assert_eq!(speak(lines[4]), json!({ "text": "again", "correlation_id": "kept" }));
            h.holder_out
                .send(IpcFrame::ReplyAck {
                    in_reply_to,
                    message_id: "r2".into(),
                    status: "accepted".into(),
                })
                .await
                .unwrap();
        };
        let ((status, _), ()) = tokio::join!(reply, holder);
        assert_eq!(status, 200);
    }

    #[tokio::test]
    async fn an_intro_reply_is_consumed_and_acked_not_forwarded() {
        let mut h = harness().await;
        let api = h.api.clone();
        let send = api.post_json(
            "/send",
            json!({ "peer_id": "agent-b", "endpoint_id": "agent-b", "text": "card please\nreply_to=intro-1",
                    "capability_ticket": { "t": 1 }, "await_reply": true, "reply_to": "intro-1" }),
        );
        let holder = async {
            let frame = h.holder_in.recv().await.unwrap();
            let IpcFrame::PeerSendOut {
                request_id,
                capability_ticket,
                a2a_depth,
                ..
            } = frame
            else {
                panic!("expected peer.send, got {frame:?}")
            };
            assert_eq!(capability_ticket, json!({ "t": 1 }));
            assert_eq!(a2a_depth, 0);
            h.holder_out
                .send(IpcFrame::PeerSendAck {
                    request_id,
                    message_id: "m9".into(),
                    status: "accepted".into(),
                })
                .await
                .unwrap();
            // Somebody else's turn with the same id is an ordinary message.
            h.holder_out
                .send(turn("peer-a:m1", "my card instead\nreply_to=intro-1", None))
                .await
                .unwrap();
            let mut answer = turn("agent-b:m2", "here it is\nreply_to=intro-1", None);
            if let IpcFrame::TurnIn { peer_id, .. } = &mut answer {
                *peer_id = "agent-b".into();
            }
            h.holder_out.send(answer).await.unwrap();
            loop {
                let frame = h.holder_in.recv().await.unwrap();
                if matches!(&frame, IpcFrame::TurnAck { message_id, .. } if message_id == "peer-a:m1") {
                    continue;
                }
                match frame {
                    IpcFrame::TurnAck { message_id, status } => {
                        assert_eq!(message_id, "agent-b:m2");
                        assert_eq!(status, "accepted");
                        break;
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
        };
        let ((status, body), ()) = tokio::join!(send, holder);
        assert_eq!(status, 200, "{body}");
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["type"], "peer.ack");
        assert_eq!(body["message_id"], "m9");
        assert_eq!(body["reply"]["text"], "here it is\nreply_to=intro-1");
        let forwarded = h.eve.posts.recv().await.unwrap();
        assert!(format!("{forwarded:?}").contains("my card instead"));
        assert!(h.eve.posts.try_recv().is_err(), "the intro reply reached Eve");
    }

    #[tokio::test]
    async fn a_local_send_resolves_on_the_agents_reply() {
        let mut h = harness().await;
        let api = h.api.clone();
        let send = api.post_json(
            "/send",
            json!({ "peer_id": "self", "endpoint_id": "self", "text": "what time is it", "local": true,
                    "await_reply": true, "reply_to": "x", "context": "Turn: t-7", "trace": "00-t" }),
        );
        let agent = async {
            let (path, turn) = h.next_post().await;
            assert_eq!(path, "/idfon/turn");
            let local_id = turn["message_id"].as_str().unwrap().to_owned();
            assert!(local_id.starts_with("local-"));
            assert_eq!(turn["idempotency_key"], local_id.as_str());
            assert_eq!(turn["trace"], "00-t");
            let key = format!("{local_id}|{local_id}|self");
            api.post_json(
                "/reply",
                json!({ "in_reply_to": key, "text": "IDFON-SPEAK/1\n{\"text\":\"noon\"}" }),
            )
            .await
        };
        let ((status, body), (reply_status, reply_body)) = tokio::join!(send, agent);
        assert_eq!((reply_status, reply_body.as_str()), (200, "{}"));
        assert_eq!(status, 200);
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(
            speak_envelope(body["reply"]["text"].as_str().unwrap()),
            json!({ "text": "noon", "correlation_id": "t-7" })
        );
        // Nothing went through the holder.
        assert!(h.holder_in.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_local_send_times_out_with_504() {
        let mut h = harness().await;
        let api = h.api.clone();
        let (status, body) = api
            .post_json(
                "/send",
                json!({ "peer_id": "self", "endpoint_id": "self", "text": "hi", "local": true,
                        "await_reply": true, "reply_to": "x", "reply_timeout_ms": 50 }),
            )
            .await;
        assert_eq!(status, 504);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["error"],
            "Error: timed out waiting for reply"
        );
        h.next_post().await;
    }

    #[tokio::test]
    async fn a_holder_error_fails_only_the_request_it_names() {
        let mut h = harness().await;
        let api = h.api.clone();
        let card = api.post_json(
            "/card",
            json!({ "subject": "peer-b", "capabilities": ["agent.receive"] }),
        );
        let blob = api.post_json("/blob", json!({ "ticket": "blob-1" }));
        let holder = async {
            let (mut card_id, mut blob_id) = (None, None);
            for _ in 0..2 {
                match h.holder_in.recv().await.unwrap() {
                    IpcFrame::TicketIssue {
                        request_id,
                        subject,
                        capabilities,
                    } => {
                        assert_eq!(subject, "peer-b");
                        assert_eq!(capabilities, ["agent.receive"]);
                        card_id = Some(request_id);
                    }
                    IpcFrame::BlobFetch { request_id, .. } => blob_id = Some(request_id),
                    other => panic!("{other:?}"),
                }
            }
            // A stranger's refused message names no request: it fails none.
            for (code, request_id) in [("unauthorized", None), ("ipc_request_failed", card_id)] {
                h.holder_out
                    .send(IpcFrame::Error {
                        code: code.into(),
                        message: "boom".into(),
                        request_id,
                    })
                    .await
                    .unwrap();
            }
            h.holder_out
                .send(IpcFrame::BlobResult {
                    request_id: blob_id.unwrap(),
                    bytes_base64: "aGk=".into(),
                    size_bytes: 2,
                })
                .await
                .unwrap();
        };
        let ((status, body), (blob_status, _), ()) = tokio::join!(card, blob, holder);
        assert_eq!((status, body.as_str()), (502, "Error: ipc_request_failed: boom\n"));
        assert_eq!(blob_status, 200);
    }

    #[tokio::test]
    async fn stream_and_audio_posts_carry_their_turn_and_call() {
        let mut h = harness().await;
        let api = h.api.clone();
        let post = tokio::spawn(async move {
            api.post_json(
                "/stream/append",
                json!({ "peer_id": "peer-a", "in_reply_to": "peer-a:m1", "turn_id": "t1",
                        "step_index": 0, "sequence": 1, "text": "Hel" }),
            )
            .await
        });
        let IpcFrame::StreamAppend {
            request_id,
            peer_id,
            reply_to,
            text,
            ..
        } = h.next_frame().await
        else {
            panic!("expected stream.append")
        };
        assert_eq!(
            (peer_id.as_deref(), reply_to.as_deref(), text.as_str()),
            (Some("peer-a"), Some("peer-a:m1"), "Hel")
        );
        h.holder_out
            .send(IpcFrame::StreamAppendResult {
                request_id,
                accepted: true,
            })
            .await
            .unwrap();
        assert_eq!(post.await.unwrap().0, 200);

        let api = h.api.clone();
        let post = tokio::spawn(async move {
            api.post_json(
                "/live/audio",
                json!({ "peer_id": "peer-a", "call_id": "call-1", "pcm_base64": "AAAA" }),
            )
            .await
        });
        let IpcFrame::AudioAppend {
            request_id, call_id, ..
        } = h.next_frame().await
        else {
            panic!("expected audio.append")
        };
        assert_eq!(call_id.as_deref(), Some("call-1"));
        h.holder_out
            .send(IpcFrame::AudioAppendResult {
                request_id,
                accepted: true,
            })
            .await
            .unwrap();
        assert_eq!(post.await.unwrap().0, 200);
    }

    #[tokio::test]
    async fn the_live_stream_sends_keepalives_and_caller_audio() {
        let h = harness_with(fake_eve().await, Duration::from_millis(100)).await;
        let api = h.api.clone();
        let mut response = api
            .client
            .get(format!("{}/live/stream", api.url))
            .header(SECRET_HEADER, SECRET)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "text/event-stream");
        let mut text = String::new();
        let read = async {
            while !text.contains(": keepalive\n\n") {
                text.push_str(&String::from_utf8_lossy(&response.chunk().await.unwrap().unwrap()));
            }
            h.holder_out
                .send(IpcFrame::AudioFrameOut {
                    peer_id: "peer-a".into(),
                    endpoint_id: String::new(),
                    call_id: "call-1".into(),
                    pcm_base64: "AAAA".into(),
                })
                .await
                .unwrap();
            h.holder_out
                .send(IpcFrame::LiveCallEnd {
                    peer_id: "peer-a".into(),
                    call_id: "call-1".into(),
                })
                .await
                .unwrap();
            while !text.contains("live.call.end") {
                text.push_str(&String::from_utf8_lossy(&response.chunk().await.unwrap().unwrap()));
            }
        };
        tokio::time::timeout(Duration::from_secs(3), read)
            .await
            .expect("keepalive and audio within 3 s");
        assert!(text.starts_with(": connected\n\n"), "{text}");
        let frames: Vec<Value> = text
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        // The call's frames carry its id, and its end follows them (a
        // keepalive is a comment line, never a data event).
        assert_eq!(
            frames,
            [
                json!({ "type": "audio.frame", "peer_id": "peer-a", "call_id": "call-1", "pcm_base64": "AAAA" }),
                json!({ "type": "live.call.end", "peer_id": "peer-a", "call_id": "call-1" }),
            ]
        );
    }

    #[tokio::test]
    async fn voice_info_merges_the_engine_and_forwards_its_options() {
        let mut h = harness().await;
        let api = h.api.clone();
        h.holder_out
            .send(IpcFrame::VoiceInfo {
                info: json!({ "mode": "server-cascade", "backend": "relay" }),
            })
            .await
            .unwrap();
        // The dispatcher caches it before the next request lands.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (status, body) = api.post_json("/voice/info", json!({})).await;
        assert_eq!(status, 200);
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["mode"], "server-cascade");
        let options = json!([{ "id": "stt", "label": "Deepgram" }]);
        let (_, body) = api
            .post_json("/voice/info", json!({ "options": options, "engine": "relay" }))
            .await;
        let info: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(info["mode"], "server-cascade");
        assert_eq!(info["engine"], "relay");
        match h.next_frame().await {
            IpcFrame::VoiceOptionsUpdate { options: forwarded } => assert_eq!(Value::Array(forwarded), options),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn the_secret_is_required_and_never_defaulted() {
        assert!(BridgeConfig::new("http://127.0.0.1:1", None, None).is_err());
        assert!(BridgeConfig::new("http://127.0.0.1:1", Some(String::new()), None).is_err());
        assert!(BridgeConfig::new("not a url", Some("s".into()), None).is_err());
        let config = BridgeConfig::new("http://127.0.0.1:1/", Some("s".into()), None).unwrap();
        assert_eq!(config.eve_url, "http://127.0.0.1:1");
        assert_eq!(config.sse_heartbeat, Duration::from_secs(25));
        assert_eq!(sse_heartbeat(Some("200")), Duration::from_millis(200));
        assert_eq!(sse_heartbeat(Some("0")), Duration::from_secs(25));
        assert_eq!(sse_heartbeat(Some("soon")), Duration::from_secs(25));
    }

    #[test]
    fn line_values_match_the_old_regexes() {
        assert_eq!(turn_id_of("Turn: t-1"), Some("t-1"));
        assert_eq!(turn_id_of("a\nTurn: t-2 rest"), Some("t-2"));
        assert_eq!(turn_id_of("xTurn: t-3"), None);
        assert_eq!(turn_id_of("Turn: \nTurn: t-4"), Some("t-4"));
        assert_eq!(reply_to_of("hi\nreply_to=intro.1-x_y|z"), Some("intro.1-x_y"));
        assert_eq!(reply_to_of("reply_to= nope"), None);
        assert_eq!(reply_to_of("say reply_to=x"), None);
    }

    #[test]
    fn turn_ids_age_out_one_by_one_and_the_oldest_goes_first_when_full() {
        let start = Instant::now();
        let mut ids = TurnIds::default();
        ids.insert("m-old", "t-old", start);
        ids.insert("m-new", "t-new", start + TURN_ID_TTL / 2);
        assert_eq!(ids.get("m-old", start + TURN_ID_TTL / 2).as_deref(), Some("t-old"));
        // Past its own window an id stops answering; the younger one still does.
        let later = start + TURN_ID_TTL + Duration::from_secs(1);
        assert_eq!(ids.get("m-old", later), None);
        assert_eq!(ids.get("m-new", later).as_deref(), Some("t-new"));
        // The next insert drops it from the map (not the whole map).
        ids.insert("m-next", "t-next", later);
        assert!(!ids.map.contains_key("m-old"));
        assert_eq!(ids.map.len(), 2);
        // Full: the oldest entry goes, the rest stay.
        let mut full = TurnIds::default();
        for n in 0..MAX_TURN_IDS {
            full.insert(&format!("m{n}"), "t", start + Duration::from_millis(n as u64));
        }
        full.insert("one-more", "t", start + Duration::from_secs(60));
        assert_eq!(full.map.len(), MAX_TURN_IDS);
        assert!(!full.map.contains_key("m0"));
        assert!(full.map.contains_key("m1") && full.map.contains_key("one-more"));
    }

    #[test]
    fn a_reply_answers_the_middle_turn_of_the_channel_key() {
        assert_eq!(answered_turn("m-2|m-1|peer"), "m-1");
        assert_eq!(answered_turn("m-2|null|peer"), "m-2");
        assert_eq!(answered_turn("m-2||peer"), "m-2");
        assert_eq!(answered_turn("m-1"), "m-1");
        assert_eq!(answered_turn("m-1|m-1|peer|with|bars"), "m-1");
    }

    #[test]
    fn speak_correlation_leaves_other_text_alone() {
        assert_eq!(with_speak_correlation("plain", Some("t")), "plain");
        assert_eq!(
            with_speak_correlation("IDFON-SPEAK/1\n{\"text\":\"a\"}", None),
            "IDFON-SPEAK/1\n{\"text\":\"a\"}"
        );
        // Not JSON: kept as it was.
        assert_eq!(
            with_speak_correlation("IDFON-SPEAK/1\n{oops}", Some("t")),
            "IDFON-SPEAK/1\n{oops}"
        );
        // No body on the line: kept.
        assert_eq!(
            with_speak_correlation("IDFON-SPEAK/1\nhello", Some("t")),
            "IDFON-SPEAK/1\nhello"
        );
        // A null correlation id is replaced, trailing text kept.
        assert_eq!(
            with_speak_correlation("IDFON-SPEAK/1\n{\"correlation_id\":null} tail\nnext", Some("t")),
            "IDFON-SPEAK/1\n{\"correlation_id\":\"t\"} tail\nnext"
        );
    }

    #[test]
    fn helpers_follow_the_javascript_they_replace() {
        assert_eq!(decode_base64_like_node("aGVsbG8="), b"hello");
        assert_eq!(decode_base64_like_node("aGVs bG8\n"), b"hello");
        assert_eq!(decode_base64_like_node("_-8"), [0xff, 0xef]);
        assert_eq!(decode_base64_like_node("a"), b"");
        assert_eq!(hex(&Sha256::digest(b"abc"))[..8], *"ba7816bf");
        assert!(valid_file_name("docs/a-b_c.txt"));
        assert!(!valid_file_name("docs//a"));
        assert!(!valid_file_name("../a"));
        assert!(!valid_file_name("a b"));
        assert_eq!(reply_timeout(None), Duration::from_secs(60));
        assert_eq!(reply_timeout(Some(&json!(5000))), Duration::from_secs(5));
        assert_eq!(reply_timeout(Some(&json!("250"))), Duration::from_millis(250));
        assert_eq!(reply_timeout(Some(&json!(-5))), Duration::from_millis(1));
        assert_eq!(positive_integer(&json!(30)), Some(30));
        assert_eq!(positive_integer(&json!(30.0)), Some(30));
        assert_eq!(positive_integer(&json!(1.5)), None);
        assert_eq!(positive_integer(&json!(0)), None);
        assert_eq!(truncate("héllo", 2), "hé");
        assert_eq!(truncate("a😀b", 2), "a");
        assert!(truthy(&json!([])));
        assert!(!truthy(&json!("")));
    }
}

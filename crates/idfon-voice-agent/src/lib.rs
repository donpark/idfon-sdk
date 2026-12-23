//! Voice-agent kit: one config-driven runner, pluggable voice backends.
//!
//! A **voice agent** is an idfon peer that gives a text-first agent a voice
//! (see `docs/voice-agent.md`). This crate owns the parts every voice agent
//! shares — the holder handler, the live-media session, and the turn bridge —
//! and delegates the audio↔text work to a [`VoiceBackend`]. Adding a voice
//! agent is a config (+ an Eve agent dir); adding an engine is one backend.
//!
//! Backends: [`cascade`] (STT → agent → TTS). GPT-Live (full-duplex) and local
//! engines plug in the same way.

use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
};

use anyhow::{anyhow, Context, Result};
use eve_idfon::{
    live::{LiveCallContext, LiveCallFuture, LiveCallHandler, AUDIO_PUBLISH},
    records, IpcFrame, ReplyTarget, Targets,
};
use idfon_core::transport::{IrohTransport, MessageTransport};
use idfon_core::IdentityKey;
use idfon_live_media::{
    control_return_addr, control_ticket, parse_audio_profile, rand_suffix, send_control, subscribe_caller,
    AudioProfile, AudioQueue, CallSession,
};
use idfon_protocol::live_control::{LiveAction, LiveControl};
use idfon_protocol::{CallSpeaker, CallTranscript, MessageContent, VoiceHalf};
use iroh::{EndpointAddr, EndpointId};
use serde_json::Value;
use tokio::sync::mpsc;

pub mod cascade;
#[cfg(feature = "gpt-live")]
pub mod gpt_live;
pub mod metrics;
pub mod relay;
pub mod stream;
pub use cascade::CascadeFactory;
#[cfg(feature = "gpt-live")]
pub use gpt_live::GptLiveFactory;
pub use relay::RelayFactory;
pub use stream::StreamFactory;

/// The async result of running one backend for one call.
pub type BackendFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

/// The async result of [`VoiceBackend::prepare`]: the backend's part of the
/// return leg's start control (`idfon_live_media::return_start` adds the leg).
pub type PrepareFuture<'a> = Pin<Box<dyn Future<Output = LiveControl> + Send + 'a>>;

/// One voice engine behind the voice-agent seam.
///
/// A backend owns one call's audio loop; it may be duplex (a model session) or
/// cascade (STT + agent turn + TTS). The shared media session and turn bridge
/// are handed to it in [`VoiceMedia`].
pub trait VoiceBackend: Send {
    fn name(&self) -> &str;
    /// Resolve what the holder's answer reports before it is sent: fields of
    /// the return leg's start control (the stream backend's on-demand
    /// `position`/`duration`). Most backends add none.
    fn prepare(&mut self) -> PrepareFuture<'_> {
        Box::pin(std::future::ready(LiveControl::default()))
    }
    fn run(&mut self, media: VoiceMedia) -> BackendFuture<'_>;
}

/// Creates a backend for one call from the voice agent's config.
pub trait VoiceBackendFactory: Send + Sync {
    /// Config key that selects this backend (`engine.kind` / `backend`).
    fn kind(&self) -> &str;
    fn create(&self, params: &Value) -> Result<Box<dyn VoiceBackend>>;
}

/// Everything a backend needs for one call.
pub struct VoiceMedia {
    /// Caller audio as paced 20 ms, 24 kHz mono frames.
    pub caller: mpsc::Receiver<Vec<i16>>,
    /// Caller transcripts injected by the app when it runs STT on-device
    /// (`voice_route.stt = client`); the backend skips its own STT then.
    pub caller_text: mpsc::UnboundedReceiver<String>,
    /// Agent-output deltas (F11) routed from the holder, for incremental TTS.
    pub deltas: mpsc::UnboundedReceiver<eve_idfon::deltas::Delta>,
    /// Return-leg audio the backend renders for the caller.
    pub audio: AudioQueue,
    pub stop: Arc<AtomicBool>,
    pub profile: AudioProfile,
    pub bridge: TurnBridge,
    /// Platform primitives a duplex backend needs to sign/send its own call
    /// envelopes (transcripts) and to inject delegated turns directly.
    pub platform: CallPlatform,
}

/// Platform services shared with the holder, for backends that don't route
/// everything through [`TurnBridge`] (e.g. a full-duplex model that emits its
/// own `IDFON-CALL/1` transcript snapshots and delegation turns).
pub struct CallPlatform {
    pub transport: Arc<IrohTransport>,
    pub key: IdentityKey,
    pub holder_endpoint_id: String,
    pub caller_addr: EndpointAddr,
    pub caller_peer_id: String,
    pub targets: Targets,
    pub out_tx: mpsc::Sender<IpcFrame>,
}

/// Sign and send one `IDFON-CALL/1` transcript envelope to the caller so the
/// chat view renders the spoken bubble (parity with `gpt_live`). Best-effort:
/// a send failure must not disturb audio.
pub async fn send_call_transcript(
    platform: &CallPlatform,
    call_id: &str,
    role: CallSpeaker,
    turn_id: &str,
    text: &str,
    r#final: bool,
) {
    let transcript = CallTranscript {
        call_id: call_id.to_string(),
        turn_id: turn_id.to_string(),
        role,
        text: text.to_string(),
        r#final,
        played_s: None,
        kind: None,
    };
    let Ok(text) = idfon_protocol::encode_call_transcript(&transcript) else {
        return;
    };
    let message_id = format!("eve_call_transcript_{}_{}", turn_id, rand_suffix());
    let envelope = match idfon_core::sign_message(
        &platform.key,
        platform.holder_endpoint_id.clone(),
        message_id.clone(),
        MessageContent::Text { text },
        format!("{message_id}-{}", u8::from(r#final)),
        None,
    ) {
        Ok(envelope) => envelope,
        Err(error) => {
            tracing::warn!(target: "idfon.voice", error = %error, "call transcript sign failed");
            return;
        }
    };
    if let Err(error) = platform.transport.send(&platform.caller_addr, &envelope).await {
        tracing::warn!(target: "idfon.voice", error = %error, "call transcript send failed");
    }
}

/// The shared text hop: inject a caller transcript as a normal agent turn and
/// receive the agent's reply text for the backend to speak.
pub struct TurnBridge {
    peer_id: String,
    endpoint_id: String,
    source: String,
    /// Per-turn context attached to every injected transcript: the holder's
    /// resolved pipeline for this call plus anything the caller pushed on the
    /// invite. Untrusted data, never instructions.
    context: Option<String>,
    targets: Targets,
    out_tx: mpsc::Sender<IpcFrame>,
    reply_tx: mpsc::UnboundedSender<(String, String)>,
    replies: mpsc::UnboundedReceiver<(String, String)>,
    call_id: String,
    /// Set when the caller re-published this call under the same id (a
    /// route change or a stereo/mono switch sends a fresh start): the newer
    /// backend loop carries the call on, so this loop's end is not the call's.
    continued: Arc<AtomicBool>,
}

impl TurnBridge {
    /// `call_id` is the caller's: transcripts and records carry it.
    pub fn new(
        call_id: String,
        peer_id: String,
        endpoint_id: String,
        source: String,
        context: Option<String>,
        targets: Targets,
        out_tx: mpsc::Sender<IpcFrame>,
    ) -> Self {
        let (reply_tx, replies) = mpsc::unbounded_channel();
        Self {
            peer_id,
            endpoint_id,
            source,
            context,
            targets,
            out_tx,
            reply_tx,
            replies,
            call_id,
            continued: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Shares the call table's "continued" flag for this call
    /// ([`CallHandle::continued`]).
    pub fn with_continued(mut self, continued: Arc<AtomicBool>) -> Self {
        self.continued = continued;
        self
    }

    /// Whether a newer start of the same call (same id) took over.
    pub fn continued(&self) -> bool {
        self.continued.load(Ordering::Relaxed)
    }

    /// Inject one caller transcript as an agent turn; returns the turn id.
    pub async fn inject(&self, text: &str) -> String {
        let turn_id = format!("voice_{}", rand_suffix());
        let trace = idfon_core::new_traceparent();
        self.targets.lock().await.insert(
            turn_id.clone(),
            ReplyTarget {
                peer_id: self.peer_id.clone(),
                endpoint_id: self.endpoint_id.clone(),
                conversation: None,
                a2a_depth: None,
                live_commentary: Some((turn_id.clone(), self.reply_tx.clone())),
                // Voice turn: speak it, don't post a text copy to the caller.
                live_only: true,
                trace: Some(trace.clone()),
                call_id: Some(self.call_id.clone()),
            },
        );
        let _ = self
            .out_tx
            .send(IpcFrame::TurnIn {
                message_id: turn_id.clone(),
                peer_id: self.peer_id.clone(),
                endpoint_id: self.endpoint_id.clone(),
                idempotency_key: turn_id.clone(),
                conversation: None,
                room: false,
                text: text.to_string(),
                blob_ticket: None,
                size_bytes: None,
                a2a_depth: None,
                capabilities: None,
                source: Some(self.source.clone()),
                trace: Some(trace),
                context: self.context.clone(),
                // A live call's turn is never journaled: no age to keep.
                received_at_ms: None,
            })
            .await;
        turn_id
    }

    /// Next agent reply (turn id, text) routed back to this call.
    pub async fn next_reply(&mut self) -> Option<(String, String)> {
        self.replies.recv().await
    }

    pub fn peer_id(&self) -> &str {
        &self.peer_id
    }

    /// Forward one caller PCM frame to the bridge (SSE subscribers), for a
    /// standalone TypeScript voice agent to transcribe.
    pub async fn send_frame(&self, pcm: &[i16]) {
        use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
        let bytes: Vec<u8> = pcm.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        let _ = self
            .out_tx
            .send(IpcFrame::AudioFrameOut {
                peer_id: self.peer_id.clone(),
                endpoint_id: self.endpoint_id.clone(),
                call_id: self.call_id.clone(),
                pcm_base64: BASE64.encode(&bytes),
            })
            .await;
    }

    /// Tell the bridge's subscribers this call ended, after its last frame:
    /// a standalone engine drops the call's state and aborts its turns.
    pub async fn send_call_end(&self) {
        let _ = self
            .out_tx
            .send(IpcFrame::LiveCallEnd {
                peer_id: self.peer_id.clone(),
                call_id: self.call_id.clone(),
            })
            .await;
    }

    /// Append a durable transcript record for the caller or the agent.
    pub fn record(&self, speaker: &str, text: &str) {
        records::store().append(
            &self.peer_id,
            records::VoiceRecord::transcript(&self.call_id, speaker, text),
        );
    }

    /// Record what the caller had heard before a barge-in cancelled playback
    /// (F6/P4): the truncated agent turn id and the text played so far.
    pub fn record_playback_truncated(&self, msg_id: &str, heard_until: &str) {
        records::store().append(
            &self.peer_id,
            records::VoiceRecord::playback_truncated(&self.call_id, msg_id, heard_until),
        );
    }

    pub fn call_id(&self) -> &str {
        &self.call_id
    }
}

/// Voice-agent config, read from the live config (`--live-config`).
#[derive(Debug, Clone)]
pub struct VoiceAgentConfig {
    /// Backend kind to run (`cascade`, later `gpt-live`, …).
    pub backend: String,
    /// MoQ broadcast name for the return leg.
    pub broadcast: String,
    /// Provenance tag on injected turns.
    pub source: String,
    /// Who runs STT: `true` = holder, `false` = caller (on-device).
    pub stt_server: bool,
    /// Who runs TTS: `true` = holder, `false` = caller (on-device).
    pub tts_server: bool,
}

impl VoiceAgentConfig {
    pub fn from_params(params: &Value) -> Self {
        // Hybrid ownership comes from the signed `voice_route` block; absent,
        // the holder does both halves (the original server-cascade).
        let route = params
            .get("voice_route")
            .and_then(|value| serde_json::from_value::<idfon_protocol::VoiceRoute>(value.clone()).ok());
        let (stt_server, tts_server) = match route {
            Some(route) => (
                route.stt_side() == idfon_protocol::VoiceHalf::Server,
                route.tts_side() == idfon_protocol::VoiceHalf::Server,
            ),
            None => (true, true),
        };
        Self {
            backend: params
                .get("backend")
                .or_else(|| params.get("engine").and_then(|engine| engine.get("kind")))
                .and_then(|value| value.as_str())
                .unwrap_or("cascade")
                .to_string(),
            broadcast: params
                .get("broadcast")
                .and_then(|value| value.as_str())
                .unwrap_or("idfon-voice-agent")
                .to_string(),
            source: params
                .get("source")
                .and_then(|value| value.as_str())
                .unwrap_or("voice-agent")
                .to_string(),
            stt_server,
            tts_server,
        }
    }
}

/// The one live-call handler every voice agent uses; `--live-config` selects
/// the backend.
pub struct VoiceAgentHandler {
    factories: HashMap<String, Arc<dyn VoiceBackendFactory>>,
}

impl Default for VoiceAgentHandler {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceAgentHandler {
    pub fn new() -> Self {
        Self {
            factories: HashMap::new(),
        }
    }

    /// Register a backend. The runner calls this once per engine it links.
    pub fn with(mut self, factory: Arc<dyn VoiceBackendFactory>) -> Self {
        self.factories.insert(factory.kind().to_string(), factory);
        self
    }
}

impl LiveCallHandler for VoiceAgentHandler {
    fn capabilities(&self) -> &'static [&'static str] {
        &[AUDIO_PUBLISH]
    }

    fn handle(&self, ctx: LiveCallContext) -> LiveCallFuture {
        // In-call caller text from an app running STT on-device.
        // Only the active call's caller may speak into it.
        let control = LiveControl::decode(&ctx.text);
        if let Some(text) = control
            .as_ref()
            .filter(|control| control.action == LiveAction::Text)
            .and_then(|control| control.text.clone())
        {
            return Box::pin(async move {
                if let Some(sender) = caller_text_sender(calls(), &ctx.sender_peer_id) {
                    let _ = sender.send(text);
                }
                Ok(true)
            });
        }
        // The backend is chosen inside the call: the caller's per-contact
        // selection can switch it (e.g. pick a full-duplex model).
        let factories = self.factories.clone();
        Box::pin(async move { handle_call(ctx, control, factories).await })
    }
}

/// Resolve a caller's per-contact STT/TTS selection (option ids from the
/// holder's `idfon.json` catalog) into the live params. A `full-duplex`
/// selection pins that backend and both halves; otherwise the cascade engine's
/// halves are overridden from the selected options and `voice_route.stt`/`tts`
/// record which side owns each. Unknown ids fall back to the config defaults.
fn apply_voice_selection(
    params: &Value,
    stt: Option<&str>,
    tts: Option<&str>,
    stt_side: Option<VoiceHalf>,
    tts_side: Option<VoiceHalf>,
) -> Value {
    if stt.is_none() && tts.is_none() && stt_side.is_none() && tts_side.is_none() {
        return params.clone();
    }
    // A one-way source owns the call: a per-contact engine pick must not
    // re-route it into a cascade that waits for caller audio.
    if params
        .get("voice_route")
        .and_then(|route| route.get("mode"))
        .and_then(Value::as_str)
        == Some("broadcast")
    {
        return params.clone();
    }
    // The engine-declared options (bridge `voice.options`) are advertisement
    // for the phone's pickers and carry no backend/model fields to resolve
    // here — a server pick IS this config's pipeline, so the defaults answer.
    let catalog = eve_idfon::voice_options(params, &[]);
    let option = |id: &str| {
        catalog
            .iter()
            .find(|option| option.get("id").and_then(Value::as_str) == Some(id))
            .cloned()
    };
    // No selected id is in the catalog and no explicit ownership override:
    // keep the config defaults untouched.
    if ![stt, tts].into_iter().flatten().any(|id| option(id).is_some()) && stt_side.is_none() && tts_side.is_none() {
        return params.clone();
    }
    // Full-duplex: either slot selecting one pins the backend and both halves.
    for id in [stt, tts].into_iter().flatten() {
        let Some(option) =
            option(id).filter(|option| option.get("kind").and_then(Value::as_str) == Some("full-duplex"))
        else {
            continue;
        };
        let mut next = params.clone();
        if let Some(object) = next.as_object_mut() {
            if let Some(backend) = option.get("backend").and_then(Value::as_str) {
                object.insert("backend".into(), Value::from(backend));
            }
            let model = option.get("model").cloned().unwrap_or(Value::Null);
            object.insert("model".into(), model.clone());
            object.insert(
                "voice_route".into(),
                serde_json::json!({ "mode": "native-duplex", "audio": "pcm24k", "model": model }),
            );
        }
        return next;
    }
    // Cascade: override each selected half and record its side.
    let mut next = params.clone();
    let Some(object) = next.as_object_mut() else {
        return next;
    };
    object.insert("backend".into(), Value::from("cascade"));
    let mut route = serde_json::Map::new();
    route.insert("mode".into(), Value::from("server-cascade"));
    route.insert("audio".into(), Value::from("pcm24k"));
    let mut stt_engine = None;
    let mut tts_engine = None;
    for (kind, id) in [("stt", stt), ("tts", tts)] {
        let Some(id) = id else { continue };
        let Some(option) = option(id) else { continue };
        let side = option.get("side").and_then(Value::as_str).unwrap_or("server");
        route.insert(kind.into(), Value::from(side));
        if side == "server" {
            let engine = option_engine(params, kind, id);
            match kind {
                "stt" => stt_engine = engine,
                _ => tts_engine = engine,
            }
        }
    }
    // Explicit per-call ownership overrides win (a per-contact hybrid: the
    // caller runs an on-device half the signed route may still call server).
    for (kind, side) in [("stt", stt_side), ("tts", tts_side)] {
        if let Some(side) = side.and_then(|side| serde_json::to_value(side).ok()) {
            route.insert(kind.into(), side);
        }
    }
    object.insert("voice_route".into(), Value::Object(route));
    if let Some(engine) = override_engine(params.get("engine"), stt_engine, tts_engine) {
        object.insert("engine".into(), engine);
    }
    next
}

/// The engine block for one selected option: an explicit option's inline
/// `engine`, else the config's block for that half.
fn option_engine(params: &Value, kind: &str, id: &str) -> Option<Value> {
    if let Some(option) = params
        .get("voice_options")
        .and_then(Value::as_array)
        .and_then(|options| {
            options
                .iter()
                .find(|option| option.get("id").and_then(Value::as_str) == Some(id))
        })
    {
        if let Some(engine) = option.get("engine").filter(|value| !value.is_null()) {
            return Some(engine.clone());
        }
    }
    let engine = params.get("engine").filter(|value| !value.is_null())?;
    Some(engine.get(kind).unwrap_or(engine).clone())
}

/// Overlay selected engine halves on the config's default engine. A missing
/// half falls back to the other (one provider can serve both).
fn override_engine(default: Option<&Value>, stt: Option<Value>, tts: Option<Value>) -> Option<Value> {
    if stt.is_none() && tts.is_none() {
        return default.cloned();
    }
    let (default_stt, default_tts) = match default.filter(|value| !value.is_null()) {
        Some(engine) => (
            engine.get("stt").unwrap_or(engine).clone(),
            engine.get("tts").unwrap_or(engine).clone(),
        ),
        None => (Value::Null, Value::Null),
    };
    let stt = stt.unwrap_or(default_stt);
    let tts = tts.unwrap_or(default_tts);
    if stt.is_null() && tts.is_null() {
        return None;
    }
    let stt = if stt.is_null() { tts.clone() } else { stt };
    let tts = if tts.is_null() { stt.clone() } else { tts };
    Some(serde_json::json!({ "stt": stt, "tts": tts }))
}

/// Per-turn context for live-call transcripts: the voice agent's own prompt
/// additions (the live config's `instructions`; the passive voice persona), the
/// holder's resolved pipeline for *this* call (accurate, unlike the startup
/// `/voice/info` snapshot), and anything the caller pushed on the invite.
/// Injected into the agent's turn as freeform text.
fn live_call_context(pipeline: &Value, caller: Option<&str>, instructions: Option<&str>) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    // The voice agent's prompt additions. It connects to the wrapped agent and
    // passes these so a plain text agent answers as a voice agent would.
    if let Some(instructions) = instructions.filter(|value| !value.trim().is_empty()) {
        parts.push(format!("Voice agent instructions: {instructions}"));
    }
    if !pipeline.is_null() {
        parts.push(format!("Resolved call pipeline (JSON): {pipeline}"));
    }
    if let Some(caller) = caller.filter(|value| !value.is_empty()) {
        parts.push(format!("Caller-provided context: {caller}"));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

async fn handle_call(
    ctx: LiveCallContext,
    control: Option<LiveControl>,
    factories: HashMap<String, Arc<dyn VoiceBackendFactory>>,
) -> Result<bool> {
    // Voice is 1:1 only.
    if ctx.is_room() {
        return Ok(false);
    }
    let Some(invite) = control else {
        return Ok(false);
    };
    // Every control of a call names it (idfon-core `docs/live-control.md`).
    let Some(call_id) = invite.call_id.clone() else {
        tracing::info!(target: "idfon.voice", peer_id = %ctx.sender_peer_id, action = %invite.action.as_str(), "control without a call id ignored");
        return Ok(true);
    };
    if invite.action == LiveAction::Stop {
        if stop_call(calls(), &ctx.sender_peer_id, &call_id) {
            tracing::info!(target: "idfon.voice", peer_id = %ctx.sender_peer_id, "call stopped: caller hung up");
        } else {
            tracing::info!(target: "idfon.voice", peer_id = %ctx.sender_peer_id, "stop ignored: not the active call");
        }
        return Ok(true);
    }
    if invite.action != LiveAction::Start {
        return Ok(true);
    }
    // Resolve the caller's per-contact selection, then pick the backend it
    // names: a full-duplex selection can switch backends for this call.
    let mut params = apply_voice_selection(
        &ctx.params,
        invite.stt.as_deref(),
        invite.tts.as_deref(),
        invite.stt_side,
        invite.tts_side,
    );
    // Resolved for this call, so each injected transcript carries the pipeline
    // that is actually running (plus the caller's pushed context).
    let instructions = params.get("instructions").and_then(Value::as_str);
    let call_context = live_call_context(
        &eve_idfon::voice_info(&params, &[]),
        invite.context.as_deref(),
        instructions,
    );
    // Backends that build their own session instructions (gpt-live) read this.
    if let Some(caller) = invite.context.as_deref().filter(|value| !value.is_empty()) {
        if let Some(object) = params.as_object_mut() {
            object.insert("caller_context".into(), Value::String(caller.to_string()));
        }
    }
    let config = VoiceAgentConfig::from_params(&params);
    let Some(factory) = factories.get(&config.backend).cloned() else {
        tracing::warn!(target: "idfon.voice", backend = %config.backend, "unknown backend; falling through to text");
        return Ok(false);
    };
    // A backend that cannot start (e.g. no provider key) declines the call, and
    // the control becomes a text turn.
    let mut backend = match factory.create(&params) {
        Ok(backend) => backend,
        Err(error) => {
            tracing::warn!(target: "idfon.voice", backend = %config.backend, error = %error, "backend unavailable");
            return Ok(false);
        }
    };
    let profile = parse_audio_profile(invite.audio_codec.as_deref(), invite.audio_sample_rate)?;
    let ticket = control_ticket(&invite).ok_or_else(|| anyhow!("live call start is missing its media ticket"))?;
    let endpoint_id = ctx
        .sender_endpoint_id
        .parse::<EndpointId>()
        .map_err(|error| anyhow!("invalid caller endpoint id: {error}"))?;
    let caller_addr = match control_return_addr(&invite) {
        Some(address) if address.id == endpoint_id => address,
        Some(_) => anyhow::bail!("caller return address does not match sender endpoint"),
        None => EndpointAddr::new(endpoint_id),
    };

    // Resolved while this caller's previous call (if any) still plays. Other
    // callers' calls are untouched: the agent runs one call per caller.
    let answer = backend.prepare().await;
    replace_call(calls(), &ctx.sender_peer_id, &call_id);
    let session = CallSession::start(
        &call_id,
        &caller_addr,
        ticket.peer(),
        &ctx.sender_peer_id,
        &ctx.holder_endpoint_id,
        &ctx.transport,
        &ctx.key,
        profile,
        &config.broadcast,
        answer,
    )
    .await
    .context("start voice-agent call")?;
    let stop = Arc::clone(&session.stop);
    let call_stop = Arc::clone(&stop);
    // Caller audio is only needed when the holder runs STT; otherwise the
    // caller runs it on-device and sends text over a live control, so we keep
    // an idle channel (with its sender alive) instead of subscribing.
    let (caller, caller_keepalive) = if config.stt_server {
        (subscribe_caller(ticket, profile, Arc::clone(&stop)).await?, None)
    } else {
        let (tx, rx) = mpsc::channel(1);
        (rx, Some(tx))
    };
    let (text_tx, caller_text) = mpsc::unbounded_channel::<String>();
    let continued = Arc::new(AtomicBool::new(false));
    let live_calls = insert_call(
        calls(),
        &ctx.sender_peer_id,
        CallHandle {
            call_id: call_id.clone(),
            stop: Arc::clone(&stop),
            continued: Arc::clone(&continued),
            text: text_tx,
            _caller_keepalive: caller_keepalive,
        },
    );
    let audio = session.audio.clone();
    let bridge = TurnBridge::new(
        call_id.clone(),
        ctx.sender_peer_id.clone(),
        ctx.sender_endpoint_id.clone(),
        config.source.clone(),
        call_context,
        Arc::clone(&ctx.targets),
        ctx.out_tx.clone(),
    )
    .with_continued(continued);
    // Register this call as the delta sink for the caller so agent-output
    // deltas of this call's turns reach its TTS (F11). Replaced if a newer
    // call for the peer starts; a re-publish (same id) takes them over.
    let (delta_tx, deltas) = mpsc::unbounded_channel();
    eve_idfon::deltas::register(&ctx.sender_peer_id, &call_id, delta_tx.clone());
    let call_peer = ctx.sender_peer_id.clone();
    let own_ticket = session.own_ticket.clone();
    let hang_up = (
        Arc::clone(&ctx.transport),
        ctx.key.clone(),
        ctx.holder_endpoint_id.clone(),
        caller_addr.clone(),
    );
    let media = VoiceMedia {
        caller,
        caller_text,
        deltas,
        audio,
        stop,
        profile,
        bridge,
        platform: CallPlatform {
            transport: Arc::clone(&ctx.transport),
            key: ctx.key.clone(),
            holder_endpoint_id: ctx.holder_endpoint_id.clone(),
            caller_addr: caller_addr.clone(),
            caller_peer_id: ctx.sender_peer_id.clone(),
            targets: Arc::clone(&ctx.targets),
            out_tx: ctx.out_tx.clone(),
        },
    };
    tracing::info!(
        target: "idfon.voice",
        backend = %backend.name(),
        peer_id = %ctx.sender_peer_id,
        live_calls,
        "call started"
    );
    tokio::spawn(async move {
        if let Err(error) = backend.run(media).await {
            tracing::error!(target: "idfon.voice", backend = %backend.name(), error = %error, "backend failed");
        }
        session.shutdown().await;
        eve_idfon::deltas::unregister(&call_peer, &delta_tx);
        if clear_if_current(calls(), &call_peer, &call_stop) {
            // Ended here, not by the caller's stop or newer start: the caller
            // is owed a stop, or it sits in a call with nobody.
            let (transport, key, holder, caller_addr) = hang_up;
            let mut stop = LiveControl::new(LiveAction::Stop);
            stop.call_id = Some(call_id);
            stop.ticket = Some(own_ticket);
            if let Err(error) = send_control(&transport, &key, &holder, &caller_addr, &call_peer, &stop, 2).await {
                tracing::warn!(target: "idfon.voice", error = %error, "hang-up not delivered");
            }
        }
        tracing::info!(target: "idfon.voice", "call ended");
    });
    Ok(true)
}

/// One running call. The agent runs one call per caller, side by side, keyed
/// by the caller's peer id from the signed message envelope (never a field in
/// the control's text). A contact who can call the agent is a stranger to
/// everyone else's call: a stop or caller text only reaches the sender's own
/// entry (`stop_call`, `caller_text_sender`).
struct CallHandle {
    /// The caller's call id. A re-publish keeps it; a stop naming any other
    /// id (a stale stop from an earlier, finished call) is ignored.
    call_id: String,
    stop: Arc<AtomicBool>,
    /// Set when a newer start names the same call id: the call goes on in
    /// the newer backend loop, and this loop's end must not end it
    /// downstream (`live.call.end`).
    continued: Arc<AtomicBool>,
    /// Caller-text sink for `voice_route.stt = client`.
    text: mpsc::UnboundedSender<String>,
    /// Held so the idle caller channel stays open when the holder doesn't STT.
    _caller_keepalive: Option<mpsc::Sender<Vec<i16>>>,
}

type Calls = Mutex<HashMap<String, CallHandle>>;

// carried-state: scope=call, ends=the call's end (or a newer call from the same caller) removes its handle
static CALLS: OnceLock<Calls> = OnceLock::new();

fn calls() -> &'static Calls {
    CALLS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Ends `peer`'s call when the stop names it; returns whether it did.
fn stop_call(calls: &Calls, peer: &str, call_id: &str) -> bool {
    let mut calls = calls.lock().expect("calls mutex poisoned");
    let names_it = calls.get(peer).is_some_and(|call| call.call_id == call_id);
    if !names_it {
        return false;
    }
    if let Some(call) = calls.remove(peer) {
        call.stop.store(true, Ordering::Relaxed);
    }
    true
}

/// Stops `peer`'s running call, if any, for their newer start `call_id`: a
/// re-publish of the same call (same id: the call goes on) or a new one.
fn replace_call(calls: &Calls, peer: &str, call_id: &str) {
    if let Some(call) = calls.lock().expect("calls mutex poisoned").remove(peer) {
        stop_for_newer(&call, call_id);
        tracing::info!(target: "idfon.voice", peer_id = %peer, same_call = call.call_id == call_id, "call replaced by the caller's newer start");
    }
}

/// Stops `call`'s backend loop for a newer start named `call_id`, marking
/// it continued when the newer start is the same call.
fn stop_for_newer(call: &CallHandle, call_id: &str) {
    if call.call_id == call_id {
        call.continued.store(true, Ordering::Relaxed);
    }
    call.stop.store(true, Ordering::Relaxed);
}

/// Records `peer`'s call; returns how many calls are now live.
fn insert_call(calls: &Calls, peer: &str, call: CallHandle) -> usize {
    let mut calls = calls.lock().expect("calls mutex poisoned");
    let call_id = call.call_id.clone();
    if let Some(older) = calls.insert(peer.to_string(), call) {
        // A start that raced this one's setup: the newest wins.
        stop_for_newer(&older, &call_id);
    }
    calls.len()
}

/// The caller-text sink of `peer`'s own call.
fn caller_text_sender(calls: &Calls, peer: &str) -> Option<mpsc::UnboundedSender<String>> {
    calls.lock().ok()?.get(peer).map(|call| call.text.clone())
}

/// Removes `peer`'s entry once its call (named by its stop flag) has ended,
/// unless the caller's stop or a newer call already took it; returns whether
/// it did, i.e. whether the call ended on this side.
fn clear_if_current(calls: &Calls, peer: &str, stop: &Arc<AtomicBool>) -> bool {
    let mut calls = calls.lock().expect("calls mutex poisoned");
    let current = calls.get(peer).is_some_and(|call| Arc::ptr_eq(&call.stop, stop));
    if current {
        calls.remove(peer);
    }
    current
}

// One envelope reader for every speaking path (docs/reply-blocks.md).
pub use idfon_protocol::speech::{speak_text, speak_text_partial, strip_envelopes};

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_engine_hears_each_calls_frames_and_its_end() {
        let (out_tx, mut out_rx) = mpsc::channel(8);
        let targets: Targets = Default::default();
        let bridge = |call: &str| {
            TurnBridge::new(
                call.into(),
                "peer".into(),
                "endpoint".into(),
                "voice-agent".into(),
                None,
                Arc::clone(&targets),
                out_tx.clone(),
            )
        };
        for call in ["call-1", "call-2"] {
            let bridge = bridge(call);
            bridge.send_frame(&[1, -1]).await;
            bridge.send_call_end().await;
            match out_rx.recv().await.unwrap() {
                IpcFrame::AudioFrameOut {
                    peer_id,
                    endpoint_id,
                    call_id,
                    pcm_base64,
                } => {
                    assert_eq!((peer_id.as_str(), endpoint_id.as_str()), ("peer", "endpoint"));
                    assert_eq!(call_id, call);
                    assert_eq!(pcm_base64, "AQD//w==");
                }
                other => panic!("unexpected {other:?}"),
            }
            match out_rx.recv().await.unwrap() {
                IpcFrame::LiveCallEnd { peer_id, call_id } => {
                    assert_eq!((peer_id.as_str(), call_id.as_str()), ("peer", call));
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[test]
    fn config_defaults_and_overrides() {
        let default = VoiceAgentConfig::from_params(&serde_json::Value::Null);
        assert_eq!(default.backend, "cascade");
        let overridden = VoiceAgentConfig::from_params(&serde_json::json!({
            "engine": { "kind": "gpt-live" },
            "broadcast": "b",
            "source": "s",
        }));
        assert_eq!(overridden.backend, "gpt-live");
        assert_eq!(overridden.broadcast, "b");
        assert_eq!(overridden.source, "s");
    }

    #[test]
    fn live_call_context_folds_instructions_pipeline_and_caller() {
        let pipeline = serde_json::json!({ "mode": "server-cascade", "voice_model": "x" });
        let context = live_call_context(
            &pipeline,
            Some("Client STT=Apple Built-in"),
            Some("Be brief and spoken."),
        )
        .unwrap();
        assert!(context.contains("Voice agent instructions: Be brief and spoken."));
        assert!(context.contains("Resolved call pipeline"));
        assert!(context.contains("server-cascade"));
        assert!(context.contains("Caller-provided context: Client STT=Apple Built-in"));
        // Nothing to say when all three are empty.
        assert!(live_call_context(&serde_json::Value::Null, None, None).is_none());
        assert!(live_call_context(&serde_json::Value::Null, Some(""), Some("  ")).is_none());
    }

    #[test]
    fn strips_trailing_envelope() {
        assert_eq!(
            strip_envelopes("Sure, here you go.\nIDFON-INVITE/1\nname=x"),
            "Sure, here you go."
        );
        assert_eq!(strip_envelopes("plain reply"), "plain reply");
    }

    #[test]
    fn speak_partial_streams_the_growing_spoken_form() {
        // Plain body: the prose prefix.
        assert_eq!(speak_text_partial("Sure, one mo"), "Sure, one mo");
        // A trailing half-marker is held back (it may become an envelope).
        assert_eq!(speak_text_partial("Sure.\nIDFON-").trim(), "Sure.");
        // A half-written speak block contributes the decoded prefix of text.
        assert_eq!(
            speak_text_partial("IDFON-SPEAK/1\n{\"text\": \"Let me check the ti"),
            "Let me check the ti"
        );
        // Escapes decode the same whether or not the literal is closed.
        assert_eq!(
            speak_text_partial("IDFON-SPEAK/1\n{\"text\": \"say \\\"hi\\\" now\"}"),
            "say \"hi\" now"
        );
        // Blocks join like speak_text does.
        assert_eq!(
            speak_text_partial("IDFON-SPEAK/1\n{\"text\": \"One moment.\"}\nIDFON-SPEAK/1\n{\"text\": \"The time in"),
            "One moment. The time in"
        );
        // Prefix consistency: on a complete message the two agree.
        for reply in [
            "Plain reply.",
            "IDFON-SPEAK/1\n{\"text\": \"Hi there.\", \"voice\": \"Aiden\"}",
            "Preamble.\nIDFON-SPEAK/1\n{\"text\": \"Spoken form.\"}\nIDFON-ARTIFACT/1\n{}",
        ] {
            assert_eq!(
                speak_text_partial(reply),
                speak_text(reply),
                "partial == full on {reply:?}"
            );
        }
    }

    #[test]
    fn speak_text_prefers_the_speak_envelope() {
        let reply = "Here you go.\nIDFON-SPEAK/1\n{\"text\":\"All set.\"}\nIDFON-ARTIFACT/1\n{\"a\":1}";
        assert_eq!(speak_text(reply), "All set.");
        // No speak envelope: fall back to the stripped reply.
        assert_eq!(speak_text("Just text."), "Just text.");
        assert_eq!(speak_text("Preamble.\nIDFON-DATA/1\n{}"), "Preamble.");
        // Multiple speak envelopes join in order.
        assert_eq!(
            speak_text("IDFON-SPEAK/1\n{\"text\":\"One.\"}\nIDFON-SPEAK/1\n{\"text\":\"Two.\"}"),
            "One. Two."
        );
    }

    fn handle(call_id: &str) -> (CallHandle, Arc<AtomicBool>, mpsc::UnboundedReceiver<String>) {
        let stop = Arc::new(AtomicBool::new(false));
        let (text, text_rx) = mpsc::unbounded_channel();
        let call = CallHandle {
            call_id: call_id.into(),
            stop: Arc::clone(&stop),
            continued: Arc::new(AtomicBool::new(false)),
            text,
            _caller_keepalive: None,
        };
        (call, stop, text_rx)
    }

    #[test]
    fn a_re_publish_of_the_same_call_continues_it() {
        let calls = Calls::default();
        let (call, stop, _rx) = handle("a1");
        let continued = Arc::clone(&call.continued);
        insert_call(&calls, "alice", call);
        // A route change re-publishes the call: same id.
        replace_call(&calls, "alice", "a1");
        assert!(stop.load(Ordering::Relaxed), "the old backend loop stops");
        assert!(continued.load(Ordering::Relaxed), "but the call goes on");
        // A new call (another id) ends the old one.
        let (call, stop, _rx) = handle("a2");
        let continued = Arc::clone(&call.continued);
        insert_call(&calls, "alice", call);
        replace_call(&calls, "alice", "a3");
        assert!(stop.load(Ordering::Relaxed));
        assert!(!continued.load(Ordering::Relaxed));
        // A raced start under the same id continues the older entry too.
        let (older, _stop, _rx) = handle("a4");
        let continued = Arc::clone(&older.continued);
        insert_call(&calls, "alice", older);
        let (newer, _stop, _rx) = handle("a4");
        insert_call(&calls, "alice", newer);
        assert!(continued.load(Ordering::Relaxed));
    }

    #[test]
    fn calls_from_different_contacts_run_side_by_side() {
        let calls = Calls::default();
        let (alice, alice_stop, _alice_rx) = handle("a1");
        let (bob, bob_stop, _bob_rx) = handle("b1");
        assert_eq!(insert_call(&calls, "alice", alice), 1);
        assert_eq!(insert_call(&calls, "bob", bob), 2, "Bob's call does not end Alice's");
        assert!(!alice_stop.load(Ordering::Relaxed));
        // Bob's newer start replaces only his own call.
        replace_call(&calls, "bob", "b2");
        assert!(bob_stop.load(Ordering::Relaxed));
        assert!(!alice_stop.load(Ordering::Relaxed));
        assert!(calls.lock().unwrap().contains_key("alice"));
    }

    #[test]
    fn another_contact_cannot_stop_or_speak_into_the_call() {
        let calls = Calls::default();
        let (alice, stop, mut text_rx) = handle("a1");
        insert_call(&calls, "alice", alice);
        // Bob's stop, even naming Alice's call id, leaves her call running.
        assert!(!stop_call(&calls, "bob", "a1"));
        assert!(!stop.load(Ordering::Relaxed));
        // Bob's caller text never reaches it.
        assert!(caller_text_sender(&calls, "bob").is_none());
        // Alice's does.
        caller_text_sender(&calls, "alice")
            .expect("caller sink")
            .send("hi".into())
            .unwrap();
        assert_eq!(text_rx.try_recv().ok().as_deref(), Some("hi"));
    }

    #[test]
    fn the_caller_stops_the_call_but_not_with_a_stale_id() {
        let calls = Calls::default();
        let (alice, stop, _rx) = handle("a2");
        insert_call(&calls, "alice", alice);
        // A stop from Alice's earlier, finished call names its old id.
        assert!(!stop_call(&calls, "alice", "a1"));
        assert!(!stop.load(Ordering::Relaxed));
        assert!(stop_call(&calls, "alice", "a2"));
        assert!(stop.load(Ordering::Relaxed));
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn an_ended_call_leaves_the_entry_unless_it_is_its_own() {
        let calls = Calls::default();
        let (alice, stop, _rx) = handle("a1");
        insert_call(&calls, "alice", alice);
        assert!(!clear_if_current(&calls, "alice", &Arc::new(AtomicBool::new(false))));
        assert!(
            calls.lock().unwrap().contains_key("alice"),
            "a replaced call's end leaves the newer entry"
        );
        assert!(!clear_if_current(&calls, "bob", &stop));
        assert!(calls.lock().unwrap().contains_key("alice"));
        assert!(
            clear_if_current(&calls, "alice", &stop),
            "a call that ended on its own is cleared and owes a stop"
        );
        assert!(calls.lock().unwrap().is_empty());
        // After the caller's stop took the entry, the end owes nothing.
        let (again, stop, _rx) = handle("a3");
        insert_call(&calls, "alice", again);
        assert!(stop_call(&calls, "alice", "a3"));
        assert!(!clear_if_current(&calls, "alice", &stop));
    }

    #[test]
    fn hybrid_ownership_from_voice_route() {
        let hybrid = VoiceAgentConfig::from_params(&serde_json::json!({
            "voice_route": { "mode": "server-cascade", "stt": "client", "tts": "server" }
        }));
        assert!(!hybrid.stt_server);
        assert!(hybrid.tts_server);
        // Absent overrides: the holder does both halves.
        let both = VoiceAgentConfig::from_params(&serde_json::json!({
            "voice_route": { "mode": "server-cascade" }
        }));
        assert!(both.stt_server && both.tts_server);
    }

    #[test]
    fn voice_selection_resolves_to_backend_and_engine() {
        let params = serde_json::json!({
            "backend": "cascade",
            "voice_route": { "mode": "server-cascade" },
            "engine": { "stt": { "provider": "deepgram", "model": "nova-3" },
                        "tts": { "provider": "elevenlabs", "model": "turbo" } },
            "voice_options": [
                { "id": "groq:whisper", "kind": "stt", "side": "server",
                  "engine": { "provider": "openai-compatible", "model": "whisper-large-v3" } },
                { "id": "gpt-live-1", "kind": "full-duplex", "backend": "gpt-live", "model": "openai/gpt-live-1" }
            ]
        });
        // No selection: unchanged.
        assert_eq!(apply_voice_selection(&params, None, None, None, None), params);
        // The explicit STT option overrides that half; the other keeps default.
        let chosen = apply_voice_selection(&params, Some("groq:whisper"), None, None, None);
        assert_eq!(chosen["engine"]["stt"]["provider"], "openai-compatible");
        assert_eq!(chosen["engine"]["tts"]["provider"], "elevenlabs");
        assert_eq!(chosen["voice_route"]["stt"], "server");
        // A full-duplex selection pins the backend and both halves.
        let duplex = apply_voice_selection(&params, Some("gpt-live-1"), None, None, None);
        assert_eq!(duplex["backend"], "gpt-live");
        assert_eq!(duplex["model"], "openai/gpt-live-1");
        assert_eq!(duplex["voice_route"]["mode"], "native-duplex");
        // A per-call client-side override makes that half caller-owned (hybrid),
        // even though the selected catalog option is a server one.
        let hybrid = apply_voice_selection(&params, Some("groq:whisper"), None, Some(VoiceHalf::Client), None);
        assert_eq!(hybrid["voice_route"]["stt"], "client");
        // The unselected TTS half is absent, so it keeps the mode's server default.
        assert!(hybrid["voice_route"].get("tts").is_none());
        // An unknown id falls back to the config defaults.
        assert_eq!(apply_voice_selection(&params, Some("nope"), None, None, None), params);
    }
}

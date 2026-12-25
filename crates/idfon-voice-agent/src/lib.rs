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

use anyhow::{anyhow, Result};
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
use idfon_protocol::level::Levels;
use idfon_protocol::live_control::{CallEndReason, LiveAction, LiveControl};
use idfon_protocol::{CallTranscript, MessageContent, VoiceHalf};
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

/// A call's `IDFON-CALL/1` transcripts on their way to the caller, whose chat
/// renders them as spoken bubbles. Sent one by one in the background: a phone
/// that is slow to answer, or gone, must not hold up the loop that listens and
/// speaks. Best-effort: a send failure must not disturb audio.
pub struct Transcripts {
    queue: mpsc::UnboundedSender<CallTranscript>,
}

impl Transcripts {
    pub fn new(platform: &CallPlatform) -> Self {
        let (queue, mut waiting) = mpsc::unbounded_channel::<CallTranscript>();
        let transport = Arc::clone(&platform.transport);
        let key = platform.key.clone();
        let holder_endpoint_id = platform.holder_endpoint_id.clone();
        let caller_addr = platform.caller_addr.clone();
        tokio::spawn(async move {
            while let Some(transcript) = waiting.recv().await {
                // A snapshot with anything behind it is old news: the turn's
                // next one, or its final, says all it did.
                if !transcript.r#final && !waiting.is_empty() {
                    continue;
                }
                let Ok(text) = idfon_protocol::encode_call_transcript(&transcript) else {
                    continue;
                };
                let message_id = format!("eve_call_transcript_{}_{}", transcript.turn_id, rand_suffix());
                let envelope = match idfon_core::sign_message(
                    &key,
                    holder_endpoint_id.clone(),
                    message_id.clone(),
                    MessageContent::Text { text },
                    format!("{message_id}-{}", u8::from(transcript.r#final)),
                    None,
                ) {
                    Ok(envelope) => envelope,
                    Err(error) => {
                        tracing::warn!(target: "idfon.voice", error = %error, "call transcript sign failed");
                        continue;
                    }
                };
                if let Err(error) = transport.send(&caller_addr, &envelope).await {
                    tracing::warn!(target: "idfon.voice", error = %error, "call transcript send failed");
                }
            }
        });
        Self { queue }
    }

    pub fn send(&self, transcript: CallTranscript) {
        let _ = self.queue.send(transcript);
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

/// Where the caller's controls go: the address in its invite, when that is
/// the device that sent it.
fn caller_addr(ctx: &LiveCallContext, invite: &LiveControl) -> Result<EndpointAddr> {
    let endpoint_id = ctx
        .sender_endpoint_id
        .parse::<EndpointId>()
        .map_err(|error| anyhow!("invalid caller endpoint id: {error}"))?;
    match control_return_addr(invite) {
        Some(address) if address.id == endpoint_id => Ok(address),
        Some(_) => anyhow::bail!("caller return address does not match sender endpoint"),
        None => Ok(EndpointAddr::new(endpoint_id)),
    }
}

/// The answer to a call this build can't share with the caller's (idfon-core
/// `docs/protocol.md`, "Protocol level").
fn needs_update(call_id: String) -> LiveControl {
    let mut stop = LiveControl::new(LiveAction::Stop);
    stop.call_id = Some(call_id);
    stop.reason = Some(CallEndReason::Update);
    stop.levels = Some(Levels::ours().line());
    stop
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
    if let Some(behind) = invite.behind() {
        tracing::info!(target: "idfon.voice", peer_id = %ctx.sender_peer_id, ?behind, "call not taken: one of the two builds has to update");
        send_control(
            &ctx.transport,
            &ctx.key,
            &ctx.holder_endpoint_id,
            &caller_addr(&ctx, &invite)?,
            &ctx.sender_peer_id,
            &needs_update(call_id),
            2,
        )
        .await?;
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
    let caller_addr = caller_addr(&ctx, &invite)?;

    let stop = Arc::new(AtomicBool::new(false));
    let continued = Arc::new(AtomicBool::new(false));
    let (text_tx, caller_text) = mpsc::unbounded_channel::<String>();
    // Caller audio is only needed when the holder runs STT; otherwise the
    // caller runs it on-device and sends text over a live control, so we keep
    // an idle channel (with its sender alive) instead of subscribing.
    let (idle_tx, idle) = mpsc::channel(1);
    // Known before it is set up, which can take most of a minute: the caller
    // may hang up meanwhile, and that stop must find the call.
    let older = insert_call(
        calls(),
        &ctx.sender_peer_id,
        CallHandle {
            call_id: call_id.clone(),
            stop: Arc::clone(&stop),
            continued: Arc::clone(&continued),
            text: text_tx,
            _caller_keepalive: (!config.stt_server).then_some(idle_tx),
        },
    );
    // Resolved while this caller's previous call (if any) still plays. Other
    // callers' calls are untouched: the agent runs one call per caller.
    let answer = backend.prepare().await;
    if let Some(older) = older {
        stop_for_newer(&older, &call_id);
        tracing::info!(target: "idfon.voice", peer_id = %ctx.sender_peer_id, same_call = older.call_id == call_id, "call replaced by the caller's newer start");
    }
    let ending = CallEnding {
        call_id: call_id.clone(),
        stop: Arc::clone(&stop),
        transport: Arc::clone(&ctx.transport),
        key: ctx.key.clone(),
        holder_endpoint_id: ctx.holder_endpoint_id.clone(),
        caller_addr: caller_addr.clone(),
        caller_peer_id: ctx.sender_peer_id.clone(),
    };
    let started = CallSession::start(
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
        Arc::clone(&stop),
    )
    .await;
    let session = match started {
        Ok(session) => session,
        Err(error) => {
            // Not awaited: this message's answer is what tells the caller.
            tokio::spawn(ending.finish(None));
            return Err(error.context("start voice-agent call"));
        }
    };
    let caller = if config.stt_server {
        subscribe_caller(ticket, profile, Arc::clone(&stop)).await
    } else {
        Ok(idle)
    };
    // Their stop, or a newer start of theirs, came while it was set up.
    let over = stop.load(Ordering::Relaxed);
    let caller = match caller {
        Ok(caller) if !over => caller,
        ended => {
            tracing::info!(target: "idfon.voice", peer_id = %ctx.sender_peer_id, over, "call ended before it started");
            tokio::spawn(ending.finish(Some(session)));
            return if over { Ok(true) } else { ended.map(|_| true) };
        }
    };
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
        live_calls = calls().lock().expect("calls mutex poisoned").len(),
        "call started"
    );
    tokio::spawn(async move {
        if let Err(error) = backend.run(media).await {
            tracing::error!(target: "idfon.voice", backend = %backend.name(), error = %error, "backend failed");
        }
        eve_idfon::deltas::unregister(&ending.caller_peer_id, &delta_tx);
        ending.finish(Some(session)).await;
        tracing::info!(target: "idfon.voice", "call ended");
    });
    Ok(true)
}

/// What ending a call takes, whether it ran or never got that far.
struct CallEnding {
    call_id: String,
    stop: Arc<AtomicBool>,
    transport: Arc<IrohTransport>,
    key: IdentityKey,
    holder_endpoint_id: String,
    caller_addr: EndpointAddr,
    caller_peer_id: String,
}

impl CallEnding {
    /// Shuts the call's media down and takes it off the table. A call that
    /// ended here, not by the caller's stop or newer start, owes the caller a
    /// stop, or they sit in a call with nobody.
    async fn finish(self, session: Option<CallSession>) {
        let ticket = session.as_ref().map(|session| session.own_ticket.clone());
        if let Some(session) = session {
            session.shutdown().await;
        }
        if !clear_if_current(calls(), &self.caller_peer_id, &self.stop) {
            return;
        }
        let mut stop = LiveControl::new(LiveAction::Stop);
        stop.call_id = Some(self.call_id);
        stop.ticket = ticket;
        let sent = send_control(
            &self.transport,
            &self.key,
            &self.holder_endpoint_id,
            &self.caller_addr,
            &self.caller_peer_id,
            &stop,
            2,
        );
        if let Err(error) = sent.await {
            tracing::warn!(target: "idfon.voice", error = %error, "hang-up not delivered");
        }
    }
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

/// Stops `call`'s backend loop for a newer start named `call_id`, marking
/// it continued when the newer start is the same call.
fn stop_for_newer(call: &CallHandle, call_id: &str) {
    if call.call_id == call_id {
        call.continued.store(true, Ordering::Relaxed);
    }
    call.stop.store(true, Ordering::Relaxed);
}

/// Records `peer`'s call; returns the one they had, for [`stop_for_newer`]: a
/// peer has one call, and the newest start wins.
fn insert_call(calls: &Calls, peer: &str, call: CallHandle) -> Option<CallHandle> {
    calls
        .lock()
        .expect("calls mutex poisoned")
        .insert(peer.to_string(), call)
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
pub(crate) mod tests {
    use super::*;
    use std::{future::Future, time::Duration};

    use idfon_protocol::{AckStatus, MessageAck};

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

    /// A start as `handle_call` records it; returns how many calls are live.
    fn start(calls: &Calls, peer: &str, call: CallHandle) -> usize {
        let call_id = call.call_id.clone();
        if let Some(older) = insert_call(calls, peer, call) {
            stop_for_newer(&older, &call_id);
        }
        calls.lock().unwrap().len()
    }

    #[test]
    fn a_re_publish_of_the_same_call_continues_it() {
        let calls = Calls::default();
        let (call, stop, _rx) = handle("a1");
        let continued = Arc::clone(&call.continued);
        start(&calls, "alice", call);
        // A route change re-publishes the call: same id.
        start(&calls, "alice", handle("a1").0);
        assert!(stop.load(Ordering::Relaxed), "the old backend loop stops");
        assert!(continued.load(Ordering::Relaxed), "but the call goes on");
        // A new call (another id) ends the old one.
        let (call, stop, _rx) = handle("a2");
        let continued = Arc::clone(&call.continued);
        start(&calls, "alice", call);
        start(&calls, "alice", handle("a3").0);
        assert!(stop.load(Ordering::Relaxed));
        assert!(!continued.load(Ordering::Relaxed));
    }

    #[test]
    fn calls_from_different_contacts_run_side_by_side() {
        let calls = Calls::default();
        let (alice, alice_stop, _alice_rx) = handle("a1");
        let (bob, bob_stop, _bob_rx) = handle("b1");
        assert_eq!(start(&calls, "alice", alice), 1);
        assert_eq!(start(&calls, "bob", bob), 2, "Bob's call does not end Alice's");
        assert!(!alice_stop.load(Ordering::Relaxed));
        // Bob's newer start replaces only his own call.
        start(&calls, "bob", handle("b2").0);
        assert!(bob_stop.load(Ordering::Relaxed));
        assert!(!alice_stop.load(Ordering::Relaxed));
        assert!(calls.lock().unwrap().contains_key("alice"));
    }

    #[test]
    fn another_contact_cannot_stop_or_speak_into_the_call() {
        let calls = Calls::default();
        let (alice, stop, mut text_rx) = handle("a1");
        start(&calls, "alice", alice);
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
        start(&calls, "alice", alice);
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
        start(&calls, "alice", alice);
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
        start(&calls, "alice", again);
        assert!(stop_call(&calls, "alice", "a3"));
        assert!(!clear_if_current(&calls, "alice", &stop));
    }

    /// A backend that only says it ran.
    struct Quiet(Arc<AtomicBool>);

    impl VoiceBackend for Quiet {
        fn name(&self) -> &str {
            "quiet"
        }

        fn run(&mut self, _media: VoiceMedia) -> BackendFuture<'_> {
            self.0.store(true, Ordering::Relaxed);
            Box::pin(std::future::ready(Ok(())))
        }
    }

    struct QuietFactory(Arc<AtomicBool>);

    impl VoiceBackendFactory for QuietFactory {
        fn kind(&self) -> &str {
            "quiet"
        }

        fn create(&self, _params: &Value) -> Result<Box<dyn VoiceBackend>> {
            Ok(Box::new(Quiet(Arc::clone(&self.0))))
        }
    }

    /// An agent and a caller on this machine, whose phone answers what it is
    /// sent through `answer` (`None`: a message that is no control).
    pub(crate) struct OneCall {
        agent: Arc<IrohTransport>,
        key: IdentityKey,
        caller: IdentityKey,
        phone: idfon_core::transport::Node,
        /// The backend ran.
        ran: Arc<AtomicBool>,
    }

    impl OneCall {
        pub(crate) async fn new<F, Fut>(answer: F) -> Self
        where
            F: Fn(Option<LiveControl>) -> Fut + Clone + Send + Sync + 'static,
            Fut: Future<Output = AckStatus> + Send + 'static,
        {
            static SETUP: std::sync::Once = std::sync::Once::new();
            SETUP.call_once(|| {
                let records = std::env::temp_dir().join("idfon-voice-agent-tests");
                std::env::set_var("IDFON_VOICE_RECORDS_DIR", records);
                idfon_core::relay::test_without_relay();
            });
            let (key, caller) = (IdentityKey::generate(), IdentityKey::generate());
            let agent = IrohTransport::builder().identity(&key).bind().await.expect("agent");
            let phone = IrohTransport::builder()
                .identity(&caller)
                .spawn_with(move |message, _| {
                    let MessageContent::Text { text } = &message.content;
                    let answer = answer(LiveControl::decode(text));
                    async move {
                        Ok(MessageAck {
                            message_id: message.message_id,
                            status: answer.await,
                            levels: None,
                        })
                    }
                })
                .await
                .expect("phone");
            Self {
                agent: Arc::new(agent),
                key,
                caller,
                phone,
                ran: Arc::default(),
            }
        }

        /// What a backend gets for this call.
        pub(crate) fn media(&self, caller: mpsc::Receiver<Vec<i16>>) -> VoiceMedia {
            let endpoint = self.phone.transport().endpoint();
            let (out_tx, _) = mpsc::channel(4);
            let (peer_id, targets) = (self.caller.peer_id(), Targets::default());
            VoiceMedia {
                caller,
                caller_text: mpsc::unbounded_channel().1,
                deltas: mpsc::unbounded_channel().1,
                audio: AudioQueue::new(),
                stop: Arc::default(),
                profile: parse_audio_profile(None, None).unwrap(),
                bridge: TurnBridge::new(
                    "c1".into(),
                    peer_id.clone(),
                    endpoint.id().to_string(),
                    "voice-agent".into(),
                    None,
                    Arc::clone(&targets),
                    out_tx.clone(),
                ),
                platform: CallPlatform {
                    transport: Arc::clone(&self.agent),
                    key: self.key.clone(),
                    holder_endpoint_id: self.agent.endpoint().id().to_string(),
                    caller_addr: endpoint.addr(),
                    caller_peer_id: peer_id,
                    targets,
                    out_tx,
                },
            }
        }

        async fn control(&self, action: LiveAction, call_id: &str) -> Result<bool> {
            let mut control = LiveControl::new(action);
            control.call_id = Some(call_id.into());
            self.hand(control).await
        }

        async fn hand(&self, mut control: LiveControl) -> Result<bool> {
            let endpoint = self.phone.transport().endpoint();
            control.ticket = Some(format!("ilv1:{}/call", "a".repeat(52)));
            control.return_addr = Some(serde_json::to_string(&endpoint.addr()).unwrap());
            let (out_tx, _out) = mpsc::channel(4);
            let ctx = LiveCallContext {
                text: control.encode(),
                sender_peer_id: self.caller.peer_id(),
                sender_endpoint_id: endpoint.id().to_string(),
                conversation: None,
                holder_endpoint_id: self.agent.endpoint().id().to_string(),
                transport: Arc::clone(&self.agent),
                key: self.key.clone(),
                targets: Targets::default(),
                out_tx,
                // The caller's phone runs STT: no media of theirs to wait for.
                params: serde_json::json!({
                    "backend": "quiet",
                    "voice_route": { "mode": "server-cascade", "stt": "client", "tts": "server" },
                }),
            };
            let factory: Arc<dyn VoiceBackendFactory> = Arc::new(QuietFactory(Arc::clone(&self.ran)));
            handle_call(ctx, Some(control), HashMap::from([("quiet".to_owned(), factory)])).await
        }

        fn on_the_table(&self) -> bool {
            calls().lock().unwrap().contains_key(&self.caller.peer_id())
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_caller_who_lags_gets_the_newest_transcript_not_every_snapshot() {
        let got = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&got);
        let call = OneCall::new(move |_| {
            count.fetch_add(1, Ordering::Relaxed);
            async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                AckStatus::Accepted
            }
        })
        .await;
        let transcripts = Transcripts::new(&call.media(mpsc::channel(1).1).platform);
        for words in 1..=50 {
            transcripts.send(CallTranscript::agent("c1", "t1", &"word ".repeat(words), words == 50));
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
        let got = got.load(Ordering::Relaxed);
        assert!((1..=2).contains(&got), "sent {got} of 50");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hang_up_while_the_call_is_set_up_ends_it() {
        // The phone holds back its answer to the return start: that is the setup.
        let (seen_tx, mut seen) = mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let gate = Arc::clone(&release);
        let call = OneCall::new(move |control| {
            seen_tx.send(control.expect("a control").action).unwrap();
            let gate = Arc::clone(&gate);
            async move {
                let _ = gate.acquire().await;
                AckStatus::Accepted
            }
        })
        .await;
        let started = async {
            let started = call.control(LiveAction::Start, "c1").await;
            assert!(started.expect("start"), "taken, not a text turn");
        };
        let hung_up = async {
            assert_eq!(seen.recv().await, Some(LiveAction::Start));
            assert!(call.on_the_table());
            assert!(call.control(LiveAction::Stop, "c1").await.expect("stop"));
            assert!(!call.on_the_table());
            release.add_permits(8);
        };
        tokio::join!(started, hung_up);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!call.ran.load(Ordering::Relaxed), "the backend never runs");
        assert!(seen.try_recv().is_err(), "their own hang-up is not sent back to them");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_the_agent_ends_is_ended_for_the_caller() {
        let (seen_tx, mut seen) = mpsc::unbounded_channel();
        let call = OneCall::new(move |control| {
            seen_tx.send(control.expect("a control")).unwrap();
            std::future::ready(AckStatus::Accepted)
        })
        .await;
        assert!(call.control(LiveAction::Start, "c1").await.expect("start"));
        // The return start, then, as the backend returns at once, the stop.
        for action in [LiveAction::Start, LiveAction::Stop] {
            let control = tokio::time::timeout(Duration::from_secs(10), seen.recv()).await;
            let control = control.expect("in time").expect("a control");
            assert_eq!((control.action, control.call_id.as_deref()), (action, Some("c1")));
        }
        assert!(call.ran.load(Ordering::Relaxed));
        assert!(!call.on_the_table());
    }

    /// Neither build can share a call with the other's: the caller hears so,
    /// and the agent never starts.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_from_a_build_that_does_not_fit_is_answered_not_taken() {
        let (seen_tx, mut seen) = mpsc::unbounded_channel();
        let call = OneCall::new(move |control| {
            seen_tx.send(control.expect("a control")).unwrap();
            std::future::ready(AckStatus::Accepted)
        })
        .await;
        let mut invite = LiveControl::new(LiveAction::Start);
        invite.call_id = Some("c1".into());
        invite.levels = Some("9-9".into());
        assert!(call.hand(invite).await.expect("handled"));
        let answer = tokio::time::timeout(Duration::from_secs(10), seen.recv()).await;
        assert_eq!(answer.expect("in time"), Some(needs_update("c1".into())));
        assert!(!call.ran.load(Ordering::Relaxed) && !call.on_the_table());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_that_cannot_be_set_up_is_ended_for_the_caller() {
        let (seen_tx, mut seen) = mpsc::unbounded_channel();
        let call = OneCall::new(move |control| {
            let control = control.expect("a control");
            let status = match control.action {
                LiveAction::Start => AckStatus::Rejected(idfon_protocol::ApiError {
                    code: idfon_protocol::ErrorCode::InvalidRequest,
                    message: "no".into(),
                    retryable: false,
                    retry_after_ms: None,
                    next: Vec::new(),
                }),
                _ => AckStatus::Accepted,
            };
            seen_tx.send(control).unwrap();
            std::future::ready(status)
        })
        .await;
        call.control(LiveAction::Start, "c1")
            .await
            .expect_err("the return start is refused");
        let stop = loop {
            let control = tokio::time::timeout(Duration::from_secs(10), seen.recv()).await;
            let control = control.expect("a stop in time").expect("a control");
            if control.action == LiveAction::Stop {
                break control;
            }
        };
        assert_eq!(stop.call_id.as_deref(), Some("c1"));
        assert!(!call.on_the_table());
        assert!(!call.ran.load(Ordering::Relaxed));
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

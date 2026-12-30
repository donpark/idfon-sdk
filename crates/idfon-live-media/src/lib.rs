//! Shared MoQ media plumbing for live-call handlers.
//!
//! Extracted from the GPT-Live handler so a second handler (the cascade voice
//! agent) can reuse the transport without duplicating it: read a decoded
//! `IDFON-LIVE/1` invite, subscribe the caller's broadcast as 20 ms PCM frames,
//! publish the return leg, and sign the return-leg invite.
//!
//! Deliberately provider-neutral: this crate knows nothing about GPT-Live or
//! the voice engines. It is the media plane only.

use std::{
    collections::{BTreeSet, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, Context, Result};
use idfon_core::transport::{IrohTransport, MessageTransport};
use idfon_core::IdentityKey;
use idfon_protocol::live_control::{LiveAction, LiveControl};
use idfon_protocol::MessageContent;
use iroh::protocol::Router;
use iroh::{EndpointAddr, EndpointId};
use iroh_live::layout::LiveLayout;
use iroh_live::media::{AudioFormat, AudioSource, LocalBroadcast, SubscriptionExt as _};
/// The broadcast ticket an `IDFON-LIVE/1` invite carries (`ilv1:...`, a peer
/// plus its broadcast path). Kept under the old name for callers.
pub use iroh_live::BroadcastTicket as LiveTicket;
use iroh_live::Node;
use moq_audio::{encode::Codec as AudioCodec, Format, Frame as AudioFrame};
use tokio::sync::mpsc;

/// 20 ms of 24 kHz mono PCM — the call plane's frame.
pub const CHUNK_SAMPLES: usize = 480;
/// Frame duration in milliseconds.
pub const CHUNK_MS: u64 = 20;
/// 500 ms at 24 kHz — the caller-input queue bound.
pub const MAX_INPUT_BUFFER: usize = 12_000;
/// 5 minutes at 24 kHz; drop oldest past this. A provider synthesizes a reply
/// several times faster than it plays, so a bound near a reply's length cut
/// the start off long ones. A barge-in empties the queue ([`AudioQueue::clear`]).
const MAX_QUEUE_SAMPLES: usize = 5 * 60 * 24_000;

/// Caller audio codec/rate advertised on the invite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioProfile {
    pub codec: AudioCodec,
    pub sample_rate: u32,
}

impl Default for AudioProfile {
    fn default() -> Self {
        Self {
            codec: AudioCodec::Opus,
            sample_rate: 48_000,
        }
    }
}

/// Parse the `audio_codec`/`audio_sample_rate` fields; absent = the legacy
/// Opus/48 kHz default.
pub fn parse_audio_profile(codec: Option<&str>, sample_rate: Option<u32>) -> Result<AudioProfile> {
    match (codec, sample_rate) {
        (None, None) => Ok(AudioProfile::default()),
        (Some("opus"), Some(48_000)) => Ok(AudioProfile {
            codec: AudioCodec::Opus,
            sample_rate: 48_000,
        }),
        // Opus on the 24 kHz agent plane: the caller's per-contact choice
        // (docs/voice-agent-modes.md). Same rate the programme/TTS queue
        // produces, so nothing has to resample.
        (Some("opus"), Some(24_000)) => Ok(AudioProfile {
            codec: AudioCodec::Opus,
            sample_rate: 24_000,
        }),
        (Some("pcm"), Some(24_000)) => Ok(AudioProfile {
            codec: AudioCodec::Pcm,
            sample_rate: 24_000,
        }),
        // LiquidCodec needs a registered
        // implementation; a holder without one refuses the call up front.
        (Some("liquid"), Some(24_000)) => {
            anyhow::ensure!(
                moq_audio::external::liquid_available(),
                "liquid caller audio needs a LiquidCodec implementation, and this holder has none"
            );
            Ok(AudioProfile {
                codec: AudioCodec::Liquid,
                sample_rate: 24_000,
            })
        }
        _ => {
            anyhow::bail!("unsupported caller audio profile: codec={codec:?} rate={sample_rate:?}")
        }
    }
}

/// The media ticket on a decoded control, when it is a valid one.
pub fn control_ticket(control: &LiveControl) -> Option<LiveTicket> {
    control.ticket.as_deref()?.parse().ok()
}

/// The sender's message endpoint (`return_addr`), when it is a valid address.
pub fn control_return_addr(control: &LiveControl) -> Option<EndpointAddr> {
    serde_json::from_str(control.return_addr.as_deref()?).ok()
}

/// Bounded, thread-safe PCM hand-off into the return-leg encoder.
#[derive(Clone, Default)]
pub struct AudioQueue {
    // carried-state: scope=leg, ends=CallSession::start makes a new queue per return leg and it drops with the session after shutdown; clear() empties it on barge-in
    samples: Arc<Mutex<VecDeque<i16>>>,
    trailing_byte: Arc<Mutex<Option<u8>>>,
}

impl AudioQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append s16le bytes (odd byte carried across calls).
    pub fn push_bytes(&self, bytes: &[u8]) {
        let Ok(mut samples) = self.samples.lock() else {
            return;
        };
        let mut trailing = self.trailing_byte.lock().map(|mut t| t.take()).unwrap_or(None);
        let mut offset = 0;
        if let Some(previous) = trailing.take() {
            if let Some(&first) = bytes.first() {
                samples.push_back(i16::from_le_bytes([previous, first]));
                offset = 1;
            } else {
                trailing = Some(previous);
            }
        }
        while offset + 1 < bytes.len() {
            samples.push_back(i16::from_le_bytes([bytes[offset], bytes[offset + 1]]));
            offset += 2;
        }
        if offset < bytes.len() {
            trailing = Some(bytes[offset]);
        }
        if let Ok(mut guard) = self.trailing_byte.lock() {
            *guard = trailing;
        }
        while samples.len() > MAX_QUEUE_SAMPLES {
            samples.pop_front();
        }
    }

    /// Append interleaved s16 samples.
    pub fn push_samples(&self, pcm: &[i16]) {
        let Ok(mut samples) = self.samples.lock() else {
            return;
        };
        samples.extend(pcm.iter().copied());
        while samples.len() > MAX_QUEUE_SAMPLES {
            samples.pop_front();
        }
    }

    /// Drop everything still queued (barge-in: stop playback now).
    pub fn clear(&self) {
        if let Ok(mut samples) = self.samples.lock() {
            samples.clear();
        }
        if let Ok(mut trailing) = self.trailing_byte.lock() {
            *trailing = None;
        }
    }

    /// Whether the return-leg queue has drained (playback finished).
    pub fn is_empty(&self) -> bool {
        self.samples.lock().map(|samples| samples.is_empty()).unwrap_or(true)
    }

    /// Samples waiting for the encoder; a source tops up against this rather
    /// than a wall clock, so it cannot drift from the publisher's cadence.
    pub fn queued_samples(&self) -> usize {
        self.samples.lock().map(|samples| samples.len()).unwrap_or(0)
    }

    /// Take the next `output.len()` samples, zero-padding a shortfall (the
    /// publisher's read). Returns how many were missing.
    pub fn fill(&self, output: &mut [i16]) -> usize {
        let Ok(mut samples) = self.samples.lock() else {
            output.fill(0);
            return output.len();
        };
        fill_audio_frame(&mut samples, output)
    }
}

/// Fill `output` from the queue, zero-padding the shortfall. Returns missing.
pub fn fill_audio_frame(queue: &mut VecDeque<i16>, output: &mut [i16]) -> usize {
    let available = queue.len().min(output.len());
    for sample in &mut output[..available] {
        *sample = queue.pop_front().unwrap_or(0);
    }
    output[available..].fill(0);
    output.len() - available
}

/// One active call's media: the published return leg plus its stop flag.
pub struct CallSession {
    pub stop: Arc<AtomicBool>,
    pub audio: AudioQueue,
    pub own_ticket: String,
    node: Node,
    router: Router,
    publisher: tokio::task::JoinHandle<()>,
}

/// The return leg's start control: the holder's answer (`return=1`) to call
/// `call_id`, naming its leg and audio profile, on top of what the backend
/// reports in `answer` (the stream backend's on-demand `position`/`duration`,
/// see `docs/live-radio.md`).
pub fn return_start(call_id: &str, own_ticket: &str, profile: AudioProfile, mut answer: LiveControl) -> LiveControl {
    answer.action = LiveAction::Start;
    answer.call_id = Some(call_id.to_owned());
    answer.ticket = Some(own_ticket.to_owned());
    answer.is_return = true;
    answer.audio_codec = Some(profile.codec.to_string());
    answer.audio_sample_rate = Some(profile.sample_rate);
    answer.levels = Some(idfon_protocol::level::Levels::ours().line());
    answer
}

/// Signs `control` as the holder and sends it to the caller, trying up to
/// `tries` times a second apart.
pub async fn send_control(
    transport: &IrohTransport,
    key: &IdentityKey,
    holder_endpoint_id: &str,
    caller_addr: &EndpointAddr,
    caller_peer_id: &str,
    control: &LiveControl,
    tries: u32,
) -> Result<()> {
    let label = if control.is_return {
        "return"
    } else {
        control.action.as_str()
    };
    let nonce = rand_suffix();
    let envelope = idfon_core::sign_message(
        key,
        holder_endpoint_id.to_string(),
        format!("eve_call_{label}_{nonce}"),
        MessageContent::Text { text: control.encode() },
        format!("eve-call-{caller_peer_id}-{label}-{nonce}"),
        None,
    )
    .with_context(|| format!("sign {label} control"))?;
    for attempt in 1..=tries {
        match transport.send(caller_addr, &envelope).await {
            Ok(_) => return Ok(()),
            Err(error) if attempt < tries => {
                eprintln!("[live-media] {label} control send retry {attempt}: {error}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(error) => {
                return Err(anyhow!("{label} control never acknowledged: {error}"));
            }
        }
    }
    anyhow::bail!("{label} control not sent")
}

/// A call endpoint: idfon's relay selection (docs/relay-config.md, so a
/// relay-only or self-hosted setup holds) and hybrid post-quantum key
/// exchange, both from `idfon_core::relay::endpoint_builder` (an idfon-core
/// security invariant), with iroh-live's media congestion control. Never
/// iroh-live's `EndpointConfig`: its preset picks `ring`, which is X25519 only.
pub async fn bind_call_endpoint() -> Result<iroh::Endpoint> {
    idfon_core::relay::endpoint_builder()?
        .transport_config(iroh_live::Congestion::default().transport_config())
        .bind()
        .await
        .context("call endpoint")
}

/// Publishes a call broadcast that only `members` may subscribe to, under
/// `prefix` plus a random suffix; returns the name. `LiveLayout::publish`
/// would offer it to every peer the layout admits (idfon-core security
/// invariant: call media is visible to call members only).
fn publish_call(
    node: &Node,
    layout: &LiveLayout,
    prefix: &str,
    members: BTreeSet<EndpointId>,
) -> Result<(String, LocalBroadcast)> {
    let name = format!("{prefix}-{:016x}", rand::random::<u64>());
    let (_publication, broadcast) = node
        .publish_with(
            layout.path(node.id(), &name)?,
            iroh_live::Audience::Peers(n0_watcher::Watchable::new(members)),
            |producer| LocalBroadcast::try_from(producer.clone()),
        )
        .context("publish call broadcast")?;
    Ok((name, broadcast))
}

impl CallSession {
    /// Publish the return leg of call `call_id`, sign the return-leg invite,
    /// and send it to the caller. The `Live` handle is kept alive for the whole call (dropping it
    /// early kills subscriber sessions). `stop` ends the leg; the caller of this
    /// function keeps it too. `answer` is the backend's part of the
    /// return start ([`return_start`]). Only `caller_media` (the endpoint behind the
    /// caller's own ticket, which subscribes from that same session) may
    /// subscribe to the return leg.
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        call_id: &str,
        caller_addr: &EndpointAddr,
        caller_media: EndpointId,
        caller_peer_id: &str,
        holder_endpoint_id: &str,
        transport: &IrohTransport,
        key: &IdentityKey,
        profile: AudioProfile,
        broadcast_name: &str,
        answer: LiveControl,
        stop: Arc<AtomicBool>,
    ) -> Result<Self> {
        let session = Self::open(caller_media, profile, broadcast_name, stop).await?;
        let answer = return_start(call_id, &session.own_ticket, profile, answer);
        if let Err(error) = send_control(
            transport,
            key,
            holder_endpoint_id,
            caller_addr,
            caller_peer_id,
            &answer,
            4,
        )
        .await
        {
            session.shutdown().await;
            return Err(error);
        }
        Ok(session)
    }

    /// The call's media without its answer: the endpoint, and the return leg
    /// published on it for `caller_media`.
    async fn open(
        caller_media: EndpointId,
        profile: AudioProfile,
        broadcast_name: &str,
        stop: Arc<AtomicBool>,
    ) -> Result<Self> {
        let endpoint = bind_call_endpoint().await?;
        let layout = LiveLayout::default();
        let node = Node::new(endpoint.clone(), layout.config());
        let router = node.mount(Router::builder(endpoint)).spawn();
        let (broadcast_name, broadcast) = publish_call(&node, &layout, broadcast_name, BTreeSet::from([caller_media]))?;
        let own_ticket = layout
            .ticket(node.id(), &broadcast_name)
            .context("call ticket")?
            .to_string();
        let audio = AudioQueue::new();
        let publisher = tokio::spawn(publish_audio(broadcast, audio.clone(), Arc::clone(&stop), profile));
        Ok(Self {
            stop,
            audio,
            own_ticket,
            node,
            router,
            publisher,
        })
    }

    /// Subscribe the caller's broadcast and emit paced 20 ms PCM frames.
    ///
    /// Listens from the return leg's endpoint, never another one: the caller
    /// lets in only the members it listens to, and that endpoint is the one
    /// the answer named. The first attempts can come before the caller has
    /// taken the answer, so each one waits.
    ///
    /// The returned receiver yields `Vec<i16>` frames (24 kHz mono). The task
    /// ends when the receiver drops or the call's `stop` is set.
    pub async fn subscribe_caller(
        &self,
        ticket: &LiveTicket,
        expected_profile: AudioProfile,
    ) -> Result<mpsc::Receiver<Vec<i16>>> {
        subscribe_caller(&self.node, ticket, expected_profile, Arc::clone(&self.stop)).await
    }

    /// Stop the call: signal the publisher, wait for it, then shut the node
    /// and its endpoint down.
    pub async fn shutdown(self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.publisher.await;
        let _ = self.router.shutdown().await;
    }
}

/// [`CallSession::subscribe_caller`], on its `node`.
async fn subscribe_caller(
    node: &Node,
    ticket: &LiveTicket,
    expected_profile: AudioProfile,
    stop: Arc<AtomicBool>,
) -> Result<mpsc::Receiver<Vec<i16>>> {
    let mut sub = None;
    for attempt in 0..6 {
        if stop.load(Ordering::Relaxed) {
            anyhow::bail!("call stopped before subscribe");
        }
        match tokio::time::timeout(Duration::from_secs(8), node.subscribe_ticket(ticket)).await {
            Ok(Ok(subscription)) => {
                sub = Some(subscription);
                break;
            }
            Ok(Err(error)) => {
                eprintln!("[live-media] caller subscribe retry {attempt}: {error:#}");
            }
            Err(_) => {
                eprintln!("[live-media] caller subscribe retry {attempt}: timed out");
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let Some(subscription) = sub else {
        anyhow::bail!("caller broadcast never announced");
    };
    let catalog = subscription
        .remote_broadcast()
        .catalog_within(Duration::from_secs(10))
        .await
        .map_err(|error| anyhow!("caller catalog: {error}"))?;
    // A caller may publish its codec plus an alternate (audio renditions):
    // take the one the invite names, else the best ranked.
    let (name, config) = catalog
        .audio
        .ranked()
        .find(|(_, config)| {
            parse_audio_profile(Some(&config.codec.to_string()), Some(config.sample_rate))
                .is_ok_and(|profile| profile == expected_profile)
        })
        .or_else(|| catalog.audio.ranked().next())
        .ok_or_else(|| anyhow!("caller broadcast has no audio track"))?;
    let (name, config) = (name.clone(), config.clone());
    let actual_profile = parse_audio_profile(Some(&config.codec.to_string()), Some(config.sample_rate))?;
    anyhow::ensure!(
        actual_profile == expected_profile,
        "caller invite requested {expected_profile:?}, but media catalog advertises {actual_profile:?}"
    );
    let mut decode = moq_audio::decode::Options::default();
    decode.output.format = Format::S16;
    decode.output.sample_rate = Some(24_000);
    decode.output.layout = Some(moq_audio::Layout::Mono);
    // A superseded group older than 100 ms is skipped (the old `max_age`).
    decode.delay.max = Some(Duration::from_millis(100));
    // Live playout rebuilds a lost packet from the next one's in-band FEC copy
    // (or DRED), concealing what neither covers; recordings and downloads must
    // show holes as-is.
    decode.recover = Some(true);
    let mut consumer = moq_audio::decode::Consumer::new(&subscription.broadcast(), &config, &name, decode).await?;
    let (frame_tx, frame_rx) = mpsc::channel(8);
    tokio::spawn(async move {
        let mut pacer = CallerPacer::new();
        let read_stop = Arc::clone(&stop);
        let mut raw = {
            let (raw_tx, raw_rx) = mpsc::channel(8);
            tokio::spawn(async move {
                while !read_stop.load(Ordering::Relaxed) {
                    match consumer.read().await {
                        Ok(Some(moq_audio::decode::Read::Frame(frame))) => {
                            if raw_tx.send(Ok(frame)).await.is_err() {
                                break;
                            }
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            let _ = raw_tx.send(Err("caller track ended".into())).await;
                            break;
                        }
                        Err(error) => {
                            let _ = raw_tx.send(Err(error.to_string())).await;
                            break;
                        }
                    }
                }
            });
            raw_rx
        };
        let mut tick = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_millis(CHUNK_MS),
            Duration::from_millis(CHUNK_MS),
        );
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if stop.load(Ordering::Relaxed) { break; }
                    let mut pcm = vec![0i16; CHUNK_SAMPLES];
                    let _ = pacer.tick(&mut pcm);
                    if frame_tx.send(pcm).await.is_err() { break; }
                }
                item = raw.recv() => {
                    match item {
                        Some(Ok(frame)) => {
                            let samples: Vec<i16> = frame.data
                                .as_chunks::<2>()
                                .0
                                .iter()
                                .map(|pair| i16::from_le_bytes(*pair))
                                .collect();
                            pacer.accept_frame(frame.timestamp.as_micros().unwrap_or(0) as i128, &samples);
                        }
                        Some(Err(_)) | None => break,
                    }
                }
            }
        }
        drop(subscription);
    });
    Ok(frame_rx)
}

/// Caller-audio pacing: consume one 20 ms frame per tick, account arriving
/// frames against their pts timeline (gap-fill, late-drop, overflow trim).
pub struct CallerPacer {
    pub input: VecDeque<i16>,
    pub sent_samples: u64,
    pub dropped_samples: u64,
    origin_pts_us: Option<i128>,
}

impl Default for CallerPacer {
    fn default() -> Self {
        Self::new()
    }
}

impl CallerPacer {
    pub fn new() -> Self {
        Self {
            input: VecDeque::with_capacity(MAX_INPUT_BUFFER),
            sent_samples: 0,
            dropped_samples: 0,
            origin_pts_us: None,
        }
    }

    /// Consume one 20 ms frame; returns (queue_samples, missing_samples).
    pub fn tick(&mut self, pcm: &mut [i16]) -> (usize, usize) {
        let missing = fill_audio_frame(&mut self.input, pcm);
        self.sent_samples += CHUNK_SAMPLES as u64;
        (self.input.len(), missing)
    }

    pub fn accept_frame(&mut self, pts_us: i128, data: &[i16]) -> u64 {
        let cursor = self.sent_samples + self.dropped_samples + self.input.len() as u64;
        let origin = *self
            .origin_pts_us
            .get_or_insert_with(|| pts_us - (cursor * 1_000_000 / 24_000) as i128);
        let mut target = ((pts_us - origin).max(0) as u64 * 24_000) / 1_000_000;
        if self.input.is_empty() && cursor > target {
            self.origin_pts_us = Some(pts_us - (cursor * 1_000_000 / 24_000) as i128);
            target = cursor;
        }
        let media_silence = target.saturating_sub(cursor);
        if media_silence > 0 {
            if media_silence > MAX_INPUT_BUFFER as u64 {
                self.dropped_samples += media_silence - MAX_INPUT_BUFFER as u64;
            }
            self.input.extend(std::iter::repeat_n(
                0i16,
                media_silence.min(MAX_INPUT_BUFFER as u64) as usize,
            ));
        }
        let cursor_after_gap = self.sent_samples + self.dropped_samples + self.input.len() as u64;
        let late_samples = cursor_after_gap.saturating_sub(target).min(data.len() as u64);
        self.input.extend(data.iter().skip(late_samples as usize).copied());
        while self.input.len() > MAX_INPUT_BUFFER {
            self.input.pop_front();
            self.dropped_samples += 1;
        }
        late_samples
    }
}

/// Publishes one 20 ms frame per clock tick; underflow is silence.
pub async fn publish_audio(broadcast: LocalBroadcast, audio: AudioQueue, stop: Arc<AtomicBool>, profile: AudioProfile) {
    let (sender, source) = AudioSource::push(AudioFormat {
        sample_rate: 24_000,
        layout: moq_audio::Layout::Mono,
    });
    let mut config = moq_audio::encode::Config::new(profile.sample_rate, moq_audio::Layout::Mono);
    config.codec = profile.codec;
    // Voice: Opus as VoIP with discontinuous transmission; the producer sends
    // nothing while the talker is silent (the old `dtx` knob).
    if profile.codec == AudioCodec::Opus {
        config.kind = Some(moq_audio::encode::Kind::Voice);
    }
    if profile.codec == AudioCodec::Liquid {
        config.frame_duration = std::time::Duration::from_millis(80);
    }
    // In-band FEC: the frame after a hole carries a copy of this one.
    config.fec = profile.codec == AudioCodec::Opus;
    // Deep redundancy, off unless an operator asks for it (`IDFON_DRED_MS`).
    // The DRED cover is not published in the catalog; the subscriber's
    // recovering decode uses whatever the next packet carries. Below ~48 kbps
    // libopus drops DRED outright, so pair a long cover with a bitrate that
    // affords it.
    config.dred = (profile.codec == AudioCodec::Opus)
        .then(|| {
            std::env::var("IDFON_DRED_MS")
                .ok()
                .and_then(|value| value.trim().parse::<u64>().ok())
        })
        .flatten()
        .map(|ms| std::time::Duration::from_millis(ms.clamp(80, 1_000)));
    // One 20 ms frame per moq group, as idfon-core's call tracks
    // (`idfon_media::live::AUDIO_GROUP_SPAN`): a loss stalls only the rest of
    // its group. moq-audio's default is 100 ms since moq-dev/moq#9561.
    let encoding = iroh_live::media::AudioEncoding::from(config).with_group_span(std::time::Duration::from_millis(20));
    if let Err(error) = broadcast.set_audio(source, encoding) {
        eprintln!("[live-media] return-leg audio refused: {error:#}");
        return;
    }
    let mut tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_millis(CHUNK_MS),
        Duration::from_millis(CHUNK_MS),
    );
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut pts = 0u64;
    let mut last_tick: Option<std::time::Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        tick.tick().await;
        let mut data = vec![0i16; CHUNK_SAMPLES];
        let _missing = audio.fill(&mut data);
        let now = std::time::Instant::now();
        let tick_gap_us = last_tick
            .map(|last| now.duration_since(last).as_micros())
            .unwrap_or(CHUNK_MS as u128 * 1_000);
        last_tick = Some(now);
        let mut bytes = Vec::with_capacity(CHUNK_SAMPLES * 4);
        for sample in data {
            bytes.extend_from_slice(&(f32::from(sample) / 32768.0).to_le_bytes());
        }
        let Ok(timestamp) = moq_net::Timestamp::from_micros(pts) else {
            break;
        };
        if sender
            .push(AudioFrame::new(timestamp, bytes::Bytes::from(bytes)))
            .is_err()
        {
            break;
        }
        pts += if tick_gap_us > 30_000 {
            tick_gap_us as u64
        } else {
            CHUNK_MS * 1_000
        };
    }
    drop(broadcast);
}

/// Eight hex digits from the sub-second clock; call-id suffix, not a secret.
pub fn rand_suffix() -> String {
    // carried-state: scope=process, ends=process exit; it only keeps call-id suffixes distinct and steers nothing
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("{nanos:08x}{:x}", COUNTER.fetch_add(1, Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Direct on loopback: tests never use a public relay. The relay
    /// selection is per process; every test that binds an endpoint sets it.
    fn no_relay() {
        idfon_core::relay::set_parameter_override(idfon_core::relay::RelayConfig::disabled());
    }

    /// A peer's address over loopback, so the tests need no relay or network.
    fn loopback(endpoint: &iroh::Endpoint) -> EndpointAddr {
        let port = endpoint.bound_sockets()[0].port();
        EndpointAddr::new(endpoint.id()).with_ip_addr((std::net::Ipv4Addr::LOCALHOST, port).into())
    }

    /// A port another device could reach has the macOS firewall ask about each
    /// new test binary. Fails if `.cargo/config.toml` loses its setting.
    #[tokio::test]
    async fn a_tests_endpoint_is_reachable_from_this_mac_only() {
        no_relay();
        let sockets = bind_call_endpoint().await.expect("endpoint").bound_sockets();
        assert!(!sockets.is_empty());
        assert!(sockets.iter().all(|socket| socket.ip().is_loopback()), "{sockets:?}");
    }

    /// idfon-core security invariant: every endpoint negotiates hybrid
    /// post-quantum key exchange. iroh-live's `EndpointConfig` (the agent's
    /// call endpoint until 2026-12-01) picks `ring`, which is X25519 only.
    #[tokio::test]
    async fn call_endpoints_negotiate_hybrid_post_quantum() {
        no_relay();
        const ALPN: &[u8] = b"idfon-test/pq/0";
        let server = bind_call_endpoint().await.expect("server");
        server.set_alpns(vec![ALPN.to_vec()]);
        let client = bind_call_endpoint().await.expect("client");
        let accept = async { server.accept().await.expect("incoming").await.expect("accepted") };
        let (dialed, accepted) = tokio::join!(client.connect(loopback(&server), ALPN), accept);
        let group = |conn: &iroh::endpoint::Connection| {
            conn.handshake_data()?
                .downcast::<noq_proto::crypto::rustls::HandshakeData>()
                .ok()?
                .negotiated_key_exchange_group
        };
        let hybrid = Some(rustls::NamedGroup::X25519MLKEM768);
        assert_eq!(group(&dialed.expect("connected")), hybrid, "the caller side is hybrid");
        assert_eq!(group(&accepted), hybrid, "the agent side is hybrid");
    }

    /// idfon-core security invariant: call media is visible to call members
    /// only. The layout grants every peer, so the agent's return leg must name
    /// its audience: the caller's media endpoint, and nobody else.
    #[tokio::test]
    async fn only_the_caller_can_subscribe_to_the_agent_call() {
        no_relay();
        let agent = bind_call_endpoint().await.expect("agent");
        let layout = LiveLayout::default();
        let node = Node::new(agent.clone(), layout.config());
        let _router = node.mount(Router::builder(agent.clone())).spawn();
        let listener = || async {
            let endpoint = bind_call_endpoint().await.expect("listener");
            Node::new(endpoint.clone(), LiveLayout::default().config())
        };
        let (caller, stranger) = (listener().await, listener().await);
        let (name, broadcast) = publish_call(&node, &layout, "voice", BTreeSet::from([caller.id()])).expect("publish");
        assert!(
            name.starts_with("voice-") && name.len() == "voice-".len() + 16,
            "random name: {name}"
        );
        let other = publish_call(&node, &layout, "voice", BTreeSet::new())
            .expect("publish")
            .0;
        assert_ne!(name, other, "every call gets its own name");
        let audio = AudioQueue::new();
        let stop = Arc::new(AtomicBool::new(false));
        let publisher = tokio::spawn(publish_audio(
            broadcast,
            audio,
            Arc::clone(&stop),
            AudioProfile::default(),
        ));
        let path = layout.path(node.id(), &name).expect("path");
        let addr = loopback(&agent);
        let subscribe = |listener: Node, wait: u64| {
            let (path, addr) = (path.clone(), addr.clone());
            async move {
                let _session = listener.connect(addr.clone()).await.expect("dial the agent");
                tokio::time::timeout(
                    Duration::from_secs(wait),
                    listener.subscribe(path, iroh_live::Reach::Direct(addr.id)),
                )
                .await
            }
        };
        assert!(
            subscribe(stranger, 3).await.is_err(),
            "a peer outside the call must not see the return leg"
        );
        subscribe(caller, 15)
            .await
            .expect("the caller sees the return leg")
            .expect("subscribe");
        stop.store(true, Ordering::Relaxed);
        let _ = publisher.await;
    }

    /// A phone shows its side of the call to the endpoint the answer's ticket
    /// names and to no other, so the agent must listen from that one: from any
    /// other it gets a session and never sees the broadcast.
    #[tokio::test]
    async fn the_agent_hears_a_caller_that_lets_in_only_the_return_leg() {
        no_relay();
        let caller = bind_call_endpoint().await.expect("caller");
        let layout = LiveLayout::default();
        let node = Node::new(caller.clone(), layout.config());
        let _router = node.mount(Router::builder(caller)).spawn();
        let profile = AudioProfile::default();
        let session = CallSession::open(node.id(), profile, "voice", Arc::new(AtomicBool::new(false)))
            .await
            .expect("open");
        let answer: LiveTicket = session.own_ticket.parse().expect("ticket");
        let (name, broadcast) =
            publish_call(&node, &layout, "caller", BTreeSet::from([answer.peer()])).expect("publish");
        let caller_stop = Arc::new(AtomicBool::new(false));
        let publisher = tokio::spawn(publish_audio(
            broadcast,
            AudioQueue::new(),
            Arc::clone(&caller_stop),
            profile,
        ));
        // The caller dials the answer's ticket, as a phone does, and the agent
        // listens over that session: its ticket for the caller has no address.
        let _session = node
            .connect(loopback(session.router.endpoint()))
            .await
            .expect("dial the agent");
        let ticket = layout.ticket(node.id(), &name).expect("ticket");
        let mut heard = session.subscribe_caller(&ticket, profile).await.expect("subscribe");
        assert_eq!(heard.recv().await.expect("a frame").len(), CHUNK_SAMPLES);
        session.shutdown().await;
        caller_stop.store(true, Ordering::Relaxed);
        let _ = publisher.await;
    }

    #[test]
    fn profile_parsing_legacy_and_pcm() {
        assert_eq!(parse_audio_profile(None, None).unwrap(), AudioProfile::default());
        assert_eq!(
            parse_audio_profile(Some("pcm"), Some(24_000)).unwrap().codec,
            AudioCodec::Pcm
        );
        assert!(parse_audio_profile(Some("pcm"), Some(48_000)).is_err());
    }

    #[test]
    fn invite_fields_feed_the_audio_profile() {
        let opus =
            LiveControl::decode("IDFON-LIVE/1\naction=start\nticket=abc\naudio_codec=opus\naudio_sample_rate=24000")
                .expect("opus 24k invite");
        assert_eq!(
            parse_audio_profile(opus.audio_codec.as_deref(), opus.audio_sample_rate).expect("agent-plane opus"),
            AudioProfile {
                codec: AudioCodec::Opus,
                sample_rate: 24_000,
            }
        );
        // An invalid ticket or address reads as absent, never as a failure.
        assert!(control_ticket(&opus).is_none());
        assert!(control_return_addr(&opus).is_none());
    }

    #[test]
    fn a_reply_synthesized_ahead_plays_from_its_start() {
        // A minute of speech, all of it there before the first frame plays.
        let queue = AudioQueue::new();
        let mut frame = [0i16; CHUNK_SAMPLES];
        for second in 1..=60 {
            queue.push_samples(&[second; 24_000]);
        }
        assert_eq!(queue.fill(&mut frame), 0);
        assert_eq!(frame, [1; CHUNK_SAMPLES]);
        assert_eq!(queue.queued_samples(), 60 * 24_000 - CHUNK_SAMPLES);
        // Bounded all the same: the oldest goes first.
        for _ in 0..5 {
            queue.push_samples(&vec![2; 60 * 24_000]);
        }
        assert_eq!(queue.queued_samples(), MAX_QUEUE_SAMPLES);
        queue.clear();
        assert!(queue.is_empty());
    }

    #[test]
    fn return_addr_is_an_endpoint_address() {
        let id: EndpointId = "508fd877b2d8e41b3d70100d0bdecd275fbd7e09f63f6c41dba5c327c791b188"
            .parse()
            .unwrap();
        let mut invite = LiveControl::new(LiveAction::Start);
        invite.return_addr = Some(serde_json::to_string(&EndpointAddr::new(id)).unwrap());
        let decoded = LiveControl::decode(&invite.encode()).expect("start");
        assert_eq!(control_return_addr(&decoded).map(|addr| addr.id), Some(id));
        invite.return_addr = Some("not json".into());
        assert!(control_return_addr(&invite).is_none());
    }

    #[test]
    fn return_start_names_the_leg_and_keeps_backend_fields() {
        let profile = AudioProfile {
            codec: AudioCodec::Pcm,
            sample_rate: 24_000,
        };
        let plain =
            "IDFON-LIVE/1\naction=start\ncall_id=c1\nticket=ilv1:t\nreturn=1\naudio_codec=pcm\naudio_sample_rate=24000";
        let levels = format!("levels={}", idfon_protocol::level::Levels::ours().line());
        assert_eq!(
            return_start("c1", "ilv1:t", profile, LiveControl::default()).encode(),
            format!("{plain}\n{levels}")
        );
        let on_demand = LiveControl {
            position: Some(754.24),
            duration: Some(1800.0),
            ..LiveControl::default()
        };
        let resumed = return_start("c1", "ilv1:t", profile, on_demand).encode();
        assert_eq!(resumed, format!("{plain}\nposition=754.2\nduration=1800.0\n{levels}"));
    }

    #[test]
    fn audio_queue_carries_odd_bytes_and_caps() {
        let queue = AudioQueue::new();
        // A trailing odd byte is held until the next push completes the sample.
        queue.push_bytes(&[1, 0, 2]);
        queue.push_bytes(&[0, 3, 0]);
        let mut out = [0i16; 3];
        assert_eq!(queue.fill(&mut out), 0);
        assert_eq!(out, [1, 2, 3]);
    }
}

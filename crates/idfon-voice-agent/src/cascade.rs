//! Cascade backend: caller audio → STT → agent turn → TTS → return audio.
//!
//! The engine is built from the voice agent's `engine` config via
//! [`idfon_voice::providers::build_engine`] (any OpenAI-compatible provider, or
//! a split such as Deepgram STT + ElevenLabs TTS). It sits behind the
//! [`VoiceBackend`] seam, so swapping providers changes nothing above.
//!
//! TTS streams two ways: agent-output deltas arrive on `media.deltas` and are
//! fed to `StreamingSpeaker` (envelope strip, clause batching, retry dedupe);
//! and providers that support it push synthesized audio straight to an
//! [`AudioSink`] as they produce it (`tts_with_sink`). Batch providers return
//! chunks, which are routed through the same sink.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use idfon_voice::{
    is_cancellable, normalize_for_speech, AudioFormat, AudioSink, EchoSuppressor, EndpointEvent, Endpointer,
    MessageDelta, PcmChunk, StreamingSpeaker, SttSession, VoiceEngine,
};
use serde_json::Value;
use tokio::time::MissedTickBehavior;

use crate::metrics::TurnMetrics;
use crate::{
    speak_text, speak_text_partial, BackendFuture, Transcripts, VoiceBackend, VoiceBackendFactory, VoiceMedia,
};
use idfon_protocol::CallTranscript;

/// Cascade: STT the caller, run a normal agent turn, TTS the reply.
pub struct CascadeBackend {
    engine: Arc<dyn VoiceEngine>,
    provider: String,
    format: AudioFormat,
    /// Who runs each half (hybrid `voice_route`): `false` = caller on-device.
    stt_server: bool,
    tts_server: bool,
}

impl VoiceBackend for CascadeBackend {
    fn name(&self) -> &str {
        "cascade"
    }

    fn run(&mut self, media: VoiceMedia) -> BackendFuture<'_> {
        Box::pin(self.run_loop(media))
    }
}

impl CascadeBackend {
    async fn run_loop(&mut self, mut media: VoiceMedia) -> Result<()> {
        let format = self.format;
        let stt_server = self.stt_server;
        let tts_server = self.tts_server;
        let mut ears = if stt_server {
            Some(Ears::new(Arc::clone(&self.engine), format)?)
        } else {
            None
        };
        let mut unspoken = 0u32; // replies in a row that couldn't be said
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

        let mut pending: Option<(u64, u64)> = None; // (stt_ms, caller_audio_ms)
        let mut caller_frames = 0u64;

        // Every synthesized chunk goes through one sink: batch adapters return
        // chunks we forward, streaming adapters call the sink as audio arrives.
        let first_ms = Arc::new(AtomicU64::new(0));
        let audio_ms = Arc::new(AtomicU64::new(0));
        let reply_started = Arc::new(Mutex::new(Instant::now()));
        let sink: AudioSink = {
            let queue = media.audio.clone();
            let first = Arc::clone(&first_ms);
            let audio = Arc::clone(&audio_ms);
            let started = Arc::clone(&reply_started);
            Arc::new(move |chunk: PcmChunk| {
                let elapsed = started
                    .lock()
                    .map(|started| started.elapsed().as_millis() as u64)
                    .unwrap_or(0);
                let _ = first.compare_exchange(0, elapsed.max(1), Ordering::Relaxed, Ordering::Relaxed);
                audio.fetch_add(samples_ms(&chunk, format), Ordering::Relaxed);
                queue.push_samples(&chunk.samples);
            })
        };
        // F6 barge-in state: the counter-based controller, the echo filter over
        // the text being spoken, the turn currently playing, and the turns a
        // barge-in cancelled (their remaining deltas are dropped).
        let mut speaking = false;
        let mut echo = EchoSuppressor::new();
        let mut played_text = String::new();
        let mut current_turn: Option<String> = None;
        let mut cancelled: HashSet<String> = HashSet::new();
        // Speech-unit stream for the app-owned mouth (client/hybrid cascade).
        let mut units = UnitStream::new();
        let transcripts = Transcripts::new(&media.platform);

        loop {
            tokio::select! {
                item = media.caller.recv(), if stt_server => {
                    let Some(pcm) = item else { break };
                    caller_frames += 1;
                    let ears = ears.as_mut().expect("the holder runs STT");
                    if ears.hear(&pcm)? {
                        let playing = speaking;
                        let started = Instant::now();
                        if let Some(text) = ears.utterance()? {
                            let text = text.trim().to_string();
                            if !text.is_empty() && !echo.is_echo(&text) {
                                match caller_decision(&text, playing, false) {
                                    CallerDecision::Ignore => {
                                        // Backchannel/sub-minimum while the agent
                                        // speaks: keep playing, do not take a turn.
                                    }
                                    CallerDecision::Steer => {
                                        // Before playback an utterance is a steer:
                                        // drop nothing, queue it as the next turn.
                                        first_ms.store(0, Ordering::Relaxed);
                                        audio_ms.store(0, Ordering::Relaxed);
                                        if let Ok(mut started) = reply_started.lock() { *started = Instant::now(); }
                                        pending = Some((
                                            started.elapsed().as_millis() as u64,
                                            caller_frames * idfon_live_media::CHUNK_MS,
                                        ));
                                        media.bridge.record("caller", &text);
                                        let turn_id = media.bridge.inject(&text).await;
                                        transcripts.send(CallTranscript::caller(media.bridge.call_id(), &turn_id, &text, true));
                                    }
                                    CallerDecision::Queue => {
                                        // During playback a cancellable utterance
                                        // cancels: flush the return queue, drop the
                                        // rest of the turn, record what played, and
                                        // queue the caller's new turn.
                                        speaking = false;
                                        if let Some(turn) = current_turn.take() {
                                            media.bridge.record_playback_truncated(&turn, &played_text);
                                            cancelled.insert(turn);
                                        }
                                        media.audio.clear();
                                        played_text.clear();
                                        echo.clear_spoken();
                                        first_ms.store(0, Ordering::Relaxed);
                                        audio_ms.store(0, Ordering::Relaxed);
                                        if let Ok(mut started) = reply_started.lock() { *started = Instant::now(); }
                                        pending = Some((
                                            started.elapsed().as_millis() as u64,
                                            caller_frames * idfon_live_media::CHUNK_MS,
                                        ));
                                        media.bridge.record("caller", &text);
                                        let turn_id = media.bridge.inject(&text).await;
                                        transcripts.send(CallTranscript::caller(media.bridge.call_id(), &turn_id, &text, true));
                                    }
                                }
                            }
                        }
                        caller_frames = 0;
                    }
                }
                // STT on-device: the app sends the caller transcript.
                Some(text) = media.caller_text.recv(), if !stt_server => {
                    let text = text.trim().to_string();
                    if !text.is_empty()
                        && !matches!(caller_decision(&text, speaking, false), CallerDecision::Ignore)
                    {
                        if speaking {
                            speaking = false;
                            if let Some(turn) = current_turn.take() {
                                media.bridge.record_playback_truncated(&turn, &played_text);
                                cancelled.insert(turn);
                            }
                            media.audio.clear();
                            played_text.clear();
                            echo.clear_spoken();
                        }
                        first_ms.store(0, Ordering::Relaxed);
                        audio_ms.store(0, Ordering::Relaxed);
                        if let Ok(mut started) = reply_started.lock() { *started = Instant::now(); }
                        pending = Some((0, 0));
                        media.bridge.record("caller", &text);
                        let turn_id = media.bridge.inject(&text).await;
                        transcripts.send(CallTranscript::caller(media.bridge.call_id(), &turn_id, &text, true));
                    }
                }
                Some((turn_id, step, seq, text)) = media.deltas.recv() => {
                    // Deltas don't drive TTS: synthesizing them incrementally
                    // raced the completed reply and truncated multi-clause
                    // answers (only what arrived before the reply finished got
                    // spoken). Track the text for echo/barge-in; synthesize once
                    // on the completed reply below — the provider still streams
                    // the audio as it synthesizes.
                    if tts_server && !cancelled.contains(&turn_id) {
                        current_turn = Some(turn_id.clone());
                        played_text.push_str(&text);
                        echo.set_spoken(&played_text);
                    }
                    // The app owns the mouth (client/hybrid cascade): the
                    // deltas ARE the speech-unit stream. Each due snapshot is
                    // the cumulative `partial` — the spoken form so far,
                    // envelope-aware — and the completed reply closes the unit
                    // below (loop contract §2).
                    if !tts_server && !cancelled.contains(&turn_id) {
                        if let Some(spoken) = units.push(&turn_id, step, seq, &text) {
                            transcripts.send(CallTranscript::agent(media.bridge.call_id(), &turn_id, &spoken, false));
                        }
                    }
                }
                Some((turn_id, reply)) = media.bridge.next_reply() => {
                    let spoken = speak_text(&reply);
                    units.finish(&turn_id);
                    // Forget the cancelled turn once its own (empty) reply
                    // arrives, so a later turn reusing the id is not dropped.
                    let cancelled_turn = cancelled.remove(&turn_id);
                    if tts_server && !cancelled_turn && !spoken.is_empty() {
                        // Speak the whole (stripped) reply as one turn so a
                        // multi-clause answer is never truncated; the provider
                        // still streams the audio as it synthesizes.
                        if let Ok(mut started) = reply_started.lock() { *started = Instant::now(); }
                        speaking = true;
                        current_turn = Some(turn_id.clone());
                        let normalized = normalize_for_speech(&spoken);
                        played_text.clear();
                        played_text.push_str(&normalized);
                        echo.set_spoken(&played_text);
                        // A reply that can't be said still shows as text
                        // below, and the call goes on.
                        match say(self.engine.as_ref(), format, &sink, &normalized) {
                            Ok(()) => unspoken = 0,
                            Err(error) => {
                                unspoken += 1;
                                tracing::warn!(target: "idfon.voice", error = %format!("{error:#}"), unspoken, "reply not spoken");
                                if unspoken >= MAX_FAILURES {
                                    return Err(error.context("speech synthesis keeps failing"));
                                }
                            }
                        }
                    }
                    let (stt_ms, caller_audio_ms) = pending.take().unwrap_or((0, 0));
                    let mut metrics = TurnMetrics {
                        provider: self.provider.clone(),
                        stt_ms,
                        tts_first_ms: first_ms.load(Ordering::Relaxed).max(1),
                        tts_total_ms: reply_started
                            .lock()
                            .map(|started| started.elapsed().as_millis() as u64)
                            .unwrap_or(0),
                        caller_audio_ms,
                        tts_audio_ms: audio_ms.load(Ordering::Relaxed),
                        tts_chars: spoken.chars().count(),
                        est_cost_usd: None,
                    };
                    metrics.est_cost_usd = metrics.cost_estimate();
                    metrics.log();
                    media.bridge.record("agent", &spoken);
                    if !cancelled_turn && !spoken.is_empty() {
                        transcripts.send(CallTranscript::agent(media.bridge.call_id(), &turn_id, &spoken, true));
                    }
                    first_ms.store(0, Ordering::Relaxed);
                    audio_ms.store(0, Ordering::Relaxed);
                    // Playback (and its barge-in window) ends once the return
                    // queue has drained; keep the turn/text until then so a
                    // drain-window barge-in can still record truncation.
                    if media.audio.is_empty() {
                        speaking = false;
                        current_turn = None;
                        played_text.clear();
                        echo.clear_spoken();
                    }
                }
                _ = tick.tick() => {
                    if media.stop.load(Ordering::Relaxed) { break; }
                    // The reply ended but its audio is still draining; close the
                    // barge-in playback window when the queue empties.
                    if speaking && media.audio.is_empty() {
                        speaking = false;
                        current_turn = None;
                        played_text.clear();
                        echo.clear_spoken();
                    }
                }
            }
        }
        Ok(())
    }
}

/// Failures in a row that end a call. A provider that drops one session, or
/// one reply, doesn't.
const MAX_FAILURES: u32 = 5;
/// Two failures further apart than this are not in a row.
const FAILURE_GAP: Duration = Duration::from_secs(30);
/// Between attempts at a session after the first retry, which is at once.
const REOPEN_AFTER: Duration = Duration::from_secs(1);

/// The caller's speech recognition. Providers close a session on their own (a
/// time limit, a restart, a lost connection), so one that fails is opened
/// again. What was said into the old session is lost; the call is not.
struct Ears {
    engine: Arc<dyn VoiceEngine>,
    format: AudioFormat,
    /// `None` until the next frame opens one.
    session: Option<Box<dyn SttSession>>,
    endpointer: Box<dyn Endpointer>,
    failures: u32,
    last_failure: Option<Instant>,
}

impl Ears {
    fn new(engine: Arc<dyn VoiceEngine>, format: AudioFormat) -> Result<Self> {
        Ok(Self {
            endpointer: engine.endpointer(format)?,
            engine,
            format,
            session: None,
            failures: 0,
            last_failure: None,
        })
    }

    /// Takes a caller frame; true when it ended an utterance.
    fn hear(&mut self, pcm: &[i16]) -> Result<bool> {
        self.listen(pcm)?;
        Ok(matches!(self.endpointer.push(pcm)?, Some(EndpointEvent::SpeechEnded)))
    }

    /// The utterance [`Ears::hear`] saw the end of.
    fn utterance(&mut self) -> Result<Option<String>> {
        match self.session.as_mut().map(|session| session.flush()) {
            Some(Ok(text)) => {
                self.failures = 0;
                Ok(text)
            }
            Some(Err(error)) => self.failed(error).map(|()| None),
            None => Ok(None),
        }
    }

    fn listen(&mut self, pcm: &[i16]) -> Result<()> {
        // A failed frame goes to the next session, unless that one is due later.
        while self.session.is_some() || self.may_open() {
            let session = match &mut self.session {
                Some(session) => session,
                None => match self.engine.stt(self.format) {
                    Ok(session) => self.session.insert(session),
                    Err(error) => {
                        self.failed(error)?;
                        continue;
                    }
                },
            };
            match session.push(pcm) {
                Ok(_) => return Ok(()),
                Err(error) => self.failed(error)?,
            }
        }
        Ok(())
    }

    fn may_open(&self) -> bool {
        self.failures < 2 || self.last_failure.is_none_or(|at| at.elapsed() >= REOPEN_AFTER)
    }

    /// Drops the session; the error, once there were [`MAX_FAILURES`] in a row.
    fn failed(&mut self, error: anyhow::Error) -> Result<()> {
        self.session = None;
        if self.last_failure.is_some_and(|at| at.elapsed() >= FAILURE_GAP) {
            self.failures = 0;
        }
        self.failures += 1;
        self.last_failure = Some(Instant::now());
        tracing::warn!(target: "idfon.voice", error = %format!("{error:#}"), failures = self.failures, "speech recognition dropped");
        if self.failures >= MAX_FAILURES {
            return Err(error.context("speech recognition keeps failing"));
        }
        Ok(())
    }
}

/// Speaks one reply into `sink`.
fn say(engine: &dyn VoiceEngine, format: AudioFormat, sink: &AudioSink, text: &str) -> Result<()> {
    let mut speaker = StreamingSpeaker::new(engine.tts_with_sink("default", format, sink.clone())?);
    speaker
        .push(MessageDelta::new("reply", 0, 0, text))?
        .into_iter()
        .for_each(|chunk| sink(chunk));
    speaker.finish()?.into_iter().for_each(|chunk| sink(chunk));
    Ok(())
}

fn samples_ms(chunk: &PcmChunk, format: AudioFormat) -> u64 {
    (chunk.samples.len() as u64 * 1000) / (format.sample_rate as u64 * format.channels.max(1) as u64)
}

/// Builds a [`CascadeBackend`] from the live config.
pub struct CascadeFactory;

impl VoiceBackendFactory for CascadeFactory {
    fn kind(&self) -> &str {
        "cascade"
    }

    fn create(&self, params: &Value) -> Result<Box<dyn VoiceBackend>> {
        // Hybrid ownership from the signed `voice_route` block; absent = both
        // halves on the holder (the original server-cascade).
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
        Ok(Box::new(CascadeBackend {
            // The voice agent's `engine` block selects the provider(s); no
            // block = AI Gateway env.
            engine: idfon_voice::providers::build_engine(params.get("engine"))?,
            provider: provider_label(params.get("engine")),
            format: AudioFormat::PCM_24K_MONO,
            stt_server,
            tts_server,
        }))
    }
}

/// Best-effort provider name(s) for metrics/cost: `stt|tts` for a split engine.
fn provider_label(engine: Option<&Value>) -> String {
    let Some(engine) = engine.filter(|value| !value.is_null()) else {
        return "gateway".to_string();
    };
    let name = |value: &Value| {
        value
            .get("provider")
            .and_then(|provider| provider.as_str())
            .unwrap_or("openai-compatible")
            .to_string()
    };
    if let Some(stt) = engine.get("stt") {
        let tts = engine
            .get("tts")
            .map(&name)
            .unwrap_or_else(|| "openai-compatible".to_string());
        return format!("{}|{}", name(stt), tts);
    }
    name(engine)
}

/// What to do with a caller utterance, per F6: an utterance heard before
/// playback steers (drop nothing); a cancellable utterance during playback
/// cancels playback and queues the follow-up; a backchannel/sub-minimum (or a
/// tool-window utterance) while playing is ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallerDecision {
    Ignore,
    Steer,
    Queue,
}

fn caller_decision(text: &str, playing: bool, in_tool_window: bool) -> CallerDecision {
    if !playing {
        return CallerDecision::Steer;
    }
    if is_cancellable(text, playing, in_tool_window) {
        CallerDecision::Queue
    } else {
        CallerDecision::Ignore
    }
}

/// The speech-unit streamer for the app-owned mouth (client/hybrid cascade):
/// accumulates the agent's growing message per turn (delta retry keys
/// deduped) and yields the cumulative spoken prefix when a snapshot is due —
/// on a sentence close, or at a throttle cadence (the wire gets sentences,
/// not tokens). That is the unit protocol's `partial` field
/// (`docs/voice-agent-loop-contract.md` §2).
struct UnitStream {
    raw: HashMap<String, String>,
    seen: HashSet<(String, u64, u64)>,
    emitted: HashMap<String, String>,
    last: HashMap<String, Instant>,
}

impl UnitStream {
    fn new() -> Self {
        Self {
            raw: HashMap::new(),
            seen: HashSet::new(),
            emitted: HashMap::new(),
            last: HashMap::new(),
        }
    }

    /// Feed one delta; returns the cumulative spoken text when a snapshot is
    /// due (and records it as emitted).
    fn push(&mut self, turn_id: &str, step: u64, seq: u64, text: &str) -> Option<String> {
        if !self.seen.insert((turn_id.to_string(), step, seq)) {
            return None; // a retried delta: already counted
        }
        let raw = self.raw.entry(turn_id.to_string()).or_default();
        raw.push_str(text);
        let spoken = speak_text_partial(raw);
        if spoken.is_empty() || Some(&spoken) == self.emitted.get(turn_id) {
            return None;
        }
        let last = self.last.entry(turn_id.to_string()).or_insert_with(Instant::now);
        if !sentence_closed(&spoken) && last.elapsed() < Duration::from_millis(250) {
            return None;
        }
        *last = Instant::now();
        self.emitted.insert(turn_id.to_string(), spoken.clone());
        Some(spoken)
    }

    /// The unit closed: drop its state (the `final` supersedes the partials).
    fn finish(&mut self, turn_id: &str) {
        self.raw.remove(turn_id);
        self.emitted.remove(turn_id);
        self.last.remove(turn_id);
        self.seen.retain(|(t, _, _)| t != turn_id);
    }
}

fn sentence_closed(text: &str) -> bool {
    matches!(text.trim_end().chars().last(), Some('.') | Some('!') | Some('?'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use anyhow::anyhow;
    use idfon_voice::{TranscriptEvent, TtsSession};
    use tokio::sync::mpsc;

    /// An engine whose first `bad` STT sessions, and first `bad` replies, fail.
    struct Flaky {
        bad: usize,
        /// STT sessions opened, frames taken by good ones, replies asked for.
        sessions: AtomicUsize,
        heard: Arc<AtomicUsize>,
        replies: AtomicUsize,
    }

    impl Flaky {
        fn new(bad: usize) -> Arc<Self> {
            Arc::new(Self {
                bad,
                sessions: AtomicUsize::new(0),
                heard: Arc::default(),
                replies: AtomicUsize::new(0),
            })
        }
    }

    impl VoiceEngine for Flaky {
        fn name(&self) -> &str {
            "flaky"
        }

        fn stt(&self, _format: AudioFormat) -> Result<Box<dyn SttSession>> {
            let session = self.sessions.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(Session {
                closed: session < self.bad,
                heard: Arc::clone(&self.heard),
            }))
        }

        fn tts(&self, _voice: &str, format: AudioFormat) -> Result<Box<dyn TtsSession>> {
            if self.replies.fetch_add(1, Ordering::Relaxed) < self.bad {
                return Err(anyhow!("no speech today"));
            }
            Ok(Box::new(OneChunk(format)))
        }

        fn endpointer(&self, format: AudioFormat) -> Result<Box<dyn Endpointer>> {
            Ok(Box::new(QuietEnds { format, quiet: 0 }))
        }
    }

    /// One chunk of silence for each text it is given.
    struct OneChunk(AudioFormat);

    impl TtsSession for OneChunk {
        fn push_text(&mut self, _delta: &str) -> Result<Vec<PcmChunk>> {
            Ok(vec![PcmChunk::silence(self.0, 2_400)])
        }

        fn finish(&mut self) -> Result<Vec<PcmChunk>> {
            Ok(Vec::new())
        }
    }

    /// 800 ms of silence end the turn.
    struct QuietEnds {
        format: AudioFormat,
        quiet: usize,
    }

    impl Endpointer for QuietEnds {
        fn push(&mut self, pcm: &[i16]) -> Result<Option<EndpointEvent>> {
            let loud = pcm.iter().any(|sample| *sample != 0);
            self.quiet = if loud { 0 } else { self.quiet + pcm.len() };
            Ok((self.quiet >= self.format.sample_rate as usize * 8 / 10).then_some(EndpointEvent::SpeechEnded))
        }

        fn reset(&mut self) {
            self.quiet = 0;
        }
    }

    struct Session {
        closed: bool,
        heard: Arc<AtomicUsize>,
    }

    impl SttSession for Session {
        fn push(&mut self, _pcm: &[i16]) -> Result<Vec<TranscriptEvent>> {
            if self.closed {
                return Err(anyhow!("the provider closed the session"));
            }
            self.heard.fetch_add(1, Ordering::Relaxed);
            Ok(Vec::new())
        }

        fn finish(&mut self) -> Result<Option<String>> {
            Ok((!self.closed).then(|| "hello".into()))
        }
    }

    const FRAME: [i16; 480] = [1_000; 480];

    #[test]
    fn a_closed_recognition_session_is_opened_again() {
        let engine = Flaky::new(1);
        let mut ears = Ears::new(engine.clone(), AudioFormat::PCM_24K_MONO).unwrap();
        for _ in 0..3 {
            assert!(!ears.hear(&FRAME).unwrap());
        }
        assert_eq!(engine.sessions.load(Ordering::Relaxed), 2);
        assert_eq!(engine.heard.load(Ordering::Relaxed), 3, "the frame it failed on too");
        // 800 ms of quiet end the utterance; the new session has its text.
        let ended = (0..41).any(|_| ears.hear(&[0; 480]).unwrap());
        assert!(ended);
        assert_eq!(ears.utterance().unwrap().as_deref(), Some("hello"));
        assert_eq!(ears.failures, 0);
    }

    #[test]
    fn recognition_that_keeps_failing_ends_the_call() {
        let engine = Flaky::new(usize::MAX);
        let mut ears = Ears::new(engine.clone(), AudioFormat::PCM_24K_MONO).unwrap();
        // One retry at once, the next a while later.
        for _ in 0..10 {
            ears.hear(&FRAME).expect("not yet");
        }
        assert_eq!(engine.sessions.load(Ordering::Relaxed), 2);
        let mut frames = 0;
        let error = loop {
            ears.last_failure = ears.last_failure.map(|at| at - REOPEN_AFTER);
            frames += 1;
            if let Err(error) = ears.hear(&FRAME) {
                break error;
            }
        };
        assert_eq!(frames + 2, MAX_FAILURES);
        assert!(
            format!("{error:#}").contains("the provider closed the session"),
            "{error:#}"
        );
    }

    async fn speaking(bad: usize, replies: u32) -> (Result<()>, bool) {
        let call = crate::tests::OneCall::new(|_| std::future::ready(idfon_protocol::AckStatus::Accepted)).await;
        let (_caller, frames) = mpsc::channel(1);
        let media = call.media(frames);
        let (audio, stop) = (media.audio.clone(), Arc::clone(&media.stop));
        for turn in 0..replies {
            media
                .bridge
                .reply_tx
                .send((format!("t{turn}"), "Hello there.".into()))
                .unwrap();
        }
        let mut backend = CascadeBackend {
            engine: Flaky::new(bad),
            provider: "flaky".into(),
            format: AudioFormat::PCM_24K_MONO,
            stt_server: false,
            tts_server: true,
        };
        // The caller hangs up once they heard something.
        let queue = audio.clone();
        let caller = tokio::spawn(async move {
            while queue.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            stop.store(true, Ordering::Relaxed);
        });
        let result = tokio::time::timeout(Duration::from_secs(20), backend.run_loop(media)).await;
        caller.abort();
        (result.expect("the loop ends"), !audio.is_empty())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reply_that_cannot_be_spoken_does_not_end_the_call() {
        let (result, spoke) = speaking(1, 2).await;
        result.expect("the call went on");
        assert!(spoke, "the next reply is spoken");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn speech_that_keeps_failing_ends_the_call() {
        let (result, spoke) = speaking(usize::MAX, MAX_FAILURES).await;
        let error = result.expect_err("ends the call");
        assert!(format!("{error:#}").contains("no speech today"), "{error:#}");
        assert!(!spoke);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_phone_that_does_not_take_its_transcripts_is_still_heard() {
        let call = crate::tests::OneCall::new(|_| std::future::pending()).await;
        let (_caller, frames) = mpsc::channel(1);
        let mut media = call.media(frames);
        let (out_tx, mut turns) = mpsc::channel(4);
        media.bridge.out_tx = out_tx;
        let (say, caller_text) = mpsc::unbounded_channel();
        media.caller_text = caller_text;
        let mut backend = CascadeBackend {
            engine: Flaky::new(0),
            provider: "flaky".into(),
            format: AudioFormat::PCM_24K_MONO,
            stt_server: false,
            tts_server: true,
        };
        let running = tokio::spawn(async move { backend.run_loop(media).await });
        for said in ["What time is it?", "Hello, are you there?"] {
            say.send(said.to_owned()).unwrap();
            let turn = tokio::time::timeout(Duration::from_secs(5), turns.recv()).await;
            match turn.expect("heard in time") {
                Some(eve_idfon::IpcFrame::TurnIn { text, .. }) => assert_eq!(text, said),
                _ => panic!("not a turn"),
            }
        }
        running.abort();
    }

    #[test]
    fn cancellable_speech_during_playback_cancels_and_queues() {
        assert_eq!(caller_decision("stop that", true, false), CallerDecision::Queue);
    }

    #[test]
    fn backchannel_and_sub_minimum_are_ignored_while_playing() {
        assert_eq!(caller_decision("uh-huh", true, false), CallerDecision::Ignore);
        assert_eq!(caller_decision("x", true, false), CallerDecision::Ignore);
        assert_eq!(caller_decision("stop that", true, true), CallerDecision::Ignore);
    }

    #[test]
    fn pre_playback_speech_steers_without_cancelling() {
        assert_eq!(caller_decision("hello there", false, false), CallerDecision::Steer);
        assert_eq!(caller_decision("uh-huh", false, false), CallerDecision::Steer);
    }

    #[test]
    fn unit_stream_dedupes_retries_and_only_grows() {
        let mut units = UnitStream::new();
        // A retried delta is counted once.
        assert_eq!(units.push("t", 0, 1, "Let me "), None);
        assert_eq!(units.push("t", 0, 1, "Let me "), None);
        // A sentence close is due immediately and the series only grows.
        let first = units.push("t", 0, 2, "check.").expect("snapshot");
        assert_eq!(first, "Let me check.");
        // Mid-sentence growth within the throttle window stays quiet; the
        // emitted prefix is never re-sent.
        assert_eq!(units.push("t", 0, 3, " Looking"), None);
        assert_eq!(units.push("t", 0, 4, " now"), None);
        let second = units.push("t", 0, 5, ".").expect("snapshot");
        assert!(second.starts_with(&first), "partials only grow");
        assert_eq!(second, "Let me check. Looking now.");
        // finish clears the turn.
        units.finish("t");
        assert!(units.raw.is_empty() && units.seen.is_empty());
    }

    #[test]
    fn unit_stream_streams_the_spoken_form_not_the_raw_message() {
        let mut units = UnitStream::new();
        assert_eq!(
            units.push("t", 0, 1, "One moment.\nIDFON-SPEAK/1\n{\"text\": \"The time in"),
            None
        );
        // A sentence close in the speak envelope's text is due; what streams
        // is the spoken form, not the raw body.
        let snapshot = units.push("t", 0, 2, " Tokyo.\"}").expect("snapshot");
        assert!(!snapshot.contains("One moment."));
        assert_eq!(snapshot, "The time in Tokyo.");
    }
}

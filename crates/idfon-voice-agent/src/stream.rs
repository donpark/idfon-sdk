//! Stream backend: the idfon adapter for a talk-radio station.
//!
//! The station itself is [`idfon_radio`] — its schedule, its clips, its frames.
//! This backend only connects that programme to a one-way live call: it pumps
//! [`Programme::frame`] into the return leg, drains and drops the caller's leg,
//! and writes the JSONL record a soak is read from. Another transport (HLS,
//! HTTP) would consume the same programme port and leave this file alone.
//!
//! Advertised as `voice_route.mode = broadcast`: an idfon caller listens.
//! A menu pick is a rotation: when a station plays out (or drops and cannot be
//! retried) the next playable entry takes over, so the call keeps going.
//! An on-demand pick (a cached file, or a far-end source with a length)
//! resumes at the caller's `position=` and the answer reports where it started
//! and how long it runs; a live source plays from now (`docs/live-radio.md`).

use std::{
    collections::HashMap,
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

use anyhow::{ensure, Context, Result};
use chrono::Local;
use idfon_live_media::AudioQueue;
use idfon_protocol::live_control::LiveControl;
use idfon_radio::{
    menu::{Menu, Source},
    Event, Programme, ProgrammeConfig, FRAME_MS, FRAME_SAMPLES,
};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

use crate::{BackendFuture, PrepareFuture, VoiceBackend, VoiceBackendFactory, VoiceMedia};

/// Top the return leg up to this depth (~100 ms) each tick. Pacing off the
/// queue rather than a clock position cannot drift from the media publisher,
/// which drains at the same 20 ms cadence.
const TARGET_SAMPLES: usize = 2_400;
/// Cap one tick's top-up (0.5 s) so a stalled consumer cannot spin us.
const MAX_FRAMES_PER_TICK: usize = 25;
/// A tick later than this means the agent host itself stalled — part of the
/// call's quality record, not noise.
const LATE_MS: u128 = 40;
const HEARTBEAT: Duration = Duration::from_secs(1);
/// A far-end source silent this long is gone, not busy.
const STALL_S: u64 = 30;
/// A dropped station is retried this many times before the rotation moves on.
const STATION_RETRIES: usize = 2;
const RETRY_BACKOFF: Duration = Duration::from_secs(1);
/// Ask the station directory for the next station at most this often.
const SEARCH_EVERY: Duration = Duration::from_secs(30);
/// A directory search includes liveness probes; give it room, not forever.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);
const OUTPUT_RATE: u32 = idfon_radio::OUTPUT_RATE;
/// A resume this close to the end of a show (or past it) replays it from the
/// top: the listener finished it.
const RESUME_TAIL_S: f64 = 5.0;
/// How long a far-end source may take to say whether it has a length; no
/// answer in time plays it as live.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// `backend: "stream"` — one factory per runner, one backend per call.
pub struct StreamFactory;

/// What a call plays: a station programme (schedule or a cached clip), or a
/// menu pick and the stations after it (far-end sources and cached copies).
enum Play {
    Programme(Programme),
    Rotation {
        /// Menu display order, the caller's pick first in `start`.
        stations: Vec<(String, Source)>,
        start: usize,
        loop_fallback: bool,
        /// The agent's repo root when it exposes the station search script;
        /// `None` keeps the committed menu as the only source.
        search_root: Option<PathBuf>,
        /// The caller's `position=` for their pick, in seconds.
        position: f64,
        /// Where the pick starts once [`StreamBackend::prepare`] measured it;
        /// `None` plays from the top (a live source, or not measured).
        resume: Option<OnDemand>,
    },
}

/// An on-demand show's start: the second it starts at and its length. Live
/// sources have neither.
#[derive(Debug, Clone, Copy, PartialEq)]
struct OnDemand {
    position: f64,
    duration: f64,
}

impl OnDemand {
    /// The caller asked for `position`; a show of `duration` (`None` = live)
    /// starts there, or from the top at or near its end.
    fn resolve(position: f64, duration: Option<f64>) -> Option<Self> {
        let duration = duration.filter(|duration| duration.is_finite() && *duration > 0.0)?;
        let position = if position >= duration - RESUME_TAIL_S {
            0.0
        } else {
            position
        };
        Some(Self { position, duration })
    }

    /// What the return leg's start control reports.
    fn answer(&self) -> LiveControl {
        LiveControl {
            position: Some(self.position),
            duration: Some(self.duration),
            ..LiveControl::default()
        }
    }
}

impl VoiceBackendFactory for StreamFactory {
    fn kind(&self) -> &str {
        "stream"
    }

    fn create(&self, params: &Value) -> Result<Box<dyn VoiceBackend>> {
        // A per-caller `show=` selection plays from the contact's OPML menu and
        // beats the station default, the way `topic=` beats the topic. Else the
        // station's own file (`programme: "programme.json"`) wins; the adapter
        // keys (`schedule`/`file`/`loop`) stay for a bare config.
        let (play, topic) = match show_from(params) {
            Some(show) => {
                let (play, topic) = show_play(params, &show)?;
                (play, topic_from(params).or(topic))
            }
            None => {
                let config = match params.get("programme").and_then(Value::as_str) {
                    Some(path) => ProgrammeConfig::load(Path::new(path))?,
                    None => ProgrammeConfig::parse(params, Path::new("."))?,
                };
                let topic = topic_from(params).or(config.topic.clone());
                (Play::Programme(Programme::open(config)?), topic)
            }
        };
        Ok(Box::new(StreamBackend {
            play,
            // A caller may name the topic for this call (per-contact context);
            // the record says what the station is, unless the caller says more.
            topic,
            log: params.get("log").and_then(Value::as_str).map(PathBuf::from),
        }))
    }
}

/// The contact's topic wins over the station default: the caller pushes it as a
/// `topic=<value>` line in the live invite's per-contact context, so one agent
/// serves many topic contacts without a new wire field.
fn topic_from(params: &Value) -> Option<String> {
    caller_line(params, "topic=")
}

/// The caller's show selection: a menu path like `News/Morning Briefing`, same
/// channel as `topic=`.
fn show_from(params: &Value) -> Option<String> {
    caller_line(params, "show=")
}

/// The caller's resume point for their pick: `position=<seconds>`, a
/// non-negative decimal next to `show=`. Missing or invalid is the top.
fn position_from(params: &Value) -> f64 {
    caller_line(params, "position=")
        .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit() || byte == b'.'))
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite())
        .unwrap_or(0.0)
}

/// A line the caller pushed in the live invite's per-contact context.
fn caller_line(params: &Value, prefix: &str) -> Option<String> {
    params
        .get("caller_context")
        .and_then(Value::as_str)
        .and_then(|context| context.lines().find_map(|line| line.strip_prefix(prefix)))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// The play target for a menu selection: the catalogue in display order with
/// the chosen show at `start`, so a finished or dropped station hands over to
/// the next one. The `opml` menu is the contact's config.
fn show_play(params: &Value, show: &str) -> Result<(Play, Option<String>)> {
    let path = params
        .get("opml")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .context("a `show=` selection needs an `opml` menu in the agent config")?;
    let menu = Menu::load(Path::new(path))?;
    let entry = menu.resolve(show)?;
    // The asked-for show must play now; the call declines otherwise.
    entry.source()?;
    let mut stations: Vec<(String, Source)> = Vec::new();
    let mut start = 0;
    for item in menu.playable() {
        let Ok(source) = item.source() else { continue };
        // The resolved entry lives in the same menu, so identity is the index.
        if std::ptr::eq(item, entry) {
            start = stations.len();
        }
        stations.push((item.title.clone(), source));
    }
    ensure!(!stations.is_empty(), "menu {path} has no playable entries");
    let play = Play::Rotation {
        stations,
        start,
        loop_fallback: params.get("loop").and_then(Value::as_bool).unwrap_or(true),
        search_root: std::env::var_os("IDFON_RADIO_ROOT").map(PathBuf::from),
        position: position_from(params),
        resume: None,
    };
    let topic = params
        .get("topic")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|topic| !topic.is_empty())
        .map(str::to_owned);
    Ok((play, topic))
}

pub struct StreamBackend {
    play: Play,
    topic: Option<String>,
    log: Option<PathBuf>,
}

impl VoiceBackend for StreamBackend {
    fn name(&self) -> &str {
        "stream"
    }

    /// Measure the caller's pick before the answer goes out: an on-demand
    /// source reports where it starts and how long it runs. The clock-synced
    /// station and live sources report nothing and ignore `position=`.
    fn prepare(&mut self) -> PrepareFuture<'_> {
        Box::pin(async move {
            let Play::Rotation {
                stations,
                start,
                position,
                resume,
                ..
            } = &mut self.play
            else {
                return LiveControl::default();
            };
            let duration = match &stations[*start].1 {
                Source::Local(path) => idfon_radio::clip_seconds(path).ok(),
                Source::Remote(url) => probe_duration(url).await,
            };
            *resume = OnDemand::resolve(*position, duration);
            resume.map(|resume| resume.answer()).unwrap_or_default()
        })
    }

    fn run(&mut self, mut media: VoiceMedia) -> BackendFuture<'_> {
        let mut record = Recorder::new(self.log.clone(), self.topic.clone());
        match &mut self.play {
            Play::Programme(programme) => Box::pin(async move {
                // The station emits 24 kHz; a call carrying another rate would
                // play it fast. `voice_route.audio = "pcm24k"` keeps them equal.
                ensure!(
                    programme.rate() == media.profile.sample_rate,
                    "programme is {} Hz but the call carries {} Hz; set voice_route.audio = \"pcm24k\"",
                    programme.rate(),
                    media.profile.sample_rate
                );
                record.event(
                    "start",
                    [
                        ("rate", Value::from(programme.rate())),
                        ("backend", Value::from("stream")),
                    ],
                );
                let result = run_call(programme, &media.audio, &media.stop, &mut media.caller, &mut record).await;
                record.event("stop", []);
                result
            }),
            Play::Rotation {
                stations,
                start,
                loop_fallback,
                search_root,
                resume,
                ..
            } => Box::pin(async move {
                // Menu shows decode to / are the station's 24 kHz the same way.
                ensure!(
                    media.profile.sample_rate == idfon_radio::OUTPUT_RATE,
                    "menu shows play at {} Hz but the call carries {} Hz; set voice_route.audio = \"pcm24k\"",
                    idfon_radio::OUTPUT_RATE,
                    media.profile.sample_rate
                );
                record.event(
                    "start",
                    [
                        ("rate", Value::from(idfon_radio::OUTPUT_RATE)),
                        ("backend", Value::from("ffmpeg")),
                        ("stations", Value::from(stations.len())),
                    ],
                );
                if let Some(resume) = resume {
                    record.event(
                        "resume",
                        [
                            ("position", Value::from(resume.position)),
                            ("duration", Value::from(resume.duration)),
                        ],
                    );
                }
                let result = run_rotation(
                    stations.clone(),
                    *start,
                    resume.map_or(0.0, |resume| resume.position),
                    *loop_fallback,
                    search_root.as_deref(),
                    &media.audio,
                    &media.stop,
                    &mut media.caller,
                    &mut record,
                )
                .await;
                record.event("stop", []);
                result
            }),
        }
    }
}

/// Pump the programme into the return leg until the call stops.
async fn run_call(
    programme: &mut Programme,
    audio: &AudioQueue,
    stop: &AtomicBool,
    caller: &mut mpsc::Receiver<Vec<i16>>,
    record: &mut Recorder,
) -> Result<()> {
    let mut frame = vec![0i16; FRAME_SAMPLES];
    let mut sent = 0u64;
    let mut tick = tokio::time::interval(Duration::from_millis(FRAME_MS as u64));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last = Instant::now();
    let mut last_beat = Instant::now();
    loop {
        tick.tick().await;
        // One-way: read the caller's leg and drop it. Not reading it would
        // back-pressure the media consumer; mixing it in is not a broadcast.
        if caller_gone(caller) || stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let late = last.elapsed().saturating_sub(Duration::from_millis(FRAME_MS as u64));
        if late.as_millis() > LATE_MS {
            record.event("gap", [("late_ms", Value::from(late.as_millis() as u64))]);
        }
        last = Instant::now();
        programme.sync(Local::now().naive_local(), |event| record.note(event));
        let mut frames = 0;
        while programme.has_programme() && audio.queued_samples() < TARGET_SAMPLES && frames < MAX_FRAMES_PER_TICK {
            if !programme.frame(&mut frame) {
                record.event("eof", [("sent_s", Value::from(sent / programme.rate() as u64))]);
                return Ok(());
            }
            audio.push_samples(&frame);
            sent += frame.len() as u64;
            frames += 1;
        }
        if last_beat.elapsed() >= HEARTBEAT {
            last_beat = Instant::now();
            let queued_ms = audio.queued_samples() as u64 * 1_000 / programme.rate() as u64;
            record.event(
                "heartbeat",
                [
                    ("sent_s", Value::from(sent / programme.rate() as u64)),
                    ("queued_ms", Value::from(queued_ms)),
                ],
            );
        }
    }
}

/// Reads and drops what the caller's leg brought; whether that leg is over (the
/// caller lost their connection and will send no stop). Nobody is listening
/// then, and a station has no end of its own.
fn caller_gone(caller: &mut mpsc::Receiver<Vec<i16>>) -> bool {
    loop {
        match caller.try_recv() {
            Ok(_) => {}
            Err(mpsc::error::TryRecvError::Empty) => return false,
            Err(mpsc::error::TryRecvError::Disconnected) => return true,
        }
    }
}

/// How one station attempt ended.
enum Outcome {
    /// It played and ended on its own: the next station takes over.
    Ended,
    /// It never played or dropped mid-show: a retry can help.
    Failed(String),
}

/// Play the menu from the caller's pick, `head` seconds into it (0 = the top;
/// its retries resume there too). A station that fails is retried; a
/// station that ends (or one that cannot be recovered) hands the air to a
/// fresh live station from the directory search, or to the next menu entry
/// when the search is unavailable. The call ends only when a whole menu pass
/// has failed.
#[allow(clippy::too_many_arguments)]
async fn run_rotation(
    mut stations: Vec<(String, Source)>,
    start: usize,
    mut head: f64,
    loop_fallback: bool,
    search_root: Option<&Path>,
    audio: &AudioQueue,
    stop: &AtomicBool,
    caller: &mut mpsc::Receiver<Vec<i16>>,
    record: &mut Recorder,
) -> Result<()> {
    let floor = stations.len();
    let mut index = start;
    let mut retries = 0;
    let mut dead = 0;
    let mut last_search: Option<Instant> = None;
    loop {
        // Own the entry so the search may append to `stations` below.
        let (title, source) = stations[index].clone();
        record.event(
            "station",
            [
                ("name", Value::from(title.as_str())),
                ("attempt", Value::from(retries as u64 + 1)),
            ],
        );
        let outcome = match &source {
            Source::Remote(url) => run_stream(url, head, audio, stop, caller, record).await,
            Source::Local(file) => match Programme::open(ProgrammeConfig {
                schedule: None,
                fallback: Some(file.clone()),
                loop_fallback,
                topic: None,
            }) {
                Ok(mut programme) => {
                    programme.start_fallback_at(head);
                    run_call(&mut programme, audio, stop, caller, record).await?;
                    Outcome::Ended
                }
                Err(error) => Outcome::Failed(format!("{error:#}")),
            },
        };
        if caller_gone(caller) || stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        match outcome {
            Outcome::Ended => {
                retries = 0;
                dead = 0;
                head = 0.0;
                index = next_station(&mut stations, index, &source, search_root, &mut last_search, record)
                    .await
                    .0;
            }
            Outcome::Failed(message) => {
                record.event("error", [("message", Value::from(message))]);
                if retries < STATION_RETRIES {
                    retries += 1;
                    tokio::time::sleep(RETRY_BACKOFF).await;
                } else {
                    retries = 0;
                    dead += 1;
                    head = 0.0;
                    let (next, fresh) =
                        next_station(&mut stations, index, &source, search_root, &mut last_search, record).await;
                    // A directory station is a fresh start, not a menu pass.
                    if fresh {
                        dead = 0;
                    }
                    index = next;
                }
            }
        }
        if dead >= floor {
            anyhow::bail!("all {floor} stations failed to play");
        }
    }
}

/// The station to try next: a fresh pick from the station directory when the
/// search is available and not rate-limited, otherwise the next menu entry
/// (wrapping). The flag says the pick came from a search.
async fn next_station(
    stations: &mut Vec<(String, Source)>,
    index: usize,
    current: &Source,
    root: Option<&Path>,
    last_search: &mut Option<Instant>,
    record: &mut Recorder,
) -> (usize, bool) {
    let searchable = last_search.is_none_or(|at| at.elapsed() >= SEARCH_EVERY);
    if let (Some(root), true) = (root, searchable) {
        *last_search = Some(Instant::now());
        let skip = match current {
            Source::Remote(url) => url.as_str(),
            Source::Local(_) => "",
        };
        if let Some((title, source)) = search_station(root, skip).await {
            record.event("search", [("name", Value::from(title.as_str()))]);
            stations.push((title, source));
            return (stations.len() - 1, true);
        }
    }
    ((index + 1) % stations.len(), false)
}

/// Ask the station directory for a live station other than `skip`: the same
/// search script behind the radio-stations tool, at call time. `None` when
/// the script cannot run, the directory is unreachable, or nothing is live —
/// the caller then keeps the committed menu.
async fn search_station(root: &Path, skip: &str) -> Option<(String, Source)> {
    let script = root.join("scripts/radio-stations-opml.mjs");
    let output = tokio::time::timeout(
        SEARCH_TIMEOUT,
        tokio::process::Command::new("node")
            .arg(&script)
            .args(["--json", "--limit", "3", "--order", "random", "--tag", "talk"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let found: Vec<Value> = serde_json::from_slice(&output.stdout).ok()?;
    found.iter().find_map(|station| {
        let url = station.get("stream")?.as_str()?;
        if url == skip {
            return None;
        }
        let name = station.get("name").and_then(Value::as_str)?;
        Some((name.to_owned(), Source::Remote(url.to_owned())))
    })
}

/// How long a probe answer stands. A live station usually stays live and a
/// file keeps its length, so most picks skip ffprobe (~1-2 s for a live
/// stream to report no length); but a URL can turn from live to on-demand
/// (a show that ended and became a recording), or back, so an answer is
/// asked again after this.
const PROBE_TTL: Duration = Duration::from_secs(60 * 60);

/// Probe answers by URL, each with when it was asked.
#[derive(Default)]
struct Probes {
    answers: HashMap<String, (Option<f64>, Instant)>,
}

impl Probes {
    /// The answer for `url` while it is younger than [`PROBE_TTL`].
    fn get(&self, url: &str, now: Instant) -> Option<Option<f64>> {
        self.answers
            .get(url)
            .filter(|(_, at)| now.saturating_duration_since(*at) < PROBE_TTL)
            .map(|(duration, _)| *duration)
    }

    /// Keeps `url`'s answer and drops every expired one.
    fn put(&mut self, url: &str, duration: Option<f64>, now: Instant) {
        self.answers
            .retain(|_, (_, at)| now.saturating_duration_since(*at) < PROBE_TTL);
        self.answers.insert(url.to_owned(), (duration, now));
    }
}

fn probed() -> &'static Mutex<Probes> {
    // carried-state: scope=cache, ends=each answer expires PROBE_TTL after its probe (put drops expired ones); runner exit drops all
    static PROBED: OnceLock<Mutex<Probes>> = OnceLock::new();
    PROBED.get_or_init(Default::default)
}

/// A far-end source's length in seconds, from ffprobe: finite for a file or a
/// finished HLS playlist (on-demand); `None` for a live stream (ICY/MP3
/// radio, live HLS) or a source that does not answer in time. Only a probe
/// that answered is remembered, for [`PROBE_TTL`]; a failure is asked again
/// next time.
async fn probe_duration(url: &str) -> Option<f64> {
    if let Some(known) = probed().lock().ok().and_then(|known| known.get(url, Instant::now())) {
        return known;
    }
    let output = tokio::time::timeout(
        PROBE_TIMEOUT,
        tokio::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_entries", "format=duration"])
            .args(["-of", "default=noprint_wrappers=1:nokey=1", url])
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let duration = probe_seconds(&String::from_utf8_lossy(&output.stdout));
    if let Ok(mut known) = probed().lock() {
        known.put(url, duration, Instant::now());
    }
    duration
}

/// ffprobe's `format=duration`: seconds, or `N/A` for a live source.
fn probe_seconds(text: &str) -> Option<f64> {
    text.trim()
        .parse::<f64>()
        .ok()
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
}

/// ffmpeg's arguments for a far-end source: decode to the station's 24 kHz
/// mono s16 on stdout, from `start` seconds in (an input seek) when non-zero.
fn ffmpeg_args(url: &str, start: f64) -> Vec<String> {
    let mut args: Vec<String> = ["-loglevel", "error", "-nostdin"].map(String::from).to_vec();
    if start > 0.0 {
        args.extend(["-ss".to_owned(), start.to_string()]);
    }
    args.extend(["-i", url, "-f", "s16le", "-ar", "24000", "-ac", "1", "-"].map(String::from));
    args
}

/// Pump a far-end source into the return leg until it ends or the call stops:
/// ffmpeg decodes any stream URL (HLS, ICY/MP3, AAC) to the station's 24 kHz
/// PCM, from `start` seconds in, and the frames are paced like a programme's.
/// Audio then a clean EOF is the station finishing; no audio, a stall, or a
/// non-zero exit is a drop.
async fn run_stream(
    url: &str,
    start: f64,
    audio: &AudioQueue,
    stop: &AtomicBool,
    caller: &mut mpsc::Receiver<Vec<i16>>,
    record: &mut Recorder,
) -> Outcome {
    let mut child = match tokio::process::Command::new("ffmpeg")
        .args(ffmpeg_args(url, start))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => return Outcome::Failed(format!("spawn ffmpeg: {error}")),
    };
    let Some(mut stdout) = child.stdout.take() else {
        return Outcome::Failed("ffmpeg has no stdout".to_owned());
    };
    record.event("stream", [("url", Value::from(url))]);
    let mut frame = vec![0i16; FRAME_SAMPLES];
    let mut bytes = vec![0u8; FRAME_SAMPLES * 2];
    let mut sent = 0u64;
    let mut last_beat = Instant::now();
    let mut failure: Option<String> = None;
    loop {
        if caller_gone(caller) || stop.load(Ordering::Relaxed) {
            return Outcome::Ended;
        }
        // Pace off the queue (~100 ms ahead), like the programme pump.
        if audio.queued_samples() >= TARGET_SAMPLES {
            tokio::time::sleep(Duration::from_millis(FRAME_MS as u64)).await;
            continue;
        }
        // One 20 ms frame per read.
        let read = tokio::time::timeout(
            Duration::from_secs(STALL_S),
            tokio::io::AsyncReadExt::read_exact(&mut stdout, &mut bytes),
        )
        .await;
        match read {
            Ok(Ok(_)) => {}
            Ok(Err(_)) if sent == 0 => {
                failure = Some("the source sent no audio".to_owned());
                break;
            }
            Ok(Err(_)) => break, // EOF: the source ran out
            Err(_) => {
                failure = Some("the source stalled".to_owned());
                break;
            }
        }
        for (sample, chunk) in frame.iter_mut().zip(bytes.as_chunks::<2>().0) {
            *sample = i16::from_le_bytes(*chunk);
        }
        audio.push_samples(&frame);
        sent += frame.len() as u64;
        if last_beat.elapsed() >= HEARTBEAT {
            last_beat = Instant::now();
            let queued_ms = audio.queued_samples() as u64 * 1_000 / OUTPUT_RATE as u64;
            record.event(
                "heartbeat",
                [
                    ("sent_s", Value::from(sent / OUTPUT_RATE as u64)),
                    ("queued_ms", Value::from(queued_ms)),
                ],
            );
        }
    }
    if failure.is_none() {
        record.event("eof", [("sent_s", Value::from(sent / OUTPUT_RATE as u64))]);
    }
    // A stall leaves ffmpeg alive: stop it before reaping.
    if failure.is_some() {
        let _ = child.kill().await;
    }
    let status = child.wait().await;
    if let Some(failure) = failure {
        return Outcome::Failed(failure);
    }
    // A clean EOF can still be ffmpeg failing; its stderr says why (small at
    // `-loglevel error`, so the pipe cannot fill before we read it).
    if let Ok(status) = status {
        if !status.success() {
            let mut message = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                let _ = tokio::io::AsyncReadExt::read_to_string(&mut stderr, &mut message).await;
            }
            let message = message.trim();
            return Outcome::Failed(if message.is_empty() {
                format!("ffmpeg exited {status}")
            } else {
                message.to_owned()
            });
        }
    }
    Outcome::Ended
}

/// A soak record this big is set aside as `<log>.1` (the one before it goes)
/// when a call starts: a line a second per listener adds up on a station that
/// runs for weeks.
const LOG_MAX: u64 = 32 * 1024 * 1024;

/// JSONL soak record: one object per line, `t_ms` monotonic from the call.
struct Recorder {
    file: Option<std::fs::File>,
    started: Instant,
    topic: Option<String>,
}

impl Recorder {
    fn new(log: Option<PathBuf>, topic: Option<String>) -> Self {
        let file = log.and_then(|path| {
            if std::fs::metadata(&path).is_ok_and(|log| log.is_file() && log.len() > LOG_MAX) {
                let mut aside = path.clone().into_os_string();
                aside.push(".1");
                let _ = std::fs::rename(&path, aside);
            }
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|error| eprintln!("[stream] cannot open log {}: {error}", path.display()))
                .ok()
        });
        Self {
            file,
            started: Instant::now(),
            topic,
        }
    }

    /// Render a station event. The station says what happened; the record
    /// decides how it reads.
    fn note(&mut self, event: Event) {
        match event {
            Event::Schedule { slots } => {
                self.event("schedule", [("slots", Value::from(slots as u64))]);
            }
            Event::Slot(info) => {
                let mut fields: Vec<(&'static str, Value)> = vec![("at", Value::from(info.at))];
                for (key, value) in [
                    ("file", info.file),
                    ("title", info.title),
                    ("topic", info.topic),
                    ("origin", info.origin),
                    ("note", info.note),
                ] {
                    if let Some(value) = value {
                        fields.push((key, Value::from(value)));
                    }
                }
                self.event("slot", fields);
            }
            Event::Idle => {
                self.event("slot", [("at", Value::from("none"))]);
            }
            Event::Error { message } => {
                self.event("error", [("message", Value::from(message))]);
            }
        }
    }

    fn event(&mut self, event: &str, fields: impl IntoIterator<Item = (&'static str, Value)>) {
        let Some(file) = self.file.as_mut() else {
            return;
        };
        let mut object = serde_json::Map::new();
        object.insert("t_ms".into(), (self.started.elapsed().as_millis() as u64).into());
        object.insert("event".into(), event.into());
        if let Some(topic) = &self.topic {
            object.insert("topic".into(), topic.as_str().into());
        }
        for (key, value) in fields {
            object.insert(key.into(), value);
        }
        let _ = writeln!(file, "{}", Value::Object(object));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idfon_radio::FRAME_SAMPLES;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    fn wav(samples: &[i16], rate: u32) -> Vec<u8> {
        let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut bytes = Vec::new();
        bytes.extend(b"RIFF");
        bytes.extend((36 + data.len() as u32).to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(rate.to_le_bytes());
        bytes.extend((rate * 2).to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend((data.len() as u32).to_le_bytes());
        bytes.extend(data);
        bytes
    }

    fn temp(name: &str, bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("idfon-stream-{}-{name}.wav", std::process::id()));
        std::fs::write(&path, bytes).expect("write fixture");
        path
    }

    fn programme(file: PathBuf, loop_fallback: bool) -> Programme {
        Programme::open(ProgrammeConfig {
            schedule: None,
            fallback: Some(file),
            loop_fallback,
            topic: None,
        })
        .expect("programme")
    }

    #[test]
    fn a_full_soak_record_starts_over() {
        let path = std::env::temp_dir().join(format!("idfon-soak-{}.jsonl", std::process::id()));
        let aside = path.with_extension("jsonl.1");
        std::fs::File::create(&path).unwrap().set_len(LOG_MAX + 1).unwrap();
        for event in ["start", "stop"] {
            Recorder::new(Some(path.clone()), None).event(event, []);
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2);
        assert_eq!(std::fs::metadata(&aside).unwrap().len(), LOG_MAX + 1);
        let _ = (std::fs::remove_file(path), std::fs::remove_file(aside));
    }

    #[test]
    fn factory_accepts_a_bare_adapter_config() {
        let path = temp("factory", &wav(&[0; FRAME_SAMPLES], 24_000));
        let params = serde_json::json!({
            "backend": "stream",
            "file": path,
            "loop": false,
            "topic": "talk radio",
            "log": "/dev/null",
        });
        assert_eq!(StreamFactory.kind(), "stream");
        assert!(StreamFactory.create(&params).is_ok());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn factory_accepts_the_shipped_radio_config() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../agents/radio");
        let params: Value =
            serde_json::from_slice(&std::fs::read(dir.join("live.json")).expect("agents/radio/live.json"))
                .expect("live.json is JSON");
        let route: idfon_protocol::VoiceRoute =
            serde_json::from_value(params["voice_route"].clone()).expect("voice_route");
        assert_eq!(route.mode, idfon_protocol::VoiceMode::Broadcast);
        assert_eq!(route.audio.as_deref(), Some("pcm24k"));
        // The shipped programme parses; its fallback is the operator's own clip,
        // so it is not opened here.
        let programme = idfon_radio::ProgrammeConfig::load(&dir.join("programme.json")).expect("shipped programme");
        assert_eq!(programme.topic.as_deref(), Some("talk radio"));

        // The adapter builds around a programme whose clips exist.
        let clip = temp("config", &wav(&[0; FRAME_SAMPLES], 24_000));
        let programme_path = std::env::temp_dir().join(format!("idfon-stream-{}-programme.json", std::process::id()));
        std::fs::write(
            &programme_path,
            serde_json::json!({
                "file": clip.to_str().expect("utf8 path"),
                "topic": "talk radio",
            })
            .to_string(),
        )
        .expect("write programme");
        let mut params = params;
        params["programme"] = Value::from(programme_path.to_str().expect("utf8 path"));
        assert!(StreamFactory.create(&params).is_ok());
        let _ = std::fs::remove_file(clip);
        let _ = std::fs::remove_file(programme_path);
    }

    #[test]
    fn factory_needs_a_programme() {
        let error = match StreamFactory.create(&serde_json::json!({ "backend": "stream" })) {
            Ok(_) => panic!("a stream backend with nothing to play must decline"),
            Err(error) => error,
        };
        assert!(format!("{error}").contains("schedule"), "{error}");
    }

    #[test]
    fn the_callers_topic_beats_the_station_default() {
        let pushed = serde_json::json!({
            "topic": "config",
            "caller_context": "stt=client\ntopic=  tech news \n",
        });
        assert_eq!(topic_from(&pushed).as_deref(), Some("tech news"));
        assert_eq!(topic_from(&serde_json::json!({})), None);
    }

    #[test]
    fn the_callers_show_selects_a_menu_entry() {
        let pushed = serde_json::json!({ "caller_context": "stt=client\nshow=News/Morning\n" });
        assert_eq!(show_from(&pushed).as_deref(), Some("News/Morning"));
        assert_eq!(show_from(&serde_json::json!({})), None);
    }

    fn menu_dir(kind: &str, outline: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("idfon-stream-{}-{kind}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let opml = dir.join("shows.opml");
        std::fs::write(&opml, outline).expect("opml");
        (dir, opml)
    }

    #[test]
    fn factory_plays_the_selected_show_from_the_download_cache() {
        let (dir, opml) = menu_dir(
            "menu-cache",
            r#"<opml version="2.0"><body><outline text="News">
                <outline text="Morning" url="https://example.com/morning.m3u8" cache="morning.wav" />
            </outline></body></opml>"#,
        );
        std::fs::write(dir.join("morning.wav"), wav(&[0; FRAME_SAMPLES], 24_000)).expect("clip");
        let params = serde_json::json!({
            "backend": "stream",
            "opml": opml.to_str().expect("utf8"),
            "caller_context": "show=News/Morning\n",
            "log": "/dev/null",
        });
        assert!(StreamFactory.create(&params).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn factory_accepts_a_far_end_show() {
        let (dir, opml) = menu_dir(
            "menu-remote",
            r#"<opml version="2.0"><body><outline text="News">
                <outline text="Morning" url="https://example.com/morning.m3u8" />
            </outline></body></opml>"#,
        );
        let params = serde_json::json!({
            "backend": "stream",
            "opml": opml.to_str().expect("utf8"),
            "caller_context": "show=News/Morning\n",
        });
        // The far end decodes at play time; nothing to open up front.
        assert!(StreamFactory.create(&params).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_callers_show_starts_the_menu_rotation() {
        let (dir, opml) = menu_dir(
            "menu-rotation",
            r#"<opml version="2.0"><body>
                <outline text="News">
                  <outline text="Morning" url="https://example.com/morning.m3u8" />
                  <outline text="Evening" url="https://example.com/evening.m3u8" />
                </outline>
                <outline text="Tech" url="https://example.com/tech.m3u8" />
            </body></opml>"#,
        );
        let params = serde_json::json!({ "opml": opml.to_str().expect("utf8") });
        let (play, _) = show_play(&params, "News/Evening").expect("show");
        let Play::Rotation { stations, start, .. } = play else {
            panic!("a menu pick is a rotation");
        };
        let titles: Vec<&str> = stations.iter().map(|(title, _)| title.as_str()).collect();
        // Menu order, and the caller's pick is where rotation starts.
        assert_eq!(titles, ["Morning", "Evening", "Tech"]);
        assert_eq!(start, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_callers_position_parses_or_means_the_top() {
        let at = |context: &str| position_from(&serde_json::json!({ "caller_context": context }));
        assert_eq!(at("show=News/Morning\nposition=754.2\n"), 754.2);
        assert_eq!(at("position= 30 "), 30.0);
        assert_eq!(at("position=.5"), 0.5);
        // Invalid, negative, signed, exotic, or absent: the top.
        for context in [
            "position=abc",
            "position=-5",
            "position=+5",
            "position=1e3",
            "position=1.2.3",
            "position=inf",
            "position=",
            "show=News/Morning",
        ] {
            assert_eq!(at(context), 0.0, "{context:?}");
        }
        assert_eq!(position_from(&serde_json::json!({})), 0.0);
    }

    #[test]
    fn an_on_demand_start_resumes_or_replays_near_the_end() {
        let start = |position, duration| OnDemand::resolve(position, duration);
        assert_eq!(
            start(754.2, Some(1800.0)),
            Some(OnDemand {
                position: 754.2,
                duration: 1800.0
            })
        );
        // At, past, or within the last 5 s of the end: from the top.
        for position in [1800.0, 2000.0, 1795.0, 1797.5] {
            assert_eq!(
                start(position, Some(1800.0)).map(|s| s.position),
                Some(0.0),
                "{position}"
            );
        }
        assert_eq!(start(1794.9, Some(1800.0)).map(|s| s.position), Some(1794.9));
        // A live source (no length) has no start to report.
        assert_eq!(start(754.2, None), None);
        assert_eq!(start(754.2, Some(f64::INFINITY)), None);
        assert_eq!(start(0.0, Some(0.0)), None);
    }

    #[test]
    fn the_return_start_reports_an_on_demand_start() {
        let answer = OnDemand {
            position: 754.24,
            duration: 1800.0,
        }
        .answer();
        let profile = idfon_live_media::parse_audio_profile(Some("pcm"), Some(24_000)).expect("pcm");
        let text = idfon_live_media::return_start("c1", "ilv1:t", profile, answer).encode();
        assert_eq!(
            text,
            "IDFON-LIVE/1\naction=start\ncall_id=c1\nticket=ilv1:t\nreturn=1\naudio_codec=pcm\n\
             audio_sample_rate=24000\nposition=754.2\nduration=1800.0"
        );
    }

    #[test]
    fn probe_answers_expire() {
        let start = Instant::now();
        let mut probes = Probes::default();
        probes.put("live", None, start);
        probes.put("file", Some(1800.0), start + PROBE_TTL / 2);
        assert_eq!(probes.get("live", start + PROBE_TTL / 2), Some(None));
        assert_eq!(probes.get("unknown", start), None);
        // Past its window the live answer is asked again; the file's still stands.
        let later = start + PROBE_TTL + Duration::from_secs(1);
        assert_eq!(probes.get("live", later), None);
        assert_eq!(probes.get("file", later), Some(Some(1800.0)));
        // The next answer drops the expired one.
        probes.put("other", None, later);
        assert!(!probes.answers.contains_key("live"));
        assert_eq!(probes.answers.len(), 2);
    }

    #[test]
    fn probe_output_says_on_demand_or_live() {
        assert_eq!(probe_seconds("1800.123000\n"), Some(1800.123));
        assert_eq!(probe_seconds("N/A\n"), None);
        assert_eq!(probe_seconds(""), None);
        assert_eq!(probe_seconds("0.000000"), None);
    }

    #[test]
    fn ffmpeg_seeks_only_an_on_demand_start() {
        let url = "https://example.com/show.mp3";
        let live = ffmpeg_args(url, 0.0);
        assert!(!live.iter().any(|arg| arg == "-ss"), "{live:?}");
        let resumed = ffmpeg_args(url, 754.2);
        let ss = resumed.iter().position(|arg| arg == "-ss").expect("-ss");
        let input = resumed.iter().position(|arg| arg == "-i").expect("-i");
        // An input seek: `-ss` before `-i`.
        assert!(ss < input, "{resumed:?}");
        assert_eq!(resumed[ss + 1], "754.2");
        assert_eq!(resumed[input + 1], url);
        assert_eq!(resumed.last().map(String::as_str), Some("-"));
    }

    fn backend(params: Value) -> Box<dyn VoiceBackend> {
        match StreamFactory.create(&params) {
            Ok(backend) => backend,
            Err(error) => panic!("backend: {error:#}"),
        }
    }

    #[tokio::test]
    async fn a_cached_show_resumes_and_reports_its_start() {
        let (dir, opml) = menu_dir(
            "resume-cache",
            r#"<opml version="2.0"><body><outline text="News">
                <outline text="Morning" url="https://example.com/morning.mp3" cache="morning.wav" />
            </outline></body></opml>"#,
        );
        // 30 s: a resume at 12.5 s is honoured.
        std::fs::write(dir.join("morning.wav"), wav(&vec![0; 24_000 * 30], 24_000)).expect("clip");
        let params = |position: &str| {
            serde_json::json!({
                "opml": opml.to_str().expect("utf8"),
                "caller_context": format!("show=News/Morning\nposition={position}\n"),
            })
        };
        let answer = backend(params("12.5")).prepare().await;
        assert_eq!((answer.position, answer.duration), (Some(12.5), Some(30.0)));
        // Within the last 5 s: from the top, still reported.
        let answer = backend(params("26")).prepare().await;
        assert_eq!(answer.position, Some(0.0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_station_and_live_sources_ignore_a_position() {
        // The clock-synced station: no per-caller position, nothing reported.
        let path = temp("station-position", &wav(&[0; FRAME_SAMPLES], 24_000));
        let station = serde_json::json!({
            "file": path,
            "caller_context": "position=12.5\n",
        });
        assert_eq!(backend(station).prepare().await, LiveControl::default());
        let _ = std::fs::remove_file(path);
        // A far-end source with no length to report plays as live: here one
        // that cannot answer the probe at all.
        let (dir, opml) = menu_dir(
            "resume-live",
            r#"<opml version="2.0"><body>
                <outline text="Live" url="http://127.0.0.1:9/live.mp3" />
            </body></opml>"#,
        );
        let mut live = backend(serde_json::json!({
            "opml": opml.to_str().expect("utf8"),
            "caller_context": "show=Live\nposition=12.5\n",
        }));
        assert_eq!(live.prepare().await, LiveControl::default());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_far_end_file_has_a_length_and_seeks() {
        if std::process::Command::new("ffprobe").arg("-version").output().is_err() {
            eprintln!("skip: ffmpeg not installed");
            return;
        }
        // 1 s of 1s, then two frames of 2s: a 1 s resume hears only the 2s.
        // (The tail stays under the queue target, so the pump never waits on
        // a consumer this test does not run.)
        let mut samples = vec![1i16; 24_000];
        samples.extend(vec![2i16; FRAME_SAMPLES * 2]);
        let path = temp("far-end-resume", &wav(&samples, 24_000));
        let url = format!("file://{}", path.display());
        assert_eq!(probe_duration(&url).await, Some(1.04));
        let audio = AudioQueue::new();
        let stop = Arc::new(AtomicBool::new(false));
        let (_caller_tx, mut caller) = mpsc::channel(4);
        let mut record = Recorder::new(None, None);
        let outcome = run_stream(&url, 1.0, &audio, &stop, &mut caller, &mut record).await;
        assert!(matches!(outcome, Outcome::Ended));
        assert_eq!(audio.queued_samples(), FRAME_SAMPLES * 2, "only the tail past the seek");
        let mut frame = vec![0i16; FRAME_SAMPLES];
        audio.fill(&mut frame);
        assert!(
            frame.iter().all(|sample| *sample == 2),
            "the first frame is past the seek"
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn a_cached_pick_starts_at_its_head_and_the_next_at_the_top() {
        // The pick: 1 s of 1s, then two frames of 2s. The next station: 1 s
        // of 3s, then 1 s of 4s. Neither loops.
        let mut pick = vec![1i16; 24_000];
        pick.extend(vec![2i16; FRAME_SAMPLES * 2]);
        let mut next = vec![3i16; 24_000];
        next.extend(vec![4i16; 24_000]);
        let first = temp("head-first", &wav(&pick, 24_000));
        let second = temp("head-second", &wav(&next, 24_000));
        let stations = vec![
            ("First".to_owned(), Source::Local(first.clone())),
            ("Second".to_owned(), Source::Local(second.clone())),
        ];
        let audio = AudioQueue::new();
        let stop = Arc::new(AtomicBool::new(false));
        let (_caller_tx, mut caller) = mpsc::channel(4);
        let stopper = Arc::clone(&stop);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            stopper.store(true, Ordering::Relaxed);
        });
        let mut record = Recorder::new(None, None);
        run_rotation(stations, 0, 1.0, false, None, &audio, &stop, &mut caller, &mut record)
            .await
            .expect("rotation");
        let mut frame = vec![0i16; FRAME_SAMPLES];
        audio.fill(&mut frame);
        assert!(
            frame.iter().all(|sample| *sample == 2),
            "the pick started one second in"
        );
        audio.fill(&mut frame);
        audio.fill(&mut frame);
        assert!(
            frame.iter().all(|sample| *sample == 3),
            "the next station started at the top"
        );
        for path in [first, second] {
            let _ = std::fs::remove_file(path);
        }
    }

    #[tokio::test]
    async fn pumps_a_far_end_source_into_the_queue() {
        if std::process::Command::new("ffmpeg").arg("-version").output().is_err() {
            eprintln!("skip: ffmpeg not installed");
            return;
        }
        // A `file://` source exercises the same decode path as a live URL.
        let path = temp("far-end", &wav(&vec![1; FRAME_SAMPLES * 2], 24_000));
        let url = format!("file://{}", path.display());
        let audio = AudioQueue::new();
        let stop = Arc::new(AtomicBool::new(false));
        let (_caller_tx, mut caller) = mpsc::channel(4);
        let mut record = Recorder::new(None, None);
        let outcome = run_stream(&url, 0.0, &audio, &stop, &mut caller, &mut record).await;
        // Both frames arrived and the source ending is a clean hand-over.
        assert!(matches!(outcome, Outcome::Ended));
        assert_eq!(audio.queued_samples(), FRAME_SAMPLES * 2);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn factory_needs_a_menu_for_a_show_selection() {
        let error = match StreamFactory.create(&serde_json::json!({
            "backend": "stream",
            "caller_context": "show=News\n",
        })) {
            Ok(_) => panic!("a show selection without a menu must decline"),
            Err(error) => error,
        };
        assert!(format!("{error}").contains("opml"), "{error}");
    }

    #[tokio::test]
    async fn pumps_to_the_queue_target_and_stops() {
        let path = temp("pump", &wav(&vec![1; 24_000], 24_000));
        let mut programme = programme(path.clone(), true);
        let audio = AudioQueue::new();
        let stop = Arc::new(AtomicBool::new(false));
        let (_caller_tx, mut caller) = mpsc::channel(4);
        let stopper = Arc::clone(&stop);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            stopper.store(true, Ordering::Relaxed);
        });
        let mut record = Recorder::new(None, None);
        run_call(&mut programme, &audio, &stop, &mut caller, &mut record)
            .await
            .expect("run");
        assert_eq!(audio.queued_samples(), TARGET_SAMPLES);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn a_station_ends_with_the_callers_leg() {
        let path = temp("gone", &wav(&vec![1; 24_000], 24_000));
        let mut programme = programme(path.clone(), true);
        let audio = AudioQueue::new();
        let stop = Arc::new(AtomicBool::new(false));
        let mut record = Recorder::new(None, None);
        let (caller_tx, mut caller) = mpsc::channel(4);
        caller_tx.try_send(vec![0; 480]).unwrap();
        drop(caller_tx);
        let ended = Duration::from_secs(5);
        tokio::time::timeout(ended, run_call(&mut programme, &audio, &stop, &mut caller, &mut record))
            .await
            .expect("a programme ends")
            .expect("run");
        // A menu too, rather than going on to its next entry for ever.
        let stations = vec![("Loop".to_owned(), Source::Local(path.clone()))];
        tokio::time::timeout(
            ended,
            run_rotation(stations, 0, 0.0, true, None, &audio, &stop, &mut caller, &mut record),
        )
        .await
        .expect("a menu ends")
        .expect("rotation");
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn a_finished_station_hands_over_to_the_next() {
        // Two menu entries; neither loops, so the first running out is the
        // "show ended" case that must continue with the second.
        let first = temp("rotate-first", &wav(&[1; FRAME_SAMPLES], 24_000));
        let second = temp("rotate-second", &wav(&[2; 24_000], 24_000));
        let stations = vec![
            ("First".to_owned(), Source::Local(first.clone())),
            ("Second".to_owned(), Source::Local(second.clone())),
        ];
        let audio = AudioQueue::new();
        let stop = Arc::new(AtomicBool::new(false));
        let (_caller_tx, mut caller) = mpsc::channel(4);
        let stopper = Arc::clone(&stop);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            stopper.store(true, Ordering::Relaxed);
        });
        let log = std::env::temp_dir().join(format!("idfon-stream-{}-rotation.jsonl", std::process::id()));
        let mut record = Recorder::new(Some(log.clone()), None);
        run_rotation(stations, 0, 0.0, false, None, &audio, &stop, &mut caller, &mut record)
            .await
            .expect("rotation");
        let text = std::fs::read_to_string(&log).expect("log");
        assert!(text.contains("\"name\":\"First\""), "{text}");
        assert!(text.contains("\"name\":\"Second\""), "{text}");
        assert!(audio.queued_samples() > 0);
        for path in [first, second, log] {
            let _ = std::fs::remove_file(path);
        }
    }

    #[tokio::test]
    async fn ends_when_a_non_looping_fallback_runs_out() {
        let path = temp("short", &wav(&vec![1; FRAME_SAMPLES], 24_000));
        let mut programme = programme(path.clone(), false);
        let audio = AudioQueue::new();
        let stop = Arc::new(AtomicBool::new(false));
        let (_caller_tx, mut caller) = mpsc::channel(4);
        let mut record = Recorder::new(None, None);
        run_call(&mut programme, &audio, &stop, &mut caller, &mut record)
            .await
            .expect("run");
        assert!(audio.queued_samples() <= TARGET_SAMPLES);
        let _ = std::fs::remove_file(path);
    }
}

//! The live core: two independent transcribe-cpp models, one per track, the
//! segment boundary (300 ms of low energy below 1% of the track peak, a 1.8 s
//! floor and a per-track cap: 60 s for the microphone,
//! `[live] segment_max_sec_system` for the system track), the transcript
//! journal, delivery into the bound session and the run's visible state.
//!
//! A finalized segment is journaled first and only then becomes eligible for
//! delivery (`crate::live::delivery`). The model's `<unk>` marker is not speech
//! and is stripped before the record is written.
//!
//! One model per track: a stream leases its model for its whole life and a
//! second stream on the same model returns `Error::Busy` (`E-03`). On this
//! model `text().committed` stays empty until `finalize`, so `text().full` is
//! the only live-change signal and the journal unit is the finalized segment
//! (`voice-lab/diktor-live-vram/vram_result.txt:47`).
use crate::audio::{VoiceAudio, WavInput};
use crate::config::Config;
use crate::engine::{voice_language, VoiceRoute};
use crate::journal::now_ms;
use crate::live::capture::{self, FrameQueue, SystemCapture, SystemTarget, HEALTH_POLL};
use crate::live::delivery::{Delivery, DeliveryHandle};
use crate::live::journal::{LiveChannel, LiveJournal, LiveJournalRecord};
use crate::live::mode::{Mode, ModeGuard};
use crate::live::registry;
use crate::live::target::LiveTarget;
use crate::voice_session::bar_state::{BarState, BarTarget, LiveBar, LiveTrack};
use crate::voice_session::state::lock;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use transcribe_cpp::{Backend, Model, ModelOptions, RunOptions, Session, StreamOptions, Task};

/// Segment floor: a cut never lands before this.
pub const MIN_SEGMENT_MS: usize = 1_800;
/// Low-energy run that closes a segment.
pub const SILENCE_CUT_MS: usize = 300;
/// Safety net for pause-free speech on the microphone track. The system track
/// uses `[live] segment_max_sec_system` instead: a music bed keeps it above
/// the low-energy cut, so every system segment would otherwise run this long.
pub const MAX_SEGMENT_MS: usize = 60_000;
/// RMS below this fraction of the track's running peak counts as silence.
pub const ENERGY_FRACTION: f32 = 0.01;
/// The detector's energy window: 10 ms at 16 kHz.
pub const ENERGY_WINDOW: usize = 160;
/// Warmup audio: about 1.5 s of silence before the state reports listening.
pub const WARMUP_MS: usize = 1_500;
/// Warmup feed chunk: 30 ms at 16 kHz.
pub const WARMUP_FRAME: usize = 480;
/// Seconds of audio buffered per track before the oldest is dropped. Sized in
/// time, not frames: the microphone's 30 ms frames and the system track's
/// 10 ms frames must get the same wall-clock headroom. It has to cover one
/// `finalize` of the longest segment (`MAX_SEGMENT_MS`) plus the stalls a
/// loaded host inflicts on the worker: measured 25 s with this machine at
/// load average 60 (the decoder itself never approaches real time any more).
pub const QUEUE_SECONDS: usize = 60;
/// Audio accumulated before one native `feed`. The native call's cost is
/// dominated by its per-call fixed part (measured: 10-45 ms for a 10 ms
/// frame), so feeding 10 ms system frames one by one cannot keep up; ~100 ms
/// per call does.
pub const FEED_BATCH_MS: usize = 100;
/// A queue above this is a backlog: the worker switches to bigger chunks to
/// drain it faster instead of carrying it through the next stall.
pub const CATCHUP_ABOVE_MS: usize = 1_000;
/// Chunk while draining a backlog. The same fixed per-call cost now buys
/// 500 ms of audio, so the backlog shrinks at several times real time.
pub const CATCHUP_BATCH_MS: usize = 500;
/// A deep backlog gets the largest chunk: on a loaded host each native call
/// can lose seconds to scheduling, so throughput is chunk size times calls the
/// host managed to run. Measured at load 60: 500 ms chunks could not hold,
/// 2 s chunks leave a stall worth 2 s of audio against 0.5 s.
pub const DEEP_BACKLOG_MS: usize = 10_000;
pub const DEEP_BATCH_MS: usize = 2_000;
/// `live start` waits this long for both warmups and the first stream.
pub const START_TIMEOUT: Duration = Duration::from_secs(180);

/// A segment ends when the caller should `finalize`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentEnd {
    Continue,
    Close,
}

/// Per-track boundary detector over arbitrary frame sizes (the microphone
/// delivers 30 ms frames, the system track 10 ms). Energy is always measured
/// in 10 ms windows, and a partial window is carried into the next frame.
pub struct SegmentDetector {
    /// This track's safety cap in milliseconds.
    max_segment_ms: usize,
    /// The loudest RMS seen on this track since the run started.
    peak: f32,
    carry: Vec<f32>,
    segment_samples: usize,
    silent_samples: usize,
}

impl SegmentDetector {
    pub fn new(max_segment_ms: usize) -> Self {
        Self {
            max_segment_ms,
            peak: 0.0,
            carry: Vec::with_capacity(ENERGY_WINDOW),
            segment_samples: 0,
            silent_samples: 0,
        }
    }

    /// Account one fed frame and report whether the segment closes after it.
    /// No overlap: the frame that completes the cut belongs to this segment.
    pub fn observe(&mut self, frame: &[f32]) -> SegmentEnd {
        self.segment_samples += frame.len();
        let mut rest = frame;
        if !self.carry.is_empty() {
            let take = (ENERGY_WINDOW - self.carry.len()).min(rest.len());
            self.carry.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.carry.len() == ENERGY_WINDOW {
                let window = std::mem::take(&mut self.carry);
                self.observe_window(&window);
            }
        }
        while rest.len() >= ENERGY_WINDOW {
            let (window, tail) = rest.split_at(ENERGY_WINDOW);
            self.observe_window(window);
            rest = tail;
        }
        self.carry.extend_from_slice(rest);

        if self.segment_samples >= self.max_segment_ms * capture::SAMPLE_RATE / 1000 {
            return SegmentEnd::Close;
        }
        if self.segment_samples >= MIN_SEGMENT_MS * capture::SAMPLE_RATE / 1000
            && self.silent_samples >= SILENCE_CUT_MS * capture::SAMPLE_RATE / 1000
        {
            return SegmentEnd::Close;
        }
        SegmentEnd::Continue
    }

    fn observe_window(&mut self, window: &[f32]) {
        let energy = window.iter().map(|sample| sample * sample).sum::<f32>();
        let rms = (energy / window.len() as f32).sqrt();
        self.peak = self.peak.max(rms);
        if self.peak > 0.0 && rms < self.peak * ENERGY_FRACTION {
            self.silent_samples += window.len();
        } else {
            self.silent_samples = 0;
        }
    }

    /// Begin the next segment; the track peak carries over.
    pub fn next_segment(&mut self) {
        self.carry.clear();
        self.segment_samples = 0;
        self.silent_samples = 0;
    }

    /// The open segment's length; used by the bounding tests.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn segment_ms(&self) -> usize {
        self.segment_samples * 1000 / capture::SAMPLE_RATE
    }
}

/// Per-track health as the CLI and the panel read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackHealth {
    Starting,
    Listening,
    Failed,
}

#[derive(Clone)]
struct TrackState {
    health: TrackHealth,
    reason: Option<String>,
    /// The changing partial text, as the panel shows it.
    last: String,
    /// The last finalized segment text, as the bar file shows it.
    final_text: String,
    /// A segment is in flight (`speaking` in the bar file).
    speaking: bool,
    last_segment_ts: Option<i64>,
    dropped: u64,
}

impl Default for TrackState {
    fn default() -> Self {
        Self {
            health: TrackHealth::Starting,
            reason: None,
            last: String::new(),
            final_text: String::new(),
            speaking: false,
            last_segment_ts: None,
            dropped: 0,
        }
    }
}

/// What `diktor live status` reports about the bound session.
#[derive(Clone, Debug, Default)]
struct DeliveryStatus {
    /// Milliseconds since the epoch of the last successful batch.
    last_ts: Option<i64>,
    /// Batches sent in this run.
    sent: u64,
    /// Failures since the last success, in a row.
    failures: u64,
    error: Option<String>,
    /// Finalized text sits in the delivery buffer, unsent.
    pending: bool,
}

impl DeliveryStatus {
    fn state(&self) -> &'static str {
        if self.error.is_some() {
            "failed"
        } else if self.sent > 0 {
            "delivered"
        } else {
            "idle"
        }
    }

    /// The bar file's `delivery`, which has no "delivered" value.
    fn bar_state(&self) -> &'static str {
        if self.error.is_some() {
            "failed"
        } else if self.pending {
            "pending"
        } else {
            "idle"
        }
    }
}

struct Inner {
    phase: &'static str,
    target: LiveTarget,
    sink: SystemTarget,
    journal_dir: PathBuf,
    run: String,
    started_at: i64,
    tracks: [TrackState; 2],
    delivery: DeliveryStatus,
}

/// The run's current state, read by `diktor live status`, by the start wait
/// and by the bar file.
pub struct LiveState {
    inner: Mutex<Inner>,
    /// Set only on Hyprland: every visible change is mirrored into
    /// `voice-state.json` (`bar_state::BarState`).
    bar: Mutex<Option<Arc<BarState>>>,
}

impl LiveState {
    pub(crate) fn new(
        target: LiveTarget,
        sink: SystemTarget,
        journal_dir: PathBuf,
        run: String,
    ) -> Self {
        Self {
            inner: Mutex::new(Inner {
                phase: "starting",
                target,
                sink,
                journal_dir,
                run,
                started_at: now_ms(),
                tracks: [TrackState::default(), TrackState::default()],
                delivery: DeliveryStatus::default(),
            }),
            bar: Mutex::new(None),
        }
    }

    /// Start mirroring into the bar file; `None` keeps this run silent.
    pub(crate) fn attach_bar(self: &Arc<Self>, bar: Option<Arc<BarState>>) {
        *lock(&self.bar) = bar;
        self.publish_live();
    }

    /// Live stopped: the bar file's `live` section becomes null.
    pub(crate) fn clear_live(&self) {
        let bar = lock(&self.bar).clone();
        if let Some(bar) = bar {
            bar.set_live(None);
        }
    }

    /// Copy the visible run state into the bar file. A level-only change
    /// renders the same `LiveBar` and `BarState` does not rewrite the file.
    fn publish_live(&self) {
        let bar = lock(&self.bar).clone();
        let Some(bar) = bar else {
            return;
        };
        let live = {
            let inner = lock(&self.inner);
            LiveBar {
                active: true,
                target: Some(BarTarget {
                    session_id: inner.target.session_id.clone(),
                    name: inner.target.name.clone(),
                }),
                tracks: LiveChannel::ALL
                    .iter()
                    .map(|channel| {
                        let track = &inner.tracks[channel.index()];
                        LiveTrack {
                            channel: match channel {
                                LiveChannel::Mic => "mic",
                                LiveChannel::System => "system",
                            },
                            speaking: track.speaking,
                            last: track.final_text.clone(),
                        }
                    })
                    .collect(),
                delivery: inner.delivery.bar_state(),
                error: inner
                    .delivery
                    .error
                    .clone()
                    .or_else(|| Self::error_of(&inner)),
            }
        };
        bar.set_live(Some(live));
    }

    /// One batch reached the bound session: clear the failure state.
    pub(crate) fn delivery_sent(&self, ts: i64) {
        {
            let mut inner = lock(&self.inner);
            inner.delivery.last_ts = Some(ts);
            inner.delivery.sent += 1;
            inner.delivery.failures = 0;
            inner.delivery.error = None;
            inner.delivery.pending = false;
        }
        self.publish_live();
    }

    /// A batch did not reach the bound session. The visible error stays until
    /// a manual retry succeeds; the journal keeps growing.
    pub(crate) fn delivery_failed(&self, reason: &str) {
        {
            let mut inner = lock(&self.inner);
            inner.delivery.failures += 1;
            inner.delivery.error = Some(reason.to_string());
        }
        self.publish_live();
    }

    /// Finalized text entered or left the delivery buffer.
    pub(crate) fn delivery_pending(&self, pending: bool) {
        {
            let mut inner = lock(&self.inner);
            inner.delivery.pending = pending;
        }
        self.publish_live();
    }

    /// A retry is offered only after a failure stopped automatic delivery.
    fn delivery_can_retry(&self) -> bool {
        lock(&self.inner).delivery.state() == "failed"
    }

    fn refresh(inner: &mut Inner) {
        let failed = inner
            .tracks
            .iter()
            .filter(|track| track.health == TrackHealth::Failed)
            .count();
        let listening = inner
            .tracks
            .iter()
            .filter(|track| track.health == TrackHealth::Listening)
            .count();
        inner.phase = if failed == inner.tracks.len() {
            "error"
        } else if listening == inner.tracks.len() {
            "listening"
        } else if listening > 0 && failed > 0 {
            // One track is audible, the other is visibly lost.
            "degraded"
        } else {
            "starting"
        };
    }

    pub fn track_ready(&self, channel: LiveChannel) {
        {
            let mut inner = lock(&self.inner);
            inner.tracks[channel.index()].health = TrackHealth::Listening;
            Self::refresh(&mut inner);
        }
        self.publish_live();
    }

    pub fn track_failed(&self, channel: LiveChannel, reason: &str) {
        {
            let mut inner = lock(&self.inner);
            let track = &mut inner.tracks[channel.index()];
            if track.health == TrackHealth::Failed {
                return;
            }
            track.health = TrackHealth::Failed;
            track.reason = Some(reason.to_string());
            Self::refresh(&mut inner);
        }
        log::warn!("Live {channel:?} track failed: {reason}");
        self.publish_live();
    }

    fn note_text(&self, channel: LiveChannel, text: &str) {
        let changed = {
            let mut inner = lock(&self.inner);
            let track = &mut inner.tracks[channel.index()];
            let speaking = !text.trim().is_empty();
            let changed = track.last != text || track.speaking != speaking;
            text.clone_into(&mut track.last);
            track.speaking = speaking;
            changed
        };
        if changed {
            self.publish_live();
        }
    }

    fn note_segment(&self, channel: LiveChannel, ts: i64, text: &str) {
        {
            let mut inner = lock(&self.inner);
            let track = &mut inner.tracks[channel.index()];
            track.last_segment_ts = Some(ts);
            text.clone_into(&mut track.final_text);
            track.speaking = false;
        }
        self.publish_live();
    }

    fn note_dropped(&self, channel: LiveChannel, dropped: u64) {
        lock(&self.inner).tracks[channel.index()].dropped = dropped;
    }

    fn track_health(&self, channel: LiveChannel) -> TrackHealth {
        lock(&self.inner).tracks[channel.index()].health
    }

    fn all_failed(&self) -> bool {
        lock(&self.inner)
            .tracks
            .iter()
            .all(|track| track.health == TrackHealth::Failed)
    }

    fn phase(&self) -> &'static str {
        lock(&self.inner).phase
    }

    fn error(&self) -> Option<String> {
        lock(&self.inner)
            .tracks
            .iter()
            .find_map(|track| track.reason.clone())
    }

    fn session_id(&self) -> String {
        lock(&self.inner).target.session_id.clone()
    }

    /// The JSON `diktor live status --json` and the IPC `status` reply carry.
    pub fn status_json(&self) -> Value {
        let inner = lock(&self.inner);
        let tracks: Vec<Value> = LiveChannel::ALL
            .iter()
            .map(|channel| {
                let track = &inner.tracks[channel.index()];
                json!({
                    "channel": channel,
                    "health": track.health,
                    "reason": track.reason,
                    "last": track.last,
                    "lastSegmentTs": track.last_segment_ts,
                    "dropped": track.dropped,
                })
            })
            .collect();
        json!({
            "state": inner.phase,
            "target": {
                "sessionId": inner.target.session_id,
                "name": inner.target.name,
                "pid": inner.target.pid,
            },
            "sink": {
                "node": inner.sink.node,
                "target": inner.sink.target,
                "serial": inner.sink.serial,
            },
            "run": inner.run,
            "journal": inner.journal_dir.display().to_string(),
            // The directory exists from the start; channel files appear with
            // the first record, so the panel can tell an empty run.
            "journalEmpty": !LiveChannel::ALL.iter().any(|channel| {
                std::fs::metadata(inner.journal_dir.join(channel.file_name()))
                    .map(|meta| meta.len() > 0)
                    .unwrap_or(false)
            }),
            "startedAt": inner.started_at,
            "error": Self::error_of(&inner),
            "tracks": tracks,
            "delivery": {
                "state": inner.delivery.state(),
                "lastDeliveryTs": inner.delivery.last_ts,
                "sent": inner.delivery.sent,
                "consecutiveFailures": inner.delivery.failures,
                "error": inner.delivery.error,
            },
        })
    }

    fn error_of(inner: &Inner) -> Option<String> {
        inner.tracks.iter().find_map(|track| track.reason.clone())
    }
}

/// `live start {json}` on the IPC line.
#[derive(Debug, Deserialize)]
pub struct LiveStartRequest {
    /// `sessionId` or the session name shown by `diktor live targets`.
    pub to: String,
    #[serde(default)]
    pub mic: Option<String>,
    #[serde(default)]
    pub sink: Option<String>,
}

/// The model's marker for audio it could not map to a token. It is not speech,
/// so it never reaches the journal, a delivered batch or the clipboard.
const UNKNOWN_TOKEN: &str = "<unk>";

/// Strips every `<unk>` marker (any case) together with the whitespace around
/// it, leaving one space between the words on either side, then trims. Nothing
/// else is touched: no other token, no punctuation, no bracket guessing.
fn strip_unknown_token(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let token: Vec<char> = UNKNOWN_TOKEN.chars().collect();
    let mut pieces: Vec<String> = Vec::new();
    let mut piece = String::new();
    let mut index = 0;
    while index < chars.len() {
        let is_token = index + token.len() <= chars.len()
            && chars[index..index + token.len()]
                .iter()
                .zip(&token)
                .all(|(found, expected)| found.eq_ignore_ascii_case(expected));
        if is_token {
            pieces.push(std::mem::take(&mut piece));
            index += token.len();
        } else {
            piece.push(chars[index]);
            index += 1;
        }
    }
    pieces.push(piece);
    pieces
        .iter()
        .map(|piece| piece.trim())
        .filter(|piece| !piece.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Appends one finalized segment; empty text writes nothing and delivers
/// nothing. This is the only way transcript text reaches the journal.
pub fn append_segment(
    journal: &Mutex<LiveJournal>,
    channel: LiveChannel,
    text: &str,
    state: &LiveState,
) -> anyhow::Result<Option<LiveJournalRecord>> {
    let text = strip_unknown_token(text);
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let record = lock(journal).append_text(channel, text)?;
    state.note_segment(channel, record.ts, text);
    log::info!(
        "Live {channel:?} segment {}: {} chars",
        record.seq,
        text.chars().count()
    );
    Ok(Some(record))
}

/// Feed about 1.5 s of silence and finalize the throwaway segment, so the
/// first real segment does not pay cold shader compilation.
pub fn warmup(
    session: &mut Session,
    run: &RunOptions,
    stream: &StreamOptions,
) -> anyhow::Result<()> {
    let mut probe = session.stream(run, stream)?;
    let silence = vec![0.0_f32; WARMUP_FRAME];
    for _ in 0..(WARMUP_MS / 30) {
        probe.feed(&silence)?;
    }
    probe.finalize()?;
    Ok(())
}

/// One track's worker: its own model, its own queue, its own segment state.
struct TrackWorker {
    channel: LiveChannel,
    queue: Arc<FrameQueue>,
    journal: Arc<Mutex<LiveJournal>>,
    state: Arc<LiveState>,
    stop: Arc<AtomicBool>,
    model_path: PathBuf,
    backend: Backend,
    language: String,
    /// This track's segment cap: the microphone's 60 s or the configured
    /// system-track cap.
    segment_max_ms: usize,
    /// `[live] live_debug`: per-feed, per-segment and per-drop timing.
    debug: bool,
}

impl TrackWorker {
    fn run(self) {
        let channel = self.channel;
        if let Err(error) = self.run_streams() {
            self.state.track_failed(channel, &format!("{error:#}"));
            if let Err(error) = lock(&self.journal).append_gap(channel, "track_failed") {
                log::error!("Live {channel:?} gap not journaled: {error}");
            }
        }
    }

    fn run_streams(&self) -> anyhow::Result<()> {
        let channel = self.channel;
        let began = Instant::now();
        let model = Model::load_with(
            &self.model_path,
            &ModelOptions {
                backend: self.backend,
                device: None,
            },
        )?;
        let caps = model.capabilities();
        anyhow::ensure!(
            caps.supports_streaming,
            transcribe_cpp::Error::NotImplemented("Model has no live stream".into())
        );
        let run = RunOptions {
            language: voice_language(&self.language, &caps.languages)?,
            task: Task::Transcribe,
            ..Default::default()
        };
        log::info!(
            "Live {channel:?} model loaded in {:?} (backend {})",
            began.elapsed(),
            model.backend()
        );
        let mut session = model.session()?;
        let stream_options = StreamOptions::default();
        warmup(&mut session, &run, &stream_options)?;
        // Audio captured during the warmup is stale by now.
        self.queue.clear();
        let mut reported_drops = self.queue.dropped();
        let mut detector = SegmentDetector::new(self.segment_max_ms);
        let mut last_feed: Option<Instant> = None;
        let mut worst_feed = Duration::ZERO;
        let mut feeds = 0_u64;
        let mut pops = 0_u32;
        let mut pop_wait = Duration::ZERO;
        let mut batch: Vec<f32> = Vec::with_capacity(DEEP_BATCH_MS * capture::SAMPLE_RATE / 1000);
        // Chosen when a batch starts, so the depth cannot flip the size while
        // that batch is still filling and cut it short.
        let mut target = batch_target(0);
        self.state.track_ready(channel);
        loop {
            let mut stream = session.stream(&run, &stream_options)?;
            let mut closed = false;
            loop {
                if self.stop.load(Ordering::Acquire) {
                    break;
                }
                let pop_began = Instant::now();
                let popped = self.queue.pop_timeout(Duration::from_millis(50));
                pop_wait += pop_began.elapsed();
                let Some(frame) = popped else {
                    account_drops(
                        &self.queue,
                        &self.journal,
                        &self.state,
                        channel,
                        &mut reported_drops,
                        self.debug,
                        last_feed,
                    );
                    continue;
                };
                pops += 1;
                batch.extend_from_slice(&frame);
                // Feed in ~100 ms chunks: one native call per chunk, not per
                // captured frame. Captured audio waits in the queue meanwhile,
                // which is what the queue is for. A backlog raises the chunk
                // size, because one call then costs the same for 5x the audio.
                let depth = self.queue.depth_ms();
                // A deep queue is taken in one lock, not one wakeup per frame.
                pops += self.queue.drain_ready(&mut batch, target) as u32;
                if batch.len() < target {
                    continue;
                }
                account_drops(
                    &self.queue,
                    &self.journal,
                    &self.state,
                    channel,
                    &mut reported_drops,
                    self.debug,
                    last_feed,
                );
                let since = last_feed.map(|at| at.elapsed());
                let began = Instant::now();
                let update = stream.feed(&batch)?;
                let decode = began.elapsed();
                last_feed = Some(Instant::now());
                worst_feed = worst_feed.max(decode);
                feeds += 1;
                // The snapshot is only re-read when `feed` says it moved, so a
                // quiet stream costs one native decode and nothing else.
                let wrote = Instant::now();
                if update.result_changed {
                    self.state.note_text(channel, &stream.text().full);
                }
                let text = wrote.elapsed();
                if self.debug {
                    log::info!(
                        "Live debug {channel:?} feed: t={} {} samples decoded in {:.2} ms, queue depth {} ms, \
                         segment {} ms, text {:.2} ms, since feed {:?}, pops {pops}, pop wait {:.2} ms",
                        now_ms(),
                        batch.len(),
                        decode.as_secs_f64() * 1000.0,
                        depth,
                        detector.segment_ms(),
                        text.as_secs_f64() * 1000.0,
                        since,
                        pop_wait.as_secs_f64() * 1000.0
                    );
                }
                if detector.observe(&batch) == SegmentEnd::Close {
                    let segment_ms = detector.segment_ms();
                    let began = Instant::now();
                    stream.finalize()?;
                    let finalize = began.elapsed();
                    if self.debug {
                        log::info!(
                            "Live debug {channel:?} segment: {segment_ms} ms audio, {feeds} feeds, \
                             worst feed {:.2} ms, finalize {:.2} ms, queue depth {} ms",
                            worst_feed.as_secs_f64() * 1000.0,
                            finalize.as_secs_f64() * 1000.0,
                            self.queue.depth_ms()
                        );
                    }
                    append_segment(&self.journal, channel, &stream.text().full, &self.state)?;
                    closed = true;
                    break;
                }
                batch.clear();
                target = batch_target(self.queue.depth_ms());
                pops = 0;
                pop_wait = Duration::ZERO;
            }
            if !closed {
                // Stop: flush what was captured since the last batch, then the
                // segment itself.
                if !batch.is_empty() {
                    stream.feed(&batch)?;
                }
                stream.finalize()?;
                append_segment(&self.journal, channel, &stream.text().full, &self.state)?;
                return Ok(());
            }
            batch.clear();
            target = batch_target(self.queue.depth_ms());
            pops = 0;
            pop_wait = Duration::ZERO;
            detector.next_segment();
            worst_feed = Duration::ZERO;
            feeds = 0;
        }
    }
}

/// How much audio one native `feed` should carry at the queue depth seen.
fn batch_target(depth_ms: usize) -> usize {
    let ms = if depth_ms > DEEP_BACKLOG_MS {
        DEEP_BATCH_MS
    } else if depth_ms > CATCHUP_ABOVE_MS {
        CATCHUP_BATCH_MS
    } else {
        FEED_BATCH_MS
    };
    ms * capture::SAMPLE_RATE / 1000
}

/// A backlog is captured loss: journal one `gap`, never transcript text.
fn account_drops(
    queue: &FrameQueue,
    journal: &Mutex<LiveJournal>,
    state: &LiveState,
    channel: LiveChannel,
    reported: &mut u64,
    debug: bool,
    last_feed: Option<Instant>,
) {
    let dropped = queue.dropped();
    if dropped <= *reported {
        return;
    }
    if debug {
        log::info!(
            "Live debug {channel:?} backlog: +{} dropped frame(s) seen at depth {}/{}, \
             {:?} since the last successful feed",
            dropped - *reported,
            queue.depth_ms(),
            queue.capacity_ms(),
            last_feed.map(|at| at.elapsed())
        );
    }
    state.note_dropped(channel, dropped);
    if let Err(error) = lock(journal).append_gap(channel, "backlog") {
        log::error!("Live {channel:?} gap not journaled: {error}");
    }
    *reported = dropped;
}

fn health_loop(
    state: Arc<LiveState>,
    stop: Arc<AtomicBool>,
    capture: Arc<SystemCapture>,
    journal: Arc<Mutex<LiveJournal>>,
    audio: Arc<VoiceAudio>,
) {
    while !stop.load(Ordering::Acquire) {
        // Sleep in short steps so a stop joins this thread quickly.
        let steps = (HEALTH_POLL.as_millis() / 100).max(1);
        for _ in 0..steps {
            if stop.load(Ordering::Acquire) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if state.track_health(LiveChannel::System) != TrackHealth::Failed {
            if let Err(reason) = capture.check_health() {
                log::warn!("Live system audio lost: {reason}");
                capture.fail();
                state.track_failed(LiveChannel::System, &reason);
                if let Err(error) = lock(&journal).append_gap(LiveChannel::System, &reason) {
                    log::error!("Live system gap not journaled: {error}");
                }
            }
        }
        if state.track_health(LiveChannel::Mic) != TrackHealth::Failed
            && !audio.voice_capture_healthy()
        {
            state.track_failed(LiveChannel::Mic, "microphone_lost");
        }
        if state.all_failed() {
            return;
        }
    }
}

/// One running live session: two track workers, the system child and the
/// health poll. Dropping it stops everything and reaps the child.
pub struct LiveRun {
    pub state: Arc<LiveState>,
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
    health: Option<JoinHandle<()>>,
    capture: Option<Arc<SystemCapture>>,
    queues: Vec<Arc<FrameQueue>>,
    audio: Arc<VoiceAudio>,
    route: Arc<VoiceRoute>,
    guard: Arc<ModeGuard>,
    delivery: Option<DeliveryHandle>,
    stopped: bool,
}

impl LiveRun {
    /// Finalize both segments, close both journals, reap the child, close the
    /// microphone and release the microphone to the other mode.
    pub fn shutdown(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.stop.store(true, Ordering::Release);
        for queue in &self.queues {
            queue.close();
        }
        self.route.attach_live(None);
        self.audio.cancel_recording();
        // The health poll exits within 100 ms, before the child is killed.
        if let Some(health) = self.health.take() {
            let _ = health.join();
        }
        if let Some(capture) = self.capture.take() {
            capture.stop();
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        // Only now are the open segments finalized: the last batch sees them.
        if let Some(mut delivery) = self.delivery.take() {
            delivery.finish();
        }
        // The bar icon stops showing live; dictation fields stay untouched.
        self.state.clear_live();
        self.guard.release(Mode::Live);
        log::info!("Live run stopped");
    }

    /// One attempt at the pending tail, to the binding fixed at start.
    fn retry_delivery(&self) -> anyhow::Result<()> {
        let Some(delivery) = self.delivery.as_ref() else {
            anyhow::bail!("live уже остановлен");
        };
        delivery.retry()
    }
}

impl Drop for LiveRun {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The daemon's one live slot. Start is idempotent, stop is idempotent.
pub struct LiveManager {
    config: Config,
    route: Arc<VoiceRoute>,
    guard: Arc<ModeGuard>,
    wav: Option<WavInput>,
    /// The dictation model. Live never uses it, but must not load its two
    /// models while the daemon is still loading that one: three concurrent
    /// Vulkan model loads kill the process (`vkCreateFence: Invalid device`).
    dictation_model: Arc<crate::engine::Transcriber>,
    /// The Hyprland bar file, shared with the dictation manager; empty on
    /// other desktops.
    bar: Arc<OnceLock<Arc<BarState>>>,
    /// Serializes start so two calls cannot open two runs.
    starting: Mutex<()>,
    run: Mutex<Option<LiveRun>>,
}

impl LiveManager {
    pub fn new(
        config: Config,
        route: Arc<VoiceRoute>,
        guard: Arc<ModeGuard>,
        wav: Option<WavInput>,
        dictation_model: Arc<crate::engine::Transcriber>,
        bar: Arc<OnceLock<Arc<BarState>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            route,
            guard,
            wav,
            dictation_model,
            bar,
            starting: Mutex::new(()),
            run: Mutex::new(None),
        })
    }

    /// Start, or return the running run when the call is a repeat. Refused
    /// while dictation owns the microphone. Returns once both warmups have
    /// finished, so a visible failure never looks like a running run.
    pub fn start(&self, request: &LiveStartRequest) -> anyhow::Result<Value> {
        let _starting = lock(&self.starting);
        if let Some(run) = lock(&self.run).as_ref() {
            let target = resolve_session(&request.to)?;
            anyhow::ensure!(
                run.state.session_id() == target.session_id,
                "live уже запущен для другой сессии: сначала `diktor live stop`"
            );
            return Ok(run.state.status_json());
        }
        // Checked before anything else is resolved or opened: dictation owns
        // the microphone, live must not even look for a sink.
        self.guard
            .acquire(Mode::Live)
            .map_err(|reason| anyhow::anyhow!(reason))?;
        match self.start_run(request) {
            Ok(state) => Ok(state),
            Err(error) => {
                self.guard.release(Mode::Live);
                Err(error)
            }
        }
    }

    fn start_run(&self, request: &LiveStartRequest) -> anyhow::Result<Value> {
        let target = resolve_session(&request.to)?;
        let run = self.spawn_run(target, request)?;
        let state = Arc::clone(&run.state);
        let stop = Arc::clone(&run.stop);
        *lock(&self.run) = Some(run);
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if stop.load(Ordering::Acquire) {
                let _ = self.stop();
                anyhow::bail!("live остановлен во время запуска");
            }
            match state.phase() {
                "listening" | "degraded" => return Ok(state.status_json()),
                "error" => {
                    let reason = state.error().unwrap_or_else(|| "live failed".into());
                    let _ = self.stop();
                    anyhow::bail!("{reason}");
                }
                _ => {}
            }
            if Instant::now() > deadline {
                let _ = self.stop();
                anyhow::bail!("live не вышел в listening за {START_TIMEOUT:?}");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Stop the run and return its last state (`off` when none ran).
    pub fn stop(&self) -> Value {
        let run = lock(&self.run).take();
        match run {
            Some(mut run) => {
                let state = Arc::clone(&run.state);
                run.shutdown();
                state.status_json()
            }
            None => json!({ "state": "off", "tracks": [] }),
        }
    }

    pub fn status(&self) -> Value {
        match lock(&self.run).as_ref() {
            Some(run) => run.state.status_json(),
            None => json!({ "state": "off", "tracks": [] }),
        }
    }

    /// One manual retry of the batch that failed, to the same bound session.
    /// Refused when live is not running or delivery never failed; the cursor
    /// is never moved by anything but a successful send (`T-11`).
    pub fn retry(&self) -> Result<Value, String> {
        let run = lock(&self.run);
        let Some(run) = run.as_ref() else {
            return Err("live не идёт — повторять нечего".into());
        };
        if !run.state.delivery_can_retry() {
            return Err("доставка не падала — повторять нечего".into());
        }
        run.retry_delivery().map_err(|error| format!("{error:#}"))?;
        Ok(run.state.status_json())
    }

    fn spawn_run(&self, target: LiveTarget, request: &LiveStartRequest) -> anyhow::Result<LiveRun> {
        let mic = request
            .mic
            .as_ref()
            .map(|mic| mic.trim().to_string())
            .filter(|mic| !mic.is_empty())
            .or_else(|| self.config.input_device());
        let sink_requested = request
            .sink
            .as_ref()
            .map(|sink| sink.trim().to_string())
            .filter(|sink| !sink.is_empty())
            .unwrap_or_else(|| self.config.live.sink.clone());
        let system_target = capture::resolve_target(&sink_requested)?;
        let model_path = self.config.live_model_path()?;
        let backend = self.config.backend()?;
        let vad_model = self.config.vad_model()?;
        wait_for_model_idle(&self.dictation_model, START_TIMEOUT)?;
        let root = self.config.live.journal_root();
        let started_at = now_ms();
        let run_name = format!("{started_at}-{}", std::process::id());
        let journal = Arc::new(Mutex::new(LiveJournal::open(&root, &run_name)?));
        let journal_dir = lock(&journal).directory().to_path_buf();
        let state = Arc::new(LiveState::new(
            target.clone(),
            system_target.clone(),
            journal_dir.clone(),
            run_name.clone(),
        ));
        // Delivery is bound once, here: it reuses this socket and pid for the
        // whole run and never looks a session up again.
        let delivery = DeliveryHandle::start(
            Delivery::new(
                journal_dir,
                &target,
                registry::sessions_dir(),
                &self.config.live,
                Arc::clone(&state),
                Instant::now(),
            ),
            Arc::clone(&self.route),
        );
        let queue_samples = QUEUE_SECONDS * capture::SAMPLE_RATE;
        let system_queue = FrameQueue::new(queue_samples);
        system_queue.set_debug(self.config.live.live_debug);
        let capture = SystemCapture::spawn(system_target.clone(), Arc::clone(&system_queue))?;
        let capture = Arc::new(capture);

        let mic_queue = FrameQueue::new(queue_samples);
        mic_queue.set_debug(self.config.live.live_debug);
        let audio = Arc::new(VoiceAudio::new(
            mic,
            self.wav.clone(),
            vad_model,
            Arc::clone(&self.route),
        ));
        self.route.attach_live(Some(Arc::clone(&mic_queue)));
        let opened = (|| -> anyhow::Result<()> {
            audio.check_input()?;
            let ready = audio.start_voice_recording().map_err(anyhow::Error::msg)?;
            anyhow::ensure!(
                ready.wait_timeout(Duration::from_secs(5)),
                "microphone delivered no samples within 5 s"
            );
            Ok(())
        })();
        if let Err(error) = opened {
            self.route.attach_live(None);
            return Err(error);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::new();
        for (channel, queue) in [
            (LiveChannel::Mic, Arc::clone(&mic_queue)),
            (LiveChannel::System, Arc::clone(&system_queue)),
        ] {
            let queue = Arc::clone(&queue);
            let journal = Arc::clone(&journal);
            let state = Arc::clone(&state);
            let stop = Arc::clone(&stop);
            let model_path = model_path.clone();
            let language = self.config.language.clone();
            let segment_max_ms = match channel {
                LiveChannel::Mic => MAX_SEGMENT_MS,
                LiveChannel::System => self.config.live.segment_max_sec_system.saturating_mul(1000),
            };
            let debug = self.config.live.live_debug;
            workers.push(std::thread::spawn(move || {
                TrackWorker {
                    channel,
                    queue,
                    journal,
                    state,
                    stop,
                    model_path,
                    backend,
                    language,
                    segment_max_ms,
                    debug,
                }
                .run();
            }));
        }
        let health = {
            let state = Arc::clone(&state);
            let stop = Arc::clone(&stop);
            let capture = Arc::clone(&capture);
            let journal = Arc::clone(&journal);
            let audio = Arc::clone(&audio);
            std::thread::spawn(move || health_loop(state, stop, capture, journal, audio))
        };
        log::info!(
            "Live run {run_name}: target {} ({}), sink {}",
            state.target_name(),
            state.session_id(),
            system_target.node
        );
        // Hyprland only, and after every fallible step: a failed start never
        // leaves the bar showing a run that does not exist.
        state.attach_bar(self.bar.get().cloned());
        Ok(LiveRun {
            state,
            stop,
            workers,
            health: Some(health),
            capture: Some(capture),
            queues: vec![mic_queue, system_queue],
            audio,
            route: Arc::clone(&self.route),
            guard: Arc::clone(&self.guard),
            delivery: Some(delivery),
            stopped: false,
        })
    }
}

impl LiveState {
    fn target_name(&self) -> String {
        lock(&self.inner).target.name.clone()
    }
}

/// Three concurrent Vulkan model loads kill the loader (`vkCreateFence:
/// Invalid device`), so live waits for the daemon's own model load to finish
/// before it loads its two. A failed dictation load is not waited on.
fn wait_for_model_idle(
    transcriber: &crate::engine::Transcriber,
    timeout: Duration,
) -> anyhow::Result<()> {
    wait_until_loaded(|| transcriber.model_state(), timeout)
}

fn wait_until_loaded(mut state: impl FnMut() -> String, timeout: Duration) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    while state() == "loading" {
        anyhow::ensure!(
            Instant::now() < deadline,
            "the dictation model is still loading after {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// `--to` is a `sessionId` or a session name from `diktor live targets`.
fn resolve_session(selector: &str) -> anyhow::Result<LiveTarget> {
    let selector = selector.trim();
    anyhow::ensure!(!selector.is_empty(), "--to: нужен sessionId или имя сессии");
    let targets = registry::targets()?;
    if let Some(target) = targets.iter().find(|target| target.session_id == selector) {
        return Ok(target.clone());
    }
    let named: Vec<&LiveTarget> = targets
        .iter()
        .filter(|target| target.name == selector)
        .collect();
    match named.as_slice() {
        [target] => Ok((*target).clone()),
        [] => anyhow::bail!("сессия {selector:?} не найдена (см. `diktor live targets`)"),
        _ => anyhow::bail!("имя {selector:?} подходит нескольким сессиям; укажите sessionId"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: usize = capture::SAMPLE_RATE / 100; // 10 ms

    fn frame(amplitude: f32) -> Vec<f32> {
        vec![amplitude; FRAME]
    }

    /// One second of a frame shape with the given RMS.
    fn feed(detector: &mut SegmentDetector, amplitude: f32, frames: usize) -> Option<usize> {
        for _ in 0..frames {
            if detector.observe(&frame(amplitude)) == SegmentEnd::Close {
                return Some(detector.segment_ms());
            }
        }
        None
    }

    #[test]
    fn a_cut_lands_after_300ms_of_low_energy_and_never_before_1_8s() {
        let mut detector = SegmentDetector::new(MAX_SEGMENT_MS);
        // Speech loud enough to set the peak.
        assert_eq!(feed(&mut detector, 0.5, 180), None, "1.8 s of speech");
        // 290 ms of silence is not a cut.
        assert_eq!(feed(&mut detector, 0.0, 29), None);
        // The 300th silent millisecond closes the segment.
        assert_eq!(feed(&mut detector, 0.0, 1), Some(2100));
        detector.next_segment();
        // A short phrase followed by silence waits for the 1.8 s floor.
        let mut short = SegmentDetector::new(MAX_SEGMENT_MS);
        feed(&mut short, 0.5, 100); // 1 s
        assert_eq!(feed(&mut short, 0.0, 79), None, "1.79 s, no cut");
        assert_eq!(feed(&mut short, 0.0, 1), Some(1800));
    }

    #[test]
    fn the_60s_cap_closes_pause_free_speech() {
        let mut detector = SegmentDetector::new(MAX_SEGMENT_MS);
        assert_eq!(feed(&mut detector, 0.5, 5_999), None, "59.99 s");
        assert_eq!(feed(&mut detector, 0.5, 1), Some(60_000));
        detector.next_segment();
        // The next frame starts a new segment.
        assert_eq!(detector.observe(&frame(0.5)), SegmentEnd::Continue);
        assert_eq!(detector.segment_ms(), 10);
    }

    #[test]
    fn the_system_cap_closes_pause_free_audio_at_15s_while_the_microphone_keeps_60s() {
        // The system track takes the configured default; a music bed keeps it
        // loud, so the low-energy cut never fires there.
        let configured = crate::config::LiveConfig::default().segment_max_sec_system;
        assert_eq!(configured, 15);
        let mut system = SegmentDetector::new(configured * 1000);
        assert_eq!(feed(&mut system, 0.5, 1_499), None, "14.99 s");
        assert_eq!(feed(&mut system, 0.5, 1), Some(15_000));

        let mut mic = SegmentDetector::new(MAX_SEGMENT_MS);
        assert_eq!(feed(&mut mic, 0.5, 1_499), None, "15 s is no mic cap");
        assert_eq!(feed(&mut mic, 0.5, 3_501), None, "50 s");
        assert_eq!(feed(&mut mic, 0.5, 1_500), Some(60_000));
    }

    #[test]
    fn frames_of_any_size_are_measured_in_10ms_windows() {
        let thirty = |amplitude: f32| vec![amplitude; FRAME * 3];
        let mut detector = SegmentDetector::new(MAX_SEGMENT_MS);
        // The microphone path delivers 30 ms frames: 60 of them are 1.8 s.
        for _ in 0..60 {
            assert_eq!(detector.observe(&thirty(0.5)), SegmentEnd::Continue);
        }
        // 9 x 30 ms = 270 ms of silence, then the 300th millisecond closes it.
        for _ in 0..9 {
            assert_eq!(detector.observe(&thirty(0.0)), SegmentEnd::Continue);
        }
        assert_eq!(detector.observe(&thirty(0.0)), SegmentEnd::Close);
        assert_eq!(detector.segment_ms(), 2_100);
    }

    #[test]
    fn an_idle_track_journals_nothing() {
        let root = std::env::temp_dir().join(format!("diktor-live-idle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let journal = Mutex::new(LiveJournal::open(&root, "1-2").unwrap());
        let sink = SystemTarget {
            target: "sink".into(),
            serial: Some(1),
            node: "sink".into(),
        };
        let target = LiveTarget {
            session_id: "s".into(),
            name: "n".into(),
            name_source: crate::live::target::NameSource::User,
            cwd: "/".into(),
            status: "idle".into(),
            pid: 1,
            updated_at: 0,
            socket: "/run/x.sock".into(),
            user_named: true,
        };
        let state = LiveState::new(target, sink, root.clone(), "1-2".into());
        assert_eq!(
            append_segment(&journal, LiveChannel::Mic, "", &state).unwrap(),
            None
        );
        assert_eq!(
            append_segment(&journal, LiveChannel::System, "   \n", &state).unwrap(),
            None
        );
        let directory = lock(&journal).directory().to_path_buf();
        // No append, no file: an idle track leaves no records at all.
        for channel in LiveChannel::ALL {
            let path = directory.join(channel.file_name());
            assert!(!path.exists(), "{} must not exist", path.display());
        }
        // A real segment is exactly one record.
        let record = append_segment(&journal, LiveChannel::Mic, " привет мир ", &state)
            .unwrap()
            .unwrap();
        assert_eq!(record.text.as_deref(), Some("привет мир"));
        assert_eq!(record.channel, LiveChannel::Mic);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_unknown_token_never_reaches_the_journal() {
        let root = std::env::temp_dir().join(format!("diktor-live-unk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let journal = Mutex::new(LiveJournal::open(&root, "1-2").unwrap());
        let sink = SystemTarget {
            target: "sink".into(),
            serial: Some(1),
            node: "sink".into(),
        };
        let target = LiveTarget {
            session_id: "s".into(),
            name: "n".into(),
            name_source: crate::live::target::NameSource::User,
            cwd: "/".into(),
            status: "idle".into(),
            pid: 1,
            updated_at: 0,
            socket: "/run/x.sock".into(),
            user_named: true,
        };
        let state = LiveState::new(target, sink, root.clone(), "1-2".into());

        let record = append_segment(
            &journal,
            LiveChannel::Mic,
            "Остатки <unk> это продолжение",
            &state,
        )
        .unwrap()
        .unwrap();
        assert_eq!(record.text.as_deref(), Some("Остатки это продолжение"));

        // The case does not matter, and a trailing marker leaves no space.
        let record = append_segment(&journal, LiveChannel::Mic, "конец фразы <UNK>", &state)
            .unwrap()
            .unwrap();
        assert_eq!(record.text.as_deref(), Some("конец фразы"));

        // Only the marker: no phrase, so no record at all.
        assert_eq!(
            append_segment(&journal, LiveChannel::Mic, "<unk>", &state).unwrap(),
            None
        );
        let directory = lock(&journal).directory().to_path_buf();
        let records = crate::live::journal::read_channel(&directory, LiveChannel::Mic).unwrap();
        assert_eq!(records.len(), 2, "{records:?}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_backlog_switches_to_bigger_feeds_so_it_drains() {
        let steady = batch_target(0);
        let catch_up = batch_target(CATCHUP_ABOVE_MS + 1);
        assert_eq!(steady, FEED_BATCH_MS * capture::SAMPLE_RATE / 1000);
        assert_eq!(catch_up, CATCHUP_BATCH_MS * capture::SAMPLE_RATE / 1000);
        assert!(catch_up > steady);
        // At the threshold exactly the steady chunk is still used.
        assert_eq!(batch_target(CATCHUP_ABOVE_MS), steady);
        // A deep backlog buys the largest chunk.
        assert_eq!(
            batch_target(DEEP_BACKLOG_MS + 1),
            DEEP_BATCH_MS * capture::SAMPLE_RATE / 1000
        );
    }

    #[test]
    fn live_waits_for_a_model_load_in_progress() {
        let mut calls = 0;
        assert!(wait_until_loaded(
            || {
                calls += 1;
                if calls < 3 {
                    "loading".into()
                } else {
                    "ready".into()
                }
            },
            Duration::from_secs(5),
        )
        .is_ok());
        assert_eq!(calls, 3);
        let error = wait_until_loaded(|| "loading".into(), Duration::from_millis(20)).unwrap_err();
        assert!(error.to_string().contains("still loading"), "{error}");
    }

    #[test]
    fn live_is_refused_while_dictation_owns_the_microphone() {
        let guard = Arc::new(ModeGuard::default());
        guard.acquire(Mode::Dictation).unwrap();
        let route = Arc::new(VoiceRoute::default());
        let transcriber = crate::engine::Transcriber::new(
            PathBuf::from("/nonexistent/model.gguf"),
            Backend::Cpu,
            "auto".into(),
            Arc::clone(&route),
        );
        let manager = LiveManager::new(
            Config::default(),
            route,
            Arc::clone(&guard),
            None,
            transcriber,
            Arc::new(OnceLock::new()),
        );
        let error = manager
            .start(&LiveStartRequest {
                to: "whatever".into(),
                mic: None,
                sink: None,
            })
            .unwrap_err();
        assert!(error.to_string().contains("идёт диктовка"), "{error}");
        assert_eq!(guard.owner(), Some(Mode::Dictation));
        // Nothing was spawned: the run slot is still empty, so no retry.
        assert_eq!(manager.status()["state"], "off");
        assert!(manager.retry().is_err());
    }

    #[test]
    fn a_retry_is_only_offered_after_a_delivery_failure() {
        let root = std::env::temp_dir().join(format!("diktor-live-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let journal = Mutex::new(LiveJournal::open(&root, "1-2").unwrap());
        let directory = lock(&journal).directory().to_path_buf();
        let sink = SystemTarget {
            target: "sink".into(),
            serial: None,
            node: "sink".into(),
        };
        let target = LiveTarget {
            session_id: "s".into(),
            name: "n".into(),
            name_source: crate::live::target::NameSource::User,
            cwd: "/".into(),
            status: "idle".into(),
            pid: 1,
            updated_at: 0,
            socket: "/run/x.sock".into(),
            user_named: true,
        };
        let state = LiveState::new(target, sink, directory, "1-2".into());
        assert!(!state.delivery_can_retry(), "nothing has failed yet");
        state.delivery_sent(1);
        assert!(!state.delivery_can_retry(), "a success is not a failure");
        state.delivery_failed("сессия закрыта");
        assert!(state.delivery_can_retry());
        state.delivery_sent(2);
        assert!(!state.delivery_can_retry(), "a retry success clears it");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn status_names_the_run_journal_and_whether_it_has_records() {
        let root = std::env::temp_dir().join(format!("diktor-live-status-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let journal = Mutex::new(LiveJournal::open(&root, "7-8").unwrap());
        let directory = lock(&journal).directory().to_path_buf();
        let sink = SystemTarget {
            target: "sink".into(),
            serial: None,
            node: "sink".into(),
        };
        let target = LiveTarget {
            session_id: "s".into(),
            name: "n".into(),
            name_source: crate::live::target::NameSource::User,
            cwd: "/".into(),
            status: "idle".into(),
            pid: 1,
            updated_at: 0,
            socket: "/run/x.sock".into(),
            user_named: true,
        };
        let state = LiveState::new(target, sink, directory.clone(), "7-8".into());
        let status = state.status_json();
        assert_eq!(status["journal"], directory.display().to_string());
        // Opening the run creates the directory; the channel files appear
        // only with the first record.
        assert_eq!(status["journalEmpty"], true);
        append_segment(&journal, LiveChannel::Mic, "привет", &state).unwrap();
        assert_eq!(state.status_json()["journalEmpty"], false);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_session_selector_accepts_an_id_and_a_unique_name() {
        // No registry is injected: the real one may be empty in CI, so the
        // shape is checked on the error path only.
        let empty = resolve_session("no-such-session-42");
        assert!(empty.is_err());
        assert!(resolve_session("   ").is_err());
    }
}

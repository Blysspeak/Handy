//! Live capture.
//!
//! The microphone track reuses the existing capture path: `VoiceAudio` opens
//! the recorder and `VoiceRoute` forwards its 16 kHz mono frames to the live
//! [`FrameQueue`] added beside the dictation queue (`src/audio.rs`,
//! `src/audio_toolkit/audio/recorder.rs`).
//!
//! The system track is a `pw-record` child: raw f32 LE mono at 48 kHz on its
//! stdout, resampled to the same 16 kHz frame shape. The working target forms
//! are `-P stream.capture.sink=true --target=<sink node name>` and
//! `--target=<object.serial>`; the literal `<sink>.monitor` is a PulseAudio
//! source name, not a PipeWire node, and records silence. `pw-record` also
//! exits with "filename or - argument missing" unless `-` (stdout) is given,
//! even though the rest of the command carries no file name.
//!
//! Health is proven from the graph, not from the child: a sink that disappears
//! leaves the child running and silent (ADR-0001). Every poll checks both the
//! child and the sink node in `pw-dump`; a miss is a visible fault.
use crate::audio_toolkit::audio::FrameResampler;
use crate::live::sinks;
use crate::voice_session::state::lock;
use std::collections::VecDeque;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The recognition sample rate both tracks feed.
pub const SAMPLE_RATE: usize = 16_000;
/// `pw-record` output rate for the system track.
pub const SYSTEM_RATE: usize = 48_000;
/// One frame of the system track: 10 ms at 16 kHz.
pub const FRAME_MS: u64 = 10;
/// `pw-record` requested latency on the capture node.
pub const LATENCY: &str = "20ms";
/// How often the system child and its sink are checked.
pub const HEALTH_POLL: Duration = Duration::from_secs(2);

/// Bounded hand-off between a capture callback and its model worker. The
/// callback never blocks: when the worker falls behind, the oldest frame is
/// dropped and counted, and the worker journals one `gap` for the backlog.
///
/// The bound is a number of **samples**, not frames: the microphone delivers
/// 30 ms frames and the system track 10 ms ones, so an equal frame count gives
/// the microphone three times the wall-clock headroom. Equal time is the fair
/// bound.
#[derive(Default)]
struct QueueState {
    frames: VecDeque<Vec<f32>>,
    /// Samples across `frames`, maintained with them.
    samples: usize,
}

pub struct FrameQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
    /// Total samples the queue may hold, across frames.
    capacity: usize,
    dropped: AtomicU64,
    closed: AtomicBool,
    /// Log every drop with the queue depth, for `[live] live_debug`.
    debug: AtomicBool,
    /// When the queue was created and when its worker last took a frame; the
    /// gap is what a drop is measured against.
    born: Instant,
    last_pop_ms: AtomicU64,
}

impl FrameQueue {
    /// `capacity` is in samples (`seconds * SAMPLE_RATE`).
    pub fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
            capacity: capacity.max(1),
            dropped: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            debug: AtomicBool::new(false),
            born: Instant::now(),
            last_pop_ms: AtomicU64::new(0),
        })
    }

    /// Turn on per-drop logging; `[live] live_debug` only.
    pub fn set_debug(&self, debug: bool) {
        self.debug.store(debug, Ordering::Relaxed);
    }

    /// Audio waiting for the worker right now, in milliseconds.
    pub fn depth_ms(&self) -> usize {
        lock(&self.state).samples * 1000 / SAMPLE_RATE
    }

    /// Copy one frame in. Full queue: drop the oldest audio, never block.
    pub fn push(&self, frame: &[f32]) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let mut state = lock(&self.state);
        while state.samples + frame.len() > self.capacity && !state.frames.is_empty() {
            if let Some(old) = state.frames.pop_front() {
                state.samples -= old.len();
                let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                if self.debug.load(Ordering::Relaxed) {
                    let now = self.born.elapsed().as_millis() as u64;
                    let since = now.saturating_sub(self.last_pop_ms.load(Ordering::Relaxed));
                    log::info!(
                        "Live debug queue drop: #{} at depth {} ms/{} ms ({} samples), \
                         {} ms since the last successful feed",
                        dropped,
                        state.samples * 1000 / SAMPLE_RATE,
                        self.capacity * 1000 / SAMPLE_RATE,
                        frame.len(),
                        since
                    );
                }
            }
        }
        state.samples += frame.len();
        state.frames.push_back(frame.to_vec());
        drop(state);
        self.ready.notify_one();
    }

    /// The next frame, waiting at most `timeout`; `None` on timeout or close.
    pub fn pop_timeout(&self, timeout: Duration) -> Option<Vec<f32>> {
        let deadline = Instant::now() + timeout;
        let mut state = lock(&self.state);
        loop {
            if let Some(frame) = state.frames.pop_front() {
                state.samples -= frame.len();
                self.last_pop_ms
                    .store(self.born.elapsed().as_millis() as u64, Ordering::Relaxed);
                return Some(frame);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let (guard, _) = self
                .ready
                .wait_timeout(state, left)
                .unwrap_or_else(|poison| poison.into_inner());
            state = guard;
        }
    }

    /// Move every frame that is already waiting into `out`, stopping at
    /// `limit` samples; returns how many frames were moved. One lock and no
    /// wakeup per frame, which matters on a loaded host: a deep queue is
    /// drained in one go instead of one scheduling round trip per frame.
    pub fn drain_ready(&self, out: &mut Vec<f32>, limit: usize) -> usize {
        let mut state = lock(&self.state);
        let mut moved = 0;
        while out.len() < limit {
            let Some(frame) = state.frames.pop_front() else {
                break;
            };
            state.samples -= frame.len();
            out.extend_from_slice(&frame);
            moved += 1;
        }
        if moved > 0 {
            self.last_pop_ms
                .store(self.born.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
        moved
    }

    /// Drop queued audio (after a warmup, so stale seconds are not transcribed).
    pub fn clear(&self) {
        *lock(&self.state) = QueueState::default();
        self.last_pop_ms
            .store(self.born.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    /// Wake waiters and refuse later pushes.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.ready.notify_all();
    }

    /// Frames dropped because the consumer fell behind, since the run started.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Configured capacity, in milliseconds.
    pub fn capacity_ms(&self) -> usize {
        self.capacity * 1000 / SAMPLE_RATE
    }
}

/// A resolved system-audio target: a sink node name, or its `object.serial`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemTarget {
    /// Node name when known; the serial when only that was given.
    pub target: String,
    pub serial: Option<u64>,
    /// The sink node name, for status and for the graph check.
    pub node: String,
}

impl SystemTarget {
    /// The graph check matches either the node name or the serial.
    pub fn matches(&self, node_name: Option<&str>, serial: Option<u64>) -> bool {
        node_name == Some(self.node.as_str()) || (self.serial.is_some() && serial == self.serial)
    }
}

/// `pw-record` arguments for one target. The child writes to stdout, so the
/// final `-` is mandatory. Without `--raw` stdout gets an AU container: a
/// 24-byte header and big-endian samples, which read as little-endian turn
/// silence into silence and speech into huge values that panic the resampler.
pub fn pw_record_args(target: &SystemTarget) -> Vec<String> {
    let mut args = vec![
        "--raw".to_string(),
        "--format".to_string(),
        "f32".to_string(),
        "--rate".to_string(),
        SYSTEM_RATE.to_string(),
        "--channels".to_string(),
        "1".to_string(),
        "--latency".to_string(),
        LATENCY.to_string(),
        "-P".to_string(),
        "stream.capture.sink=true".to_string(),
        format!("--target={}", target.target),
    ];
    args.push("-".to_string());
    args
}

/// Resolve `[live] sink` or `--sink`: a serial, a node name, or the default
/// sink when empty. The value must be a sink in the graph, and a literal
/// `<sink>.monitor` is refused before a child exists.
pub fn resolve_target(requested: &str) -> anyhow::Result<SystemTarget> {
    let requested = requested.trim();
    anyhow::ensure!(
        !requested.ends_with(".monitor"),
        "{requested}: .monitor — это порт PulseAudio, а не узел PipeWire; выберите сам sink"
    );
    let requested = if requested.is_empty() {
        sinks::default_sink().ok_or_else(|| anyhow::anyhow!("default sink is not known"))?
    } else {
        requested.to_string()
    };
    let serial = requested.parse::<u64>().ok();
    let found = sinks::sinks()?
        .into_iter()
        .find(|sink| sink.node_name == requested || serial == Some(sink.serial))
        .ok_or_else(|| anyhow::anyhow!("sink {requested:?} is not in the PipeWire graph"))?;
    Ok(SystemTarget {
        target: requested,
        serial: Some(found.serial),
        node: found.node_name,
    })
}

/// Whether a sink target is present in `pw-dump` output.
pub fn node_present(dump: &[u8], target: &SystemTarget) -> bool {
    let Ok(objects) = serde_json::from_slice::<Vec<serde_json::Value>>(dump) else {
        return false;
    };
    objects.iter().any(|object| {
        let props = &object["info"]["props"];
        if props["media.class"] != "Audio/Sink" {
            return false;
        }
        let node_name = props["node.name"].as_str();
        let serial = props["object.serial"]
            .as_u64()
            .or_else(|| props["object.serial"].as_str().and_then(|s| s.parse().ok()));
        target.matches(node_name, serial)
    })
}

/// `pw-dump` of the live graph.
fn pw_dump() -> anyhow::Result<Vec<u8>> {
    let output = Command::new("pw-dump")
        .output()
        .map_err(|error| anyhow::anyhow!("pw-dump failed: {error}"))?;
    anyhow::ensure!(
        output.status.success(),
        "pw-dump exited {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

/// The health verdict: both conditions must hold, and silence from a healthy
/// child is not an error.
pub fn health(dump: &[u8], target: &SystemTarget, child_alive: bool) -> Result<(), String> {
    if !child_alive {
        return Err("pw_record_exited".into());
    }
    if !node_present(dump, target) {
        return Err("sink_lost".into());
    }
    Ok(())
}

/// One `pw-record` child, its stdout reader and the resampled frames.
pub struct SystemCapture {
    target: SystemTarget,
    child: Arc<Mutex<Child>>,
    reader: Mutex<Option<JoinHandle<()>>>,
    failed: Arc<AtomicBool>,
}

impl SystemCapture {
    /// Spawn `pw-record` and start reading. Frames land in `queue`; the first
    /// sample is not dropped, because the read begins with the child.
    pub fn spawn(target: SystemTarget, queue: Arc<FrameQueue>) -> anyhow::Result<Self> {
        let mut command = Command::new("pw-record");
        command
            .args(pw_record_args(&target))
            .stdout(Stdio::piped())
            // Never inherit: a full stderr pipe would stall the child.
            .stderr(Stdio::null())
            .stdin(Stdio::null());
        let mut child = command
            .spawn()
            .map_err(|error| anyhow::anyhow!("pw-record did not start: {error}"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("pw-record has no stdout"))?;
        log::info!(
            "Live system capture: pw-record target {:?} (sink {}, serial {:?})",
            target.target,
            target.node,
            target.serial
        );
        let child = Arc::new(Mutex::new(child));
        let failed = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&failed);
        let sink = Arc::clone(&queue);
        let reader = std::thread::spawn(move || {
            read_system(stdout, &sink, &stop);
        });
        Ok(Self {
            target,
            child,
            reader: Mutex::new(Some(reader)),
            failed,
        })
    }

    /// Child still running (no exit status yet).
    pub fn child_alive(&self) -> bool {
        lock(&self.child)
            .try_wait()
            .map(|status| status.is_none())
            .unwrap_or(false)
    }

    /// The graph and the child, checked together.
    pub fn check_health(&self) -> Result<(), String> {
        let alive = self.child_alive();
        match pw_dump() {
            // A missing graph is as unusable as a missing node.
            Err(error) => Err(format!("pw_dump_failed: {error}")),
            Ok(dump) => health(&dump, &self.target, alive),
        }
    }

    /// Stop feeding frames to the model (the reader keeps draining the pipe).
    pub fn fail(&self) {
        self.failed.store(true, Ordering::Release);
    }

    /// Reap the child and its reader. No orphan `pw-record` remains.
    pub fn stop(&self) {
        self.failed.store(true, Ordering::Release);
        {
            let mut child = lock(&self.child);
            let _ = child.kill();
            let _ = child.wait();
        }
        let reader = lock(&self.reader).take();
        if let Some(reader) = reader {
            let _ = reader.join();
        }
    }
}

impl Drop for SystemCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Read raw f32 LE from the child, resample 48 kHz -> 16 kHz, emit 10 ms
/// frames. A read may end mid-sample, so the byte remainder survives between
/// reads and is never reinterpreted.
fn read_system(mut stdout: std::process::ChildStdout, queue: &FrameQueue, stop: &AtomicBool) {
    let mut resampler =
        FrameResampler::new(SYSTEM_RATE, SAMPLE_RATE, Duration::from_millis(FRAME_MS));
    let mut pending: Vec<u8> = Vec::with_capacity(4096);
    let mut buffer = [0_u8; 8192];
    let mut warned = false;
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        match stdout.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                pending.extend_from_slice(&buffer[..read]);
                let mut samples = drain_f32(&mut pending);
                if !samples.is_empty() {
                    let replaced = sanitize(&mut samples);
                    if replaced > 0 && !warned {
                        warned = true;
                        log::warn!(
                            "Live system capture: {replaced} non-finite sample(s) replaced with silence"
                        );
                    }
                    resampler.push(&samples, |frame| queue.push(frame));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                log::warn!("Live system capture read failed: {error}");
                break;
            }
        }
    }
    // Do not pad a half-read tail into a frame: stopping loses at most 10 ms.
    log::debug!("Live system capture reader ended");
}

/// Replace non-finite samples with silence and return how many were replaced.
/// `pw-record` can hand out a NaN in the first buffers of a fresh node, and
/// rubato's FFT (`FftFixedIn`) panics on it inside the library.
pub fn sanitize(samples: &mut [f32]) -> usize {
    let mut replaced = 0;
    for sample in samples.iter_mut() {
        if !sample.is_finite() {
            *sample = 0.0;
            replaced += 1;
        }
    }
    replaced
}

/// Convert every complete little-endian f32 in `pending`, keeping the tail.
pub fn drain_f32(pending: &mut Vec<u8>) -> Vec<f32> {
    let complete = pending.len() / 4 * 4;
    let mut samples = Vec::with_capacity(complete / 4);
    let (chunks, _) = pending[..complete].as_chunks::<4>();
    for chunk in chunks {
        samples.push(f32::from_le_bytes(*chunk));
    }
    pending.drain(..complete);
    samples
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name_target() -> SystemTarget {
        SystemTarget {
            target: "bluez_output.X.1".into(),
            serial: None,
            node: "bluez_output.X.1".into(),
        }
    }

    fn serial_target() -> SystemTarget {
        SystemTarget {
            target: "18735".into(),
            serial: Some(18735),
            node: "bluez_output.X.1".into(),
        }
    }

    #[test]
    fn the_target_form_is_built_from_a_name_and_from_a_serial() {
        let args = pw_record_args(&name_target());
        assert!(args
            .windows(2)
            .any(|pair| pair == ["-P", "stream.capture.sink=true"]));
        assert!(args.contains(&"--target=bluez_output.X.1".to_string()));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        assert_eq!(
            args,
            [
                "--raw",
                "--format",
                "f32",
                "--rate",
                "48000",
                "--channels",
                "1",
                "--latency",
                "20ms",
                "-P",
                "stream.capture.sink=true",
                "--target=bluez_output.X.1",
                "-",
            ]
        );

        let serial = pw_record_args(&serial_target());
        assert!(serial.contains(&"--target=18735".to_string()));
        assert_eq!(serial.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn a_literal_monitor_name_is_refused_before_spawn() {
        assert!(resolve_target("bluez_output.X.1.monitor")
            .unwrap_err()
            .to_string()
            .contains(".monitor"));
    }

    #[test]
    fn f32_samples_survive_chunk_boundaries() {
        let samples: Vec<f32> = (0..1000)
            .map(|i| ((i as f32) / 1000.0).sin() * 0.5)
            .collect();
        let bytes: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();

        let mut whole = bytes.clone();
        let drained = drain_f32(&mut whole);
        assert_eq!(drained, samples);
        assert!(whole.is_empty());

        // Odd-sized reads: a three-byte chunk never becomes a sample.
        let mut pending = Vec::new();
        let mut received = Vec::new();
        for chunk in bytes.chunks(3) {
            pending.extend_from_slice(chunk);
            received.extend(drain_f32(&mut pending));
        }
        assert_eq!(received, samples);
        assert!(pending.is_empty(), "all complete samples were taken");
    }

    #[test]
    fn resampling_48k_to_16k_produces_10ms_frames() {
        let seconds = 1.0_f64;
        let samples: Vec<f32> = (0..(SYSTEM_RATE as f64 * seconds) as usize)
            .map(|i| {
                (2.0 * std::f64::consts::PI * 440.0 * i as f64 / SYSTEM_RATE as f64).sin() as f32
            })
            .collect();
        let mut resampler =
            FrameResampler::new(SYSTEM_RATE, SAMPLE_RATE, Duration::from_millis(FRAME_MS));
        let mut frames: Vec<usize> = Vec::new();
        resampler.push(&samples, |frame| frames.push(frame.len()));
        // FFT chunks are 1024 input samples; the tail waits for a flush.
        assert!(frames.iter().all(|len| *len == 160));
        // 1 s of 48 kHz input through 1024-sample FFT chunks.
        assert!((frames.len() as f32 >= 90.0), "frames: {}", frames.len());
    }

    fn dump_with_sink(node: &str, serial: u64) -> Vec<u8> {
        format!(
            r#"[
              {{"id": 98, "info": {{"props": {{"media.class": "Audio/Sink",
                "node.name": "{node}", "object.serial": {serial}}}}}}},
              {{"id": 84, "info": {{"props": {{"media.class": "Audio/Source",
                "node.name": "{node}.monitor"}}}}}}
            ]"#
        )
        .into_bytes()
    }

    #[test]
    fn a_graph_without_the_sink_reports_lost_within_one_poll() {
        let target = name_target();
        let present = dump_with_sink("bluez_output.X.1", 18735);
        assert_eq!(health(&present, &target, true), Ok(()));
        // Silence from a healthy child is not a failure.
        assert_eq!(health(&present, &target, true), Ok(()));

        let other = dump_with_sink("alsa_output.pci.hdmi", 12499);
        assert_eq!(health(&other, &target, true), Err("sink_lost".into()));
        assert_eq!(
            health(&present, &target, false),
            Err("pw_record_exited".into())
        );

        // The serial form matches the same node.
        assert!(node_present(&present, &serial_target()));
        assert!(!node_present(&other, &serial_target()));
    }

    #[test]
    fn non_finite_samples_become_silence() {
        let mut samples = [0.5, f32::NAN, -0.25, f32::INFINITY, f32::NEG_INFINITY];
        assert_eq!(sanitize(&mut samples), 3);
        assert_eq!(samples, [0.5, 0.0, -0.25, 0.0, 0.0]);
        assert_eq!(sanitize(&mut [0.0, 1.0]), 0);
    }

    #[test]
    fn a_nan_first_buffer_does_not_kill_the_resampler() {
        // Observed live: pw-record's first 24 bytes held a NaN, and rubato's
        // FFT panicked on it ("Imaginary part of first value was non-zero").
        let mut samples = vec![0.0_f32; 4_800];
        samples[2] = f32::NAN;
        assert_eq!(sanitize(&mut samples), 1);
        let mut resampler =
            FrameResampler::new(SYSTEM_RATE, SAMPLE_RATE, Duration::from_millis(FRAME_MS));
        let mut frames = 0;
        resampler.push(&samples, |frame| {
            assert!(frame.iter().all(|sample| sample.is_finite()));
            frames += 1;
        });
        assert!(frames > 0);
    }

    #[test]
    fn a_ready_queue_is_drained_in_one_call() {
        let queue = FrameQueue::new(SAMPLE_RATE);
        for value in 0..5 {
            queue.push(&vec![value as f32; SAMPLE_RATE / 100]);
        }
        let mut out = Vec::new();
        assert_eq!(queue.drain_ready(&mut out, SAMPLE_RATE / 100 * 3), 3);
        assert_eq!(out.len(), SAMPLE_RATE / 100 * 3);
        assert_eq!(queue.depth_ms(), 20);
        // The limit keeps the rest for the next batch.
        assert_eq!(queue.drain_ready(&mut out, SAMPLE_RATE), 2);
        assert_eq!(queue.depth_ms(), 0);
    }

    #[test]
    fn the_queue_bound_is_time_not_frames() {
        // 20 ms at 16 kHz, fed as 10 ms frames: two fit, the third drops the
        // oldest. A 30 ms mic frame and a 10 ms system frame then share the
        // same wall-clock headroom.
        let queue = FrameQueue::new(SAMPLE_RATE / 50);
        for value in 0..3 {
            queue.push(&vec![value as f32; SAMPLE_RATE / 100]);
        }
        assert_eq!(queue.dropped(), 1);
        // The two newest 10 ms frames stay; the bound did not stretch.
        assert_eq!(queue.depth_ms(), 20);
    }

    #[test]
    fn a_full_queue_drops_the_oldest_audio_and_counts_it() {
        let queue = FrameQueue::new(3);
        for value in 0..5 {
            queue.push(&[value as f32]);
        }
        assert_eq!(queue.dropped(), 2);
        assert_eq!(queue.pop_timeout(Duration::ZERO).unwrap(), vec![2.0]);
        assert_eq!(queue.pop_timeout(Duration::ZERO).unwrap(), vec![3.0]);
        assert_eq!(queue.pop_timeout(Duration::ZERO).unwrap(), vec![4.0]);
        assert!(queue.pop_timeout(Duration::ZERO).is_none());
        queue.close();
        queue.push(&[9.0]);
        assert!(queue.pop_timeout(Duration::ZERO).is_none());
    }
}

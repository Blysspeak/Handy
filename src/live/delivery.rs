//! Delivery: journal text to the one bound Claude session.
//!
//! A batch is pushed when at least `push_min_interval_sec` have passed since
//! the previous push **and** at least `push_min_chars` new finalized characters
//! have accumulated. One batch carries at most `push_max_chars` characters:
//! records are taken in `seq` order, a record is never split, and the first
//! record is taken even when it alone exceeds the ceiling. The rest stays
//! pending for the next batch. There is no silence condition and no maximum
//! interval: if nothing new was said, nothing is sent
//! (`../specs/live-mode.md`, use case 5).
//!
//! The stop's one final batch is the exception: it sends the whole pending tail
//! regardless of `push_max_chars`, because a stop is the last chance and a tail
//! left behind would need the owner to copy it by hand. The ceiling stays for
//! the periodic pump and for `diktor live retry`.
//!
//! One connection per batch, newline-delimited JSON (`E-12`):
//! `{"type":"auth","token":…}` then
//! `{"type":"user","message":{"role":"user","content":…}}`. The content is a
//! named `cross-session-message` envelope, which makes the receiving session
//! render it as a peer message.
//!
//! The `peerToken` lives in the `<pid>.<hash>.key` file beside the session's
//! registry entry and is never logged. A missing session, a dead socket or a
//! missing token is a visible delivery error in `diktor live status`;
//! automatic delivery stops and the journal keeps growing. Two things attempt
//! once more with the same binding: the owner's `diktor live retry` and the
//! stop's one final batch. Delivery never looks the session up again and
//! never silently retargets (`T-11`).
use crate::config::LiveConfig;
use crate::engine::VoiceRoute;
use crate::journal::now_ms;
use crate::live::journal::{self, LiveChannel, LiveJournalRecord, RecordKind};
use crate::live::runner::LiveState;
use crate::live::target::LiveTarget;
use crate::voice_session::state::lock;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// An invitation is at most once per minute (`../specs/live-mode.md`, 9).
pub const INVITE_MIN_INTERVAL: Duration = Duration::from_secs(60);
/// How often the batcher looks at the journal for new finalized segments.
const POLL: Duration = Duration::from_millis(250);
/// A peer that accepts the connection but stops reading must not pin delivery.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Per-channel marker in the delivered body.
pub const MIC_MARKER: &str = "[я]";
pub const SYSTEM_MARKER: &str = "[собеседник]";

/// Proactive rule lines, verbatim from the spec's Data layer.
pub const OFF_RULE: &str = "diktor: proactive=off. Read this batch and stay silent until asked.";
pub const SILENT_RULE: &str = "diktor: proactive=silent. Do not answer this batch.";
pub const INVITE_RULE: &str = "diktor: proactive=invite. Speak only if a question is unanswered, a fact contradicts this run, or you know the answer. 1-2 lines; never while the owner speaks.";

/// How much the receiving session may say on its own (`../specs/live-mode.md`
/// use case 9). Diktor chooses and carries the directive; the receiving
/// session evaluates its semantic conditions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProactiveState {
    Off,
    Silent,
    Invite,
}

impl ProactiveState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Silent => "silent",
            Self::Invite => "invite",
        }
    }

    pub fn rule(self) -> &'static str {
        match self {
            Self::Off => OFF_RULE,
            Self::Silent => SILENT_RULE,
            Self::Invite => INVITE_RULE,
        }
    }
}

/// `off` when the setting is off; otherwise `silent` while the owner speaks or
/// within a minute of the last invitation; otherwise `invite`.
pub struct ProactiveGate {
    enabled: bool,
    last_invite: Option<Instant>,
}

impl ProactiveGate {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            last_invite: None,
        }
    }

    /// Evaluate once per pushed batch, at push time.
    pub fn observe(&mut self, now: Instant, speaking: bool) -> ProactiveState {
        if !self.enabled {
            return ProactiveState::Off;
        }
        if speaking {
            return ProactiveState::Silent;
        }
        match self.last_invite {
            Some(last) if now.duration_since(last) < INVITE_MIN_INTERVAL => ProactiveState::Silent,
            _ => {
                self.last_invite = Some(now);
                ProactiveState::Invite
            }
        }
    }
}

/// The push condition of use case 5: both the interval and the character
/// count, and nothing else.
pub struct BatchGate {
    min_interval: Duration,
    min_chars: usize,
    last_push: Instant,
}

impl BatchGate {
    /// `now` is the run start: the first push waits a full interval.
    pub fn new(min_interval: Duration, min_chars: usize, now: Instant) -> Self {
        Self {
            min_interval,
            min_chars,
            last_push: now,
        }
    }

    /// Report whether a batch is due and, if so, account the push.
    pub fn ready(&mut self, now: Instant, pending_chars: usize) -> bool {
        if pending_chars < self.min_chars {
            return false;
        }
        if now.duration_since(self.last_push) < self.min_interval {
            return false;
        }
        self.last_push = now;
        true
    }
}

/// The session resolved at live start. Delivery keeps exactly this socket and
/// pid for the run; it is never re-resolved.
#[derive(Clone, Debug)]
pub struct Binding {
    pub session_id: String,
    pub socket: PathBuf,
    pub pid: u32,
}

impl Binding {
    pub fn of(target: &LiveTarget) -> Self {
        Self {
            session_id: target.session_id.clone(),
            socket: PathBuf::from(&target.socket),
            pid: target.pid,
        }
    }
}

/// `delivery.json`: the last sent `seq` per channel, beside the journal. It is
/// a cursor, not transcript data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Cursor {
    #[serde(default)]
    mic: u64,
    #[serde(default)]
    system: u64,
}

impl Cursor {
    fn get(self, channel: LiveChannel) -> u64 {
        match channel {
            LiveChannel::Mic => self.mic,
            LiveChannel::System => self.system,
        }
    }

    fn advance(&mut self, channel: LiveChannel, seq: u64) {
        let slot = match channel {
            LiveChannel::Mic => &mut self.mic,
            LiveChannel::System => &mut self.system,
        };
        *slot = (*slot).max(seq);
    }
}

/// One run's batcher state. Every socket attempt goes to [`Binding`] only.
pub struct Delivery {
    directory: PathBuf,
    binding: Binding,
    sessions_dir: PathBuf,
    state: Arc<LiveState>,
    pending: Vec<LiveJournalRecord>,
    next_seq: BTreeMap<LiveChannel, u64>,
    cursor: Cursor,
    gate: BatchGate,
    /// The character ceiling of one batch.
    push_max_chars: usize,
    proactive: ProactiveGate,
    /// The first send failure stops automatic delivery until a manual retry
    /// (`diktor live retry`), as the spec requires.
    halted: bool,
    /// The stop's one final batch has been attempted. Set before the attempt,
    /// so a second `finish` (explicit shutdown, then `Drop`) sends nothing.
    final_attempted: bool,
}

impl Delivery {
    pub fn new(
        directory: PathBuf,
        target: &LiveTarget,
        sessions_dir: PathBuf,
        config: &LiveConfig,
        state: Arc<LiveState>,
        now: Instant,
    ) -> Self {
        let cursor = read_cursor(&directory).unwrap_or_else(|error| {
            log::warn!("Live delivery cursor: {error:#}");
            Cursor::default()
        });
        let mut next_seq = BTreeMap::new();
        for channel in LiveChannel::ALL {
            next_seq.insert(channel, cursor.get(channel) + 1);
        }
        Self {
            directory,
            binding: Binding::of(target),
            sessions_dir,
            state,
            pending: Vec::new(),
            next_seq,
            cursor,
            gate: BatchGate::new(
                Duration::from_secs(config.push_min_interval_sec.max(1)),
                config.push_min_chars.max(1),
                now,
            ),
            push_max_chars: config.push_max_chars.max(1),
            proactive: ProactiveGate::new(config.proactive),
            halted: false,
            final_attempted: false,
        }
    }

    /// Collect new finalized segments, then push one batch when due. `force`
    /// ignores the cadence but not the absence of new text, and the stop's own
    /// final attempt is [`Delivery::finish`]. `None` means nothing was due.
    pub fn pump(
        &mut self,
        now: Instant,
        speaking: bool,
        force: bool,
    ) -> Option<anyhow::Result<()>> {
        // A failed batch never retries itself; the journal keeps growing for
        // `copy` and for the owner's explicit retry.
        if self.halted {
            return None;
        }
        if let Err(error) = self.collect() {
            let reason = format!("{error:#}");
            self.halted = true;
            self.state.delivery_failed(&reason);
            return Some(Err(error));
        }
        self.state.delivery_pending(!self.pending.is_empty());
        if self.pending.is_empty() {
            return None;
        }
        let chars: usize = self
            .pending
            .iter()
            .filter_map(|record| record.text.as_deref())
            .map(|text| text.chars().count())
            .sum();
        if !force && !self.gate.ready(now, chars) {
            return None;
        }
        match self.attempt(now, speaking, Some(self.push_max_chars)) {
            Ok(chars) => {
                log::info!(
                    "Live delivery: {chars} chars to {}",
                    self.binding.session_id
                );
                Some(Ok(()))
            }
            Err(error) => {
                self.halted = true;
                Some(Err(error))
            }
        }
    }

    /// One attempt at the pending tail, ignoring the cadence; only a success
    /// moves the cursor and clears the failed state. Backs `diktor live retry`.
    pub fn retry(&mut self, now: Instant, speaking: bool) -> anyhow::Result<()> {
        if let Err(error) = self.collect() {
            let reason = format!("{error:#}");
            self.halted = true;
            self.state.delivery_failed(&reason);
            return Err(error);
        }
        self.state.delivery_pending(!self.pending.is_empty());
        if self.pending.is_empty() {
            anyhow::bail!("повторять нечего: после курсора нет текста");
        }
        match self.attempt(now, speaking, Some(self.push_max_chars)) {
            Ok(chars) => {
                log::info!(
                    "Live retry delivered: {chars} chars to {}",
                    self.binding.session_id
                );
                Ok(())
            }
            Err(error) => {
                self.halted = true;
                Err(error)
            }
        }
    }

    /// The owner's stop: exactly one last batch at the pending tail, even when
    /// an earlier failure stopped automatic delivery. It sends the whole tail
    /// uncapped: a stop is the last chance, and `push_max_chars` would leave a
    /// longer tail behind for the owner to copy by hand. It is the same bound
    /// socket and there is no retargeting. A failure leaves the journal and
    /// the cursor untouched, keeps the visible error, and schedules nothing
    /// else (`../specs/live-mode.md`, use case 5: "on an owner stop with a
    /// still-bound session, one final batch is attempted; a failure leaves the
    /// journal intact").
    pub fn finish(&mut self, now: Instant, speaking: bool) -> Option<anyhow::Result<()>> {
        if self.final_attempted {
            return None;
        }
        self.final_attempted = true;
        if let Err(error) = self.collect() {
            let reason = format!("{error:#}");
            self.halted = true;
            self.state.delivery_failed(&reason);
            return Some(Err(error));
        }
        self.state.delivery_pending(!self.pending.is_empty());
        if self.pending.is_empty() {
            return None;
        }
        Some(match self.attempt(now, speaking, None) {
            Ok(chars) => {
                log::info!(
                    "Live final batch delivered: {chars} chars to {}",
                    self.binding.session_id
                );
                Ok(())
            }
            Err(error) => {
                self.halted = true;
                Err(error)
            }
        })
    }

    /// Send the batch at the head of the pending tail to the bound session.
    /// `limit` is the character ceiling of one batch; `None` sends every
    /// pending record and is the stop's final attempt. The caller decides
    /// whether a batch is due; this is the only place that talks to the socket.
    fn attempt(
        &mut self,
        now: Instant,
        speaking: bool,
        limit: Option<usize>,
    ) -> anyhow::Result<usize> {
        let batch = match limit {
            Some(limit) => batch_len(&self.pending, limit),
            None => self.pending.len(),
        };
        let chars: usize = self.pending[..batch]
            .iter()
            .filter_map(|record| record.text.as_deref())
            .map(|text| text.chars().count())
            .sum();
        let proactive = self.proactive.observe(now, speaking);
        let content = envelope(&self.pending[..batch], proactive);
        let result = token_for(&self.sessions_dir, self.binding.pid)
            .and_then(|token| send(&self.binding, &token, &content));
        match result {
            Ok(()) => {
                self.advance(batch);
                self.halted = false;
                self.state.delivery_sent(now_ms());
                Ok(chars)
            }
            Err(error) => {
                let reason = format!("{error:#}");
                self.state.delivery_failed(&reason);
                Err(error)
            }
        }
    }

    /// Append journal records not seen yet, skipping `gap` records.
    fn collect(&mut self) -> anyhow::Result<()> {
        let mut fresh = Vec::new();
        for channel in LiveChannel::ALL {
            let path = self.directory.join(channel.file_name());
            if !path.exists() {
                continue;
            }
            let next = self.next_seq.get(&channel).copied().unwrap_or(1);
            for record in journal::read(&path)? {
                if record.seq < next {
                    continue;
                }
                self.next_seq.insert(channel, record.seq + 1);
                let text = record.text.as_deref().unwrap_or_default();
                if record.kind == RecordKind::Text && !text.trim().is_empty() {
                    fresh.push(record);
                }
            }
        }
        fresh.sort_by_key(|record| record.seq);
        self.pending.extend(fresh);
        Ok(())
    }

    /// Advance the durable cursor over the batch that was just sent and drop
    /// it; records past the batch stay pending for the next push.
    fn advance(&mut self, batch: usize) {
        for record in &self.pending[..batch] {
            self.cursor.advance(record.channel, record.seq);
        }
        if let Err(error) = write_cursor(&self.directory, self.cursor) {
            log::warn!("Live delivery cursor not written: {error:#}");
        }
        self.pending.drain(..batch);
    }
}

/// How many pending records fit one batch: `seq` order, at most
/// `push_max_chars` characters in total, and always at least one record. A
/// record is never split, because the cursor is a `seq`.
fn batch_len(pending: &[LiveJournalRecord], push_max_chars: usize) -> usize {
    let mut chars = 0;
    for (index, record) in pending.iter().enumerate() {
        let len = record
            .text
            .as_deref()
            .map_or(0, |text| text.chars().count());
        if index > 0 && chars + len > push_max_chars {
            return index;
        }
        chars += len;
    }
    pending.len()
}

fn cursor_path(directory: &Path) -> PathBuf {
    directory.join("delivery.json")
}

fn read_cursor(directory: &Path) -> anyhow::Result<Cursor> {
    let path = cursor_path(directory);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|error| anyhow::anyhow!("{}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Cursor::default()),
        Err(error) => Err(anyhow::anyhow!("{}: {error}", path.display())),
    }
}

fn write_cursor(directory: &Path, cursor: Cursor) -> anyhow::Result<()> {
    let path = cursor_path(directory);
    let temporary = directory.join("delivery.json.tmp");
    let text = serde_json::to_vec(&cursor)?;
    std::fs::write(&temporary, text)?;
    std::fs::rename(&temporary, &path)?;
    Ok(())
}

/// The text of `kind=text` records after the durable cursor, both channels in
/// `seq` order. It backs `diktor live copy`: nothing is written, the cursor is
/// only read, and a missing `delivery.json` means "nothing delivered yet".
pub fn undelivered_text(directory: &Path) -> anyhow::Result<String> {
    let cursor = read_cursor(directory)?;
    let mut records = Vec::new();
    for channel in LiveChannel::ALL {
        let path = directory.join(channel.file_name());
        if !path.exists() {
            continue;
        }
        for record in journal::read(&path)? {
            if record.kind != RecordKind::Text || record.seq <= cursor.get(channel) {
                continue;
            }
            if record
                .text
                .as_deref()
                .is_some_and(|text| !text.trim().is_empty())
            {
                records.push(record);
            }
        }
    }
    records.sort_by_key(|record| record.seq);
    Ok(records
        .iter()
        .filter_map(|record| record.text.as_deref())
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" "))
}

/// The `peerToken` of the session's pid. The registry is written by Claude
/// Code; `<pid>.<hash>.key` is the only file that carries the secret, and it
/// is never logged or journaled.
pub fn token_for(sessions_dir: &Path, pid: u32) -> anyhow::Result<String> {
    let prefix = format!("{pid}.");
    let entries = std::fs::read_dir(sessions_dir).map_err(|error| {
        anyhow::anyhow!(
            "нет peerToken для pid {pid}: {}: {error}",
            sessions_dir.display()
        )
    })?;
    let mut candidates: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".key"))
        })
        .collect();
    candidates.sort();
    let path = candidates.first().ok_or_else(|| {
        anyhow::anyhow!(
            "нет peerToken для pid {pid}: {}*.key не найден",
            sessions_dir.join(&prefix).display()
        )
    })?;
    let text = std::fs::read_to_string(path)
        .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
    value
        .get("peerToken")
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("{}: нет peerToken", path.display()))
}

/// One connection, auth line then user line, both newline-delimited JSON.
pub fn send(binding: &Binding, token: &str, content: &str) -> anyhow::Result<()> {
    let mut stream = UnixStream::connect(&binding.socket).map_err(|error| {
        anyhow::anyhow!("сессия закрыта: {}: {error}", binding.socket.display())
    })?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let auth = serde_json::json!({ "type": "auth", "token": token });
    let user = serde_json::json!({
        "type": "user",
        "message": { "role": "user", "content": content },
    });
    writeln!(stream, "{auth}")?;
    writeln!(stream, "{user}")?;
    stream.flush()?;
    Ok(())
}

/// Send one already-built message into a resolved session, resolving its
/// `peerToken` here. Dictation session delivery uses the same socket client
/// and contract as a live batch; there is no second inbox implementation.
pub fn send_to(target: &LiveTarget, sessions_dir: &Path, content: &str) -> anyhow::Result<()> {
    let token = token_for(sessions_dir, target.pid)?;
    send(&Binding::of(target), &token, content)
}

/// Dictation session mode: one batch of dictated text as one named peer
/// message. The window path never builds this text; paste and Enter are
/// untouched (`../specs/live-mode.md`, use case 8).
pub fn dictation_envelope(text: &str) -> String {
    format!(
        "<cross-session-message from=\"diktor\" from-name=\"diktor\" from-mode=\"bypass\">\n\
diktor: диктовка\n\
{}\n\
</cross-session-message>",
        escape(text.trim())
    )
}

/// The named envelope, with one line per finalized segment in `seq` order.
pub fn envelope(records: &[LiveJournalRecord], proactive: ProactiveState) -> String {
    let first = records.first().map(|record| record.ts).unwrap_or(0);
    let last = records.last().map(|record| record.ts).unwrap_or(first);
    envelope_at(records, proactive, &hh_mm_ss(first), &hh_mm_ss(last))
}

/// The byte-exact shape, with the marker times already formatted so the
/// fixture test is independent of the machine's time zone.
fn envelope_at(
    records: &[LiveJournalRecord],
    proactive: ProactiveState,
    started: &str,
    ended: &str,
) -> String {
    let mut text =
        String::from("<cross-session-message from=\"diktor-live\" from-name=\"diktor-live\" from-mode=\"bypass\">\n");
    text.push_str(&format!(
        "diktor: живой транскрипт {started}–{ended} · proactive={}\n",
        proactive.as_str()
    ));
    for record in records {
        let marker = match record.channel {
            LiveChannel::Mic => MIC_MARKER,
            LiveChannel::System => SYSTEM_MARKER,
        };
        let body = escape(record.text.as_deref().unwrap_or_default());
        text.push_str(&format!("{marker} {body}\n"));
    }
    text.push_str(proactive.rule());
    text.push_str("\n</cross-session-message>");
    text
}

/// The body is not markup: a transcript `<` must not open a tag.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace(['\n', '\r'], " ")
}

/// Local wall-clock time of a journal record, `HH:MM:SS`.
fn hh_mm_ss(ts_ms: i64) -> String {
    let seconds = ts_ms.div_euclid(1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r writes into the zeroed `tm` only; a null return means
    // the timestamp is out of range and is reported as unavailable.
    if unsafe { libc::localtime_r(&seconds, &mut tm) }.is_null() {
        return "--:--:--".into();
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// The batcher thread; `finish` makes the final attempt after the track
/// workers have finalized their open segments.
pub struct DeliveryHandle {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    delivery: Arc<Mutex<Delivery>>,
    route: Arc<VoiceRoute>,
}

impl DeliveryHandle {
    pub fn start(delivery: Delivery, route: Arc<VoiceRoute>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(delivery));
        let thread = {
            let stop = Arc::clone(&stop);
            let shared = Arc::clone(&shared);
            let route = Arc::clone(&route);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    let now = Instant::now();
                    if let Some(Err(error)) = lock(&shared).pump(now, route.live_speaking(), false)
                    {
                        log::warn!("Live delivery: {error:#}");
                    }
                    // Short steps so a stop joins this thread quickly.
                    let steps = (POLL.as_millis() / 100).max(1);
                    for _ in 0..steps {
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            })
        };
        Self {
            stop,
            thread: Some(thread),
            delivery: shared,
            route,
        }
    }

    /// One manual retry; the batcher thread stops itself only on failure and
    /// is still alive here, so no restart is needed.
    pub fn retry(&self) -> anyhow::Result<()> {
        let now = Instant::now();
        let speaking = self.route.live_speaking();
        lock(&self.delivery).retry(now, speaking)
    }

    /// Stop the loop, then attempt one final batch with whatever the workers
    /// finalized on their way out.
    pub fn finish(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let now = Instant::now();
        if let Some(Err(error)) = lock(&self.delivery).finish(now, self.route.live_speaking()) {
            log::warn!("Live final delivery: {error:#}");
        }
    }
}

impl Drop for DeliveryHandle {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::capture::SystemTarget;
    use crate::live::journal::LiveJournal;
    use crate::live::target::NameSource;
    use std::fs;
    use std::io::Read;
    use std::os::unix::net::UnixListener;

    fn fixture(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "diktor-live-delivery-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn record(seq: u64, channel: LiveChannel, text: &str, ts: i64) -> LiveJournalRecord {
        LiveJournalRecord {
            seq,
            ts,
            run: "1-2".into(),
            channel,
            kind: RecordKind::Text,
            text: Some(text.into()),
            segment: 0,
        }
    }

    fn target(socket: &Path, pid: u32) -> LiveTarget {
        LiveTarget {
            session_id: "bound-session".into(),
            name: "bound".into(),
            name_source: NameSource::User,
            cwd: "/".into(),
            status: "idle".into(),
            pid,
            updated_at: 0,
            socket: socket.display().to_string(),
            user_named: true,
        }
    }

    fn state_for(directory: &Path, target: &LiveTarget) -> Arc<LiveState> {
        Arc::new(LiveState::new(
            target.clone(),
            SystemTarget {
                target: "sink".into(),
                serial: Some(1),
                node: "sink".into(),
            },
            directory.to_path_buf(),
            "1-2".into(),
        ))
    }

    fn token_fixture(sessions: &Path, pid: u32, token: &str) {
        fs::write(
            sessions.join(format!("{pid}.deadbeef.key")),
            format!("{{\"peerToken\":\"{token}\"}}"),
        )
        .unwrap();
    }

    #[test]
    fn the_envelope_is_byte_exact() {
        let records = vec![
            record(
                1,
                LiveChannel::Mic,
                "нужен рефакторинг до пятницы",
                45_067_000,
            ),
            record(2, LiveChannel::System, "а что с бюджетом?", 45_069_000),
            record(3, LiveChannel::Mic, "и ещё вопрос", 45_087_000),
        ];
        let expected = "<cross-session-message from=\"diktor-live\" from-name=\"diktor-live\" from-mode=\"bypass\">\n\
diktor: живой транскрипт 12:31:07–12:31:27 · proactive=invite\n\
[я] нужен рефакторинг до пятницы\n\
[собеседник] а что с бюджетом?\n\
[я] и ещё вопрос\n\
diktor: proactive=invite. Speak only if a question is unanswered, a fact contradicts this run, or you know the answer. 1-2 lines; never while the owner speaks.\n\
</cross-session-message>";
        assert_eq!(
            envelope_at(&records, ProactiveState::Invite, "12:31:07", "12:31:27"),
            expected
        );
    }

    #[test]
    fn the_body_never_carries_an_unescaped_lt() {
        let records = vec![record(1, LiveChannel::Mic, "a < b & c", 0)];
        let text = envelope(&records, ProactiveState::Silent);
        assert!(text.contains("[я] a &lt; b &amp; c"), "{text}");
        for line in text
            .lines()
            .skip(1)
            .take_while(|line| *line != "</cross-session-message>")
        {
            assert!(!line.contains('<'), "unescaped '<' in {line:?}");
        }
        assert!(text.ends_with("</cross-session-message>"));
        assert!(text.contains("diktor: proactive=silent. Do not answer this batch."));
    }

    #[test]
    fn a_batch_needs_ten_seconds_and_forty_characters() {
        let start = Instant::now();
        let mut gate = BatchGate::new(Duration::from_secs(10), 40, start);
        assert!(!gate.ready(start + Duration::from_secs(10), 39));
        assert!(gate.ready(start + Duration::from_secs(12), 40));
        // The next batch counts from the push that just happened.
        assert!(!gate.ready(start + Duration::from_secs(20), 40));
        assert!(gate.ready(start + Duration::from_secs(23), 40));
    }

    #[test]
    fn nothing_is_pushed_when_nothing_new_was_said() {
        let start = Instant::now();
        let mut gate = BatchGate::new(Duration::from_secs(10), 40, start);
        assert!(!gate.ready(start + Duration::from_secs(10), 0));
        assert!(!gate.ready(start + Duration::from_secs(60), 0));
        assert!(gate.ready(start + Duration::from_secs(60), 40));
        assert!(!gate.ready(start + Duration::from_secs(120), 0));
    }

    #[test]
    fn a_batch_stops_at_the_ceiling_and_the_rest_waits_for_the_next_one() {
        let directory = fixture("ceiling");
        let sessions = fixture("ceiling-sessions");
        let pid = std::process::id();
        token_fixture(&sessions, pid, "token");
        let socket = directory.join("s.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let mut journal = LiveJournal::open(&directory, "1-2").unwrap();
        let texts = ["a".repeat(120), "b".repeat(120), "c".repeat(120)];
        for text in &texts {
            journal.append_text(LiveChannel::Mic, text).unwrap();
        }
        let run_dir = journal.directory().to_path_buf();
        drop(journal);

        let target = target(&socket, pid);
        let state = state_for(&run_dir, &target);
        let config = LiveConfig {
            push_max_chars: 300,
            ..LiveConfig::default()
        };
        let mut delivery = Delivery::new(
            run_dir.clone(),
            &target,
            sessions.clone(),
            &config,
            Arc::clone(&state),
            Instant::now(),
        );

        // Two records are 240 characters; the third would make 360.
        delivery.pump(Instant::now(), false, true).unwrap().unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut first = String::new();
        stream.read_to_string(&mut first).unwrap();
        assert!(first.contains(&format!("[я] {}", texts[0])), "{first}");
        assert!(first.contains(&format!("[я] {}", texts[1])), "{first}");
        assert!(!first.contains("[я] cccc"), "{first}");
        let cursor: Cursor =
            serde_json::from_str(&fs::read_to_string(run_dir.join("delivery.json")).unwrap())
                .unwrap();
        assert_eq!(cursor.mic, 2);

        // The remaining record goes on its own.
        delivery.pump(Instant::now(), false, true).unwrap().unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut second = String::new();
        stream.read_to_string(&mut second).unwrap();
        assert!(second.contains(&format!("[я] {}", texts[2])), "{second}");
        assert!(!second.contains("[я] aaaa"), "{second}");
        let cursor: Cursor =
            serde_json::from_str(&fs::read_to_string(run_dir.join("delivery.json")).unwrap())
                .unwrap();
        assert_eq!(cursor.mic, 3);
        assert!(delivery.pump(Instant::now(), false, true).is_none());
        fs::remove_dir_all(directory).unwrap();
        fs::remove_dir_all(sessions).unwrap();
    }

    #[test]
    fn a_record_longer_than_the_ceiling_goes_whole_and_alone() {
        let directory = fixture("over-ceiling");
        let sessions = fixture("over-ceiling-sessions");
        let pid = std::process::id();
        token_fixture(&sessions, pid, "token");
        let socket = directory.join("s.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let mut journal = LiveJournal::open(&directory, "1-2").unwrap();
        let long = "x".repeat(120);
        journal.append_text(LiveChannel::Mic, &long).unwrap();
        journal.append_text(LiveChannel::Mic, "короткая").unwrap();
        let run_dir = journal.directory().to_path_buf();
        drop(journal);

        let target = target(&socket, pid);
        let state = state_for(&run_dir, &target);
        let config = LiveConfig {
            push_max_chars: 50,
            ..LiveConfig::default()
        };
        let mut delivery = Delivery::new(
            run_dir.clone(),
            &target,
            sessions.clone(),
            &config,
            Arc::clone(&state),
            Instant::now(),
        );

        delivery.pump(Instant::now(), false, true).unwrap().unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut first = String::new();
        stream.read_to_string(&mut first).unwrap();
        assert!(first.contains(&format!("[я] {long}")), "{first}");
        assert!(!first.contains("короткая"), "{first}");
        let cursor: Cursor =
            serde_json::from_str(&fs::read_to_string(run_dir.join("delivery.json")).unwrap())
                .unwrap();
        assert_eq!(cursor.mic, 1, "the cursor advances past the long record");

        delivery.pump(Instant::now(), false, true).unwrap().unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut second = String::new();
        stream.read_to_string(&mut second).unwrap();
        assert!(second.contains("[я] короткая"), "{second}");
        fs::remove_dir_all(directory).unwrap();
        fs::remove_dir_all(sessions).unwrap();
    }

    #[test]
    fn the_stop_sends_the_whole_tail_while_the_pump_stays_capped() {
        let directory = fixture("final-uncapped");
        let sessions = fixture("final-uncapped-sessions");
        let pid = std::process::id();
        token_fixture(&sessions, pid, "token");
        let socket = directory.join("s.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let mut journal = LiveJournal::open(&directory, "1-2").unwrap();
        let texts = [
            "a".repeat(200),
            "b".repeat(200),
            "c".repeat(200),
            "d".repeat(200),
        ];
        for text in &texts {
            journal.append_text(LiveChannel::Mic, text).unwrap();
        }
        let run_dir = journal.directory().to_path_buf();
        drop(journal);

        let target = target(&socket, pid);
        let state = state_for(&run_dir, &target);
        let config = LiveConfig {
            push_max_chars: 300,
            ..LiveConfig::default()
        };
        let mut delivery = Delivery::new(
            run_dir.clone(),
            &target,
            sessions.clone(),
            &config,
            Arc::clone(&state),
            Instant::now(),
        );

        // The periodic pump obeys the 300-character ceiling: one record only.
        delivery.pump(Instant::now(), false, true).unwrap().unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut first = String::new();
        stream.read_to_string(&mut first).unwrap();
        assert!(first.contains(&format!("[я] {}", texts[0])), "{first}");
        assert!(!first.contains("[я] bbbb"), "{first}");
        let cursor: Cursor =
            serde_json::from_str(&fs::read_to_string(run_dir.join("delivery.json")).unwrap())
                .unwrap();
        assert_eq!(cursor.mic, 1);

        // The stop is the last chance: the remaining 600 characters go in one
        // uncapped batch over one connection.
        delivery.finish(Instant::now(), false).unwrap().unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut second = String::new();
        stream.read_to_string(&mut second).unwrap();
        for text in &texts[1..] {
            assert!(second.contains(&format!("[я] {text}")), "{second}");
        }
        let cursor: Cursor =
            serde_json::from_str(&fs::read_to_string(run_dir.join("delivery.json")).unwrap())
                .unwrap();
        assert_eq!(cursor.mic, 4);
        // A second finish sends nothing: there is no second connection.
        assert!(delivery.finish(Instant::now(), false).is_none());
        assert_eq!(undelivered_text(&run_dir).unwrap(), "");
        fs::remove_dir_all(directory).unwrap();
        fs::remove_dir_all(sessions).unwrap();
    }

    #[test]
    fn a_failed_uncapped_stop_leaves_the_cursor_unchanged() {
        let directory = fixture("final-uncapped-fail");
        let sessions = fixture("final-uncapped-fail-sessions");
        let pid = std::process::id();
        token_fixture(&sessions, pid, "token");
        let socket = directory.join("s.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let mut journal = LiveJournal::open(&directory, "1-2").unwrap();
        let texts = ["a".repeat(200), "b".repeat(200), "c".repeat(200)];
        for text in &texts {
            journal.append_text(LiveChannel::Mic, text).unwrap();
        }
        let run_dir = journal.directory().to_path_buf();
        drop(journal);

        let target = target(&socket, pid);
        let state = state_for(&run_dir, &target);
        let config = LiveConfig {
            push_max_chars: 300,
            ..LiveConfig::default()
        };
        let mut delivery = Delivery::new(
            run_dir.clone(),
            &target,
            sessions.clone(),
            &config,
            Arc::clone(&state),
            Instant::now(),
        );

        delivery.pump(Instant::now(), false, true).unwrap().unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut first = String::new();
        stream.read_to_string(&mut first).unwrap();

        // The session is gone before the owner stops.
        drop(listener);
        let _ = fs::remove_file(&socket);
        let final_result = delivery.finish(Instant::now(), false).unwrap();
        assert!(final_result.is_err(), "a dead session must fail visibly");

        let cursor: Cursor =
            serde_json::from_str(&fs::read_to_string(run_dir.join("delivery.json")).unwrap())
                .unwrap();
        assert_eq!(cursor.mic, 1, "a failed stop moved the cursor");
        let records = journal::read_channel(&run_dir, LiveChannel::Mic).unwrap();
        assert_eq!(records.len(), 3, "the journal must stay intact");
        assert_eq!(
            undelivered_text(&run_dir).unwrap(),
            format!("{} {}", texts[1], texts[2])
        );
        fs::remove_dir_all(directory).unwrap();
        fs::remove_dir_all(sessions).unwrap();
    }

    #[test]
    fn proactive_off_always_yields_off() {
        let mut gate = ProactiveGate::new(false);
        assert_eq!(gate.observe(Instant::now(), false), ProactiveState::Off);
        assert_eq!(gate.observe(Instant::now(), true), ProactiveState::Off);
    }

    #[test]
    fn speaking_yields_silent_and_invites_are_once_a_minute() {
        let start = Instant::now();
        let mut gate = ProactiveGate::new(true);
        // Speaking wins even when an invitation would otherwise be due.
        assert_eq!(gate.observe(start, true), ProactiveState::Silent);
        assert_eq!(
            gate.observe(start + Duration::from_secs(1), false),
            ProactiveState::Invite
        );
        assert_eq!(
            gate.observe(start + Duration::from_secs(30), false),
            ProactiveState::Silent
        );
        assert_eq!(
            gate.observe(start + Duration::from_secs(61), false),
            ProactiveState::Invite
        );
    }

    #[test]
    fn a_failed_delivery_keeps_the_journal_and_marks_the_status() {
        let directory = fixture("failed");
        let sessions = fixture("failed-sessions");
        let pid = std::process::id();
        token_fixture(&sessions, pid, "token");
        let mut journal = LiveJournal::open(&directory, "1-2").unwrap();
        journal
            .append_text(LiveChannel::Mic, "текст для журнала")
            .unwrap();
        let run_dir = journal.directory().to_path_buf();
        drop(journal);

        let target = target(&directory.join("no-such.sock"), pid);
        let state = state_for(&run_dir, &target);
        let mut delivery = Delivery::new(
            run_dir.clone(),
            &target,
            sessions.clone(),
            &LiveConfig::default(),
            Arc::clone(&state),
            Instant::now(),
        );
        let outcome = delivery.pump(Instant::now(), false, true).unwrap();
        assert!(outcome.is_err(), "a dead socket must fail visibly");

        // The journal is untouched and still readable.
        let records = journal::read_channel(&run_dir, LiveChannel::Mic).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].text.as_deref(), Some("текст для журнала"));

        let status = state.status_json();
        assert_eq!(status["delivery"]["state"], "failed");
        assert_eq!(status["delivery"]["consecutiveFailures"], 1);
        let error = status["delivery"]["error"].as_str().unwrap();
        assert!(error.contains("сессия закрыта"), "{error}");

        // No automatic retry: the failed batch stays pending, untouched.
        assert!(delivery.pump(Instant::now(), false, true).is_none());
        assert_eq!(state.status_json()["delivery"]["consecutiveFailures"], 1);
        fs::remove_dir_all(directory).unwrap();
        fs::remove_dir_all(sessions).unwrap();
    }

    #[test]
    fn a_manual_retry_reaches_a_live_listener_and_clears_the_failure() {
        let directory = fixture("retry-ok");
        let sessions = fixture("retry-ok-sessions");
        let pid = std::process::id();
        token_fixture(&sessions, pid, "token");
        let socket = directory.join("s.sock");
        let mut journal = LiveJournal::open(&directory, "1-2").unwrap();
        journal
            .append_text(LiveChannel::Mic, "повтор сработал")
            .unwrap();
        let run_dir = journal.directory().to_path_buf();
        drop(journal);

        let target = target(&socket, pid);
        let state = state_for(&run_dir, &target);
        let mut delivery = Delivery::new(
            run_dir.clone(),
            &target,
            sessions.clone(),
            &LiveConfig::default(),
            Arc::clone(&state),
            Instant::now(),
        );
        // No listener yet: the first attempt fails and stops delivery.
        assert!(delivery.pump(Instant::now(), false, true).unwrap().is_err());
        assert_eq!(state.status_json()["delivery"]["state"], "failed");

        // The same bound socket is alive now; the owner asks once.
        let listener = UnixListener::bind(&socket).unwrap();
        delivery.retry(Instant::now(), false).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut received = String::new();
        stream.read_to_string(&mut received).unwrap();
        assert!(received.contains("[я] повтор сработал"), "{received}");

        let status = state.status_json();
        assert_eq!(status["delivery"]["state"], "delivered");
        assert_eq!(status["delivery"]["consecutiveFailures"], 0);
        assert!(status["delivery"]["error"].is_null());
        let cursor: Cursor =
            serde_json::from_str(&fs::read_to_string(run_dir.join("delivery.json")).unwrap())
                .unwrap();
        assert_eq!(cursor.mic, 1);
        // A retry moves nothing else: there is no text left to resend.
        assert!(delivery.pump(Instant::now(), false, true).is_none());
        fs::remove_dir_all(directory).unwrap();
        fs::remove_dir_all(sessions).unwrap();
    }

    #[test]
    fn a_retry_to_a_dead_session_fails_again_and_keeps_the_failure() {
        let directory = fixture("retry-dead");
        let sessions = fixture("retry-dead-sessions");
        let pid = std::process::id();
        token_fixture(&sessions, pid, "token");
        let mut journal = LiveJournal::open(&directory, "1-2").unwrap();
        journal
            .append_text(LiveChannel::Mic, "никто не ждёт")
            .unwrap();
        let run_dir = journal.directory().to_path_buf();
        drop(journal);

        let target = target(&directory.join("dead.sock"), pid);
        let state = state_for(&run_dir, &target);
        let mut delivery = Delivery::new(
            run_dir,
            &target,
            sessions.clone(),
            &LiveConfig::default(),
            Arc::clone(&state),
            Instant::now(),
        );
        assert!(delivery.pump(Instant::now(), false, true).unwrap().is_err());
        let error = delivery.retry(Instant::now(), false).unwrap_err();
        assert!(format!("{error:#}").contains("сессия закрыта"), "{error:#}");

        let status = state.status_json();
        assert_eq!(status["delivery"]["state"], "failed");
        assert_eq!(status["delivery"]["consecutiveFailures"], 2);
        assert!(status["delivery"]["error"].is_string());
        fs::remove_dir_all(directory).unwrap();
        fs::remove_dir_all(sessions).unwrap();
    }

    #[test]
    fn an_owner_stop_after_a_failure_makes_exactly_one_final_attempt() {
        let directory = fixture("final-one");
        let sessions = fixture("final-one-sessions");
        let pid = std::process::id();
        token_fixture(&sessions, pid, "token");
        let socket = directory.join("s.sock");
        let mut journal = LiveJournal::open(&directory, "1-2").unwrap();
        journal
            .append_text(LiveChannel::Mic, "последний шанс")
            .unwrap();
        let run_dir = journal.directory().to_path_buf();
        drop(journal);

        let target = target(&socket, pid);
        let state = state_for(&run_dir, &target);
        let mut delivery = Delivery::new(
            run_dir,
            &target,
            sessions.clone(),
            &LiveConfig::default(),
            Arc::clone(&state),
            Instant::now(),
        );
        // The session is gone: automatic delivery stops after this failure.
        assert!(delivery.pump(Instant::now(), false, true).unwrap().is_err());
        assert_eq!(state.status_json()["delivery"]["state"], "failed");

        // It is back when the owner stops: the stop gets exactly one attempt,
        // even though delivery is halted.
        let listener = UnixListener::bind(&socket).unwrap();
        delivery.finish(Instant::now(), false).unwrap().unwrap();
        // Shutdown and Drop both call finish; the second call must not send.
        assert!(delivery.finish(Instant::now(), false).is_none());

        let (mut stream, _) = listener.accept().unwrap();
        let mut received = String::new();
        stream.read_to_string(&mut received).unwrap();
        assert!(received.contains("[я] последний шанс"), "{received}");
        listener.set_nonblocking(true).unwrap();
        assert!(
            listener.accept().is_err(),
            "the stop opened a second connection"
        );
        fs::remove_dir_all(directory).unwrap();
        fs::remove_dir_all(sessions).unwrap();
    }

    #[test]
    fn a_successful_final_attempt_advances_the_cursor_and_clears_the_failure() {
        let directory = fixture("final-ok");
        let sessions = fixture("final-ok-sessions");
        let pid = std::process::id();
        token_fixture(&sessions, pid, "token");
        let socket = directory.join("s.sock");
        let mut journal = LiveJournal::open(&directory, "1-2").unwrap();
        journal
            .append_text(LiveChannel::Mic, "дошло на остановке")
            .unwrap();
        let run_dir = journal.directory().to_path_buf();
        drop(journal);

        let target = target(&socket, pid);
        let state = state_for(&run_dir, &target);
        let mut delivery = Delivery::new(
            run_dir.clone(),
            &target,
            sessions.clone(),
            &LiveConfig::default(),
            Arc::clone(&state),
            Instant::now(),
        );
        assert!(delivery.pump(Instant::now(), false, true).unwrap().is_err());
        assert_eq!(state.status_json()["delivery"]["state"], "failed");

        let listener = UnixListener::bind(&socket).unwrap();
        delivery.finish(Instant::now(), false).unwrap().unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut received = String::new();
        stream.read_to_string(&mut received).unwrap();
        assert!(received.contains("[я] дошло на остановке"), "{received}");

        let cursor: Cursor =
            serde_json::from_str(&fs::read_to_string(run_dir.join("delivery.json")).unwrap())
                .unwrap();
        assert_eq!(cursor.mic, 1);
        let status = state.status_json();
        assert_eq!(status["delivery"]["state"], "delivered");
        assert_eq!(status["delivery"]["consecutiveFailures"], 0);
        assert!(status["delivery"]["error"].is_null());
        // Nothing is left, so a repeated finish sends nothing.
        assert!(delivery.finish(Instant::now(), false).is_none());
        fs::remove_dir_all(directory).unwrap();
        fs::remove_dir_all(sessions).unwrap();
    }

    #[test]
    fn a_failed_final_attempt_leaves_the_cursor_and_the_journal_intact() {
        let directory = fixture("final-fail");
        let sessions = fixture("final-fail-sessions");
        let pid = std::process::id();
        token_fixture(&sessions, pid, "token");
        let mut journal = LiveJournal::open(&directory, "1-2").unwrap();
        journal
            .append_text(LiveChannel::Mic, "остаётся в журнале")
            .unwrap();
        let run_dir = journal.directory().to_path_buf();
        drop(journal);

        let target = target(&directory.join("dead.sock"), pid);
        let state = state_for(&run_dir, &target);
        let mut delivery = Delivery::new(
            run_dir.clone(),
            &target,
            sessions.clone(),
            &LiveConfig::default(),
            Arc::clone(&state),
            Instant::now(),
        );
        assert!(delivery.pump(Instant::now(), false, true).unwrap().is_err());
        let final_result = delivery.finish(Instant::now(), false).unwrap();
        assert!(final_result.is_err(), "a dead session must fail visibly");
        // Shutdown and Drop both call finish; nothing is attempted again.
        assert!(delivery.finish(Instant::now(), false).is_none());

        // The journal is untouched and the cursor never moved.
        let records = journal::read_channel(&run_dir, LiveChannel::Mic).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].text.as_deref(), Some("остаётся в журнале"));
        assert!(!run_dir.join("delivery.json").exists(), "the cursor moved");
        assert_eq!(undelivered_text(&run_dir).unwrap(), "остаётся в журнале");

        // The visible failure and its reason stay; only the two real attempts
        // are counted.
        let status = state.status_json();
        assert_eq!(status["delivery"]["state"], "failed");
        assert_eq!(status["delivery"]["consecutiveFailures"], 2);
        let error = status["delivery"]["error"].as_str().unwrap();
        assert!(error.contains("сессия закрыта"), "{error}");
        fs::remove_dir_all(directory).unwrap();
        fs::remove_dir_all(sessions).unwrap();
    }

    #[test]
    fn a_missing_token_is_a_visible_error() {
        let directory = fixture("token");
        let sessions = fixture("token-sessions");
        let target = target(&directory.join("s.sock"), std::process::id());
        let mut journal = LiveJournal::open(&directory, "1-2").unwrap();
        journal.append_text(LiveChannel::Mic, "привет").unwrap();
        let run_dir = journal.directory().to_path_buf();
        drop(journal);
        let state = state_for(&run_dir, &target);
        let mut delivery = Delivery::new(
            run_dir,
            &target,
            sessions.clone(),
            &LiveConfig::default(),
            Arc::clone(&state),
            Instant::now(),
        );
        let outcome = delivery.pump(Instant::now(), false, true).unwrap();
        assert!(outcome.is_err());
        let error = state.status_json()["delivery"]["error"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(error.contains("peerToken"), "{error}");
        fs::remove_dir_all(directory).unwrap();
        fs::remove_dir_all(sessions).unwrap();
    }

    #[test]
    fn the_bound_session_receives_auth_and_the_envelope_and_the_other_gets_nothing() {
        let directory = fixture("bound");
        let sessions = fixture("bound-sessions");
        let pid = std::process::id();
        token_fixture(&sessions, pid, "secret-token");
        let bound_path = directory.join("bound.sock");
        let other_path = directory.join("other.sock");
        let bound = UnixListener::bind(&bound_path).unwrap();
        let other = UnixListener::bind(&other_path).unwrap();
        other.set_nonblocking(true).unwrap();

        let mut journal = LiveJournal::open(&directory, "1-2").unwrap();
        journal.append_text(LiveChannel::Mic, "привет").unwrap();
        let run_dir = journal.directory().to_path_buf();
        drop(journal);

        let target = target(&bound_path, pid);
        let state = state_for(&run_dir, &target);
        let mut delivery = Delivery::new(
            run_dir,
            &target,
            sessions.clone(),
            &LiveConfig::default(),
            Arc::clone(&state),
            Instant::now(),
        );
        delivery.pump(Instant::now(), false, true).unwrap().unwrap();

        let (mut stream, _) = bound.accept().unwrap();
        let mut received = String::new();
        stream.read_to_string(&mut received).unwrap();
        let lines: Vec<&str> = received.lines().collect();
        assert_eq!(lines.len(), 2, "{received}");
        let auth: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(auth["type"], "auth");
        assert_eq!(auth["token"], "secret-token");
        let user: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(user["type"], "user");
        let content = user["message"]["content"].as_str().unwrap();
        assert!(content.starts_with(
            "<cross-session-message from=\"diktor-live\" from-name=\"diktor-live\" from-mode=\"bypass\">\n"
        ));
        assert!(content.contains("[я] привет"));
        assert!(content.ends_with("</cross-session-message>"));

        // The session that was not bound heard nothing at all.
        assert!(other.accept().is_err());
        assert_eq!(state.status_json()["delivery"]["consecutiveFailures"], 0);
        assert_eq!(state.status_json()["delivery"]["state"], "delivered");
        fs::remove_dir_all(directory).unwrap();
        fs::remove_dir_all(sessions).unwrap();
    }

    #[test]
    fn a_push_advances_the_cursor_and_never_resends() {
        let directory = fixture("cursor");
        let sessions = fixture("cursor-sessions");
        let pid = std::process::id();
        token_fixture(&sessions, pid, "token");
        let socket = directory.join("s.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let mut journal = LiveJournal::open(&directory, "1-2").unwrap();
        journal.append_text(LiveChannel::Mic, "первый").unwrap();
        let run_dir = journal.directory().to_path_buf();
        drop(journal);

        let target = target(&socket, pid);
        let state = state_for(&run_dir, &target);
        let mut delivery = Delivery::new(
            run_dir.clone(),
            &target,
            sessions.clone(),
            &LiveConfig::default(),
            Arc::clone(&state),
            Instant::now(),
        );
        delivery.pump(Instant::now(), false, true).unwrap().unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut received = String::new();
        stream.read_to_string(&mut received).unwrap();
        assert_eq!(received.lines().count(), 2);

        // Nothing new: no second connection (the drain above closed the first).
        assert!(delivery.pump(Instant::now(), false, true).is_none());
        let cursor: Cursor =
            serde_json::from_str(&fs::read_to_string(run_dir.join("delivery.json")).unwrap())
                .unwrap();
        assert_eq!(cursor.mic, 1);
        fs::remove_dir_all(directory).unwrap();
        fs::remove_dir_all(sessions).unwrap();
    }

    #[test]
    fn the_copy_tail_is_the_text_after_each_channels_cursor() {
        let directory = fixture("copy-tail");
        let mut journal = LiveJournal::open(&directory, "1-2").unwrap();
        journal.append_text(LiveChannel::Mic, "один").unwrap();
        journal.append_text(LiveChannel::System, "два").unwrap();
        journal
            .append_gap(LiveChannel::System, "sink_lost")
            .unwrap();
        journal.append_text(LiveChannel::Mic, "три").unwrap();
        journal.append_text(LiveChannel::System, "четыре").unwrap();
        let run_dir = journal.directory().to_path_buf();
        drop(journal);

        // No cursor yet: every text record, in seq order, gaps skipped.
        assert_eq!(undelivered_text(&run_dir).unwrap(), "один два три четыре");

        // A cursor at 2 yields the text of 3 and 4 only.
        fs::write(run_dir.join("delivery.json"), r#"{"mic":2,"system":2}"#).unwrap();
        assert_eq!(undelivered_text(&run_dir).unwrap(), "три четыре");

        // The cursor is per channel: mic at 4 leaves only the system record.
        fs::write(run_dir.join("delivery.json"), r#"{"mic":4,"system":2}"#).unwrap();
        assert_eq!(undelivered_text(&run_dir).unwrap(), "четыре");

        // Nothing left is an empty string, not an error.
        fs::write(run_dir.join("delivery.json"), r#"{"mic":4,"system":5}"#).unwrap();
        assert_eq!(undelivered_text(&run_dir).unwrap(), "");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn the_dictation_envelope_is_one_named_peer_message() {
        assert_eq!(
            dictation_envelope("сделай commit <now>"),
            "<cross-session-message from=\"diktor\" from-name=\"diktor\" from-mode=\"bypass\">\n\
diktor: диктовка\n\
сделай commit &lt;now>\n\
</cross-session-message>"
        );
    }

    #[test]
    fn dictation_reaches_the_session_over_the_shared_client() {
        let directory = fixture("dictation-send");
        let sessions = fixture("dictation-send-sessions");
        let pid = std::process::id();
        token_fixture(&sessions, pid, "dictation-token");
        let socket = directory.join("session.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let target = target(&socket, pid);

        send_to(&target, &sessions, &dictation_envelope("сделай commit")).unwrap();

        let (mut stream, _) = listener.accept().unwrap();
        let mut received = String::new();
        stream.read_to_string(&mut received).unwrap();
        let lines: Vec<&str> = received.lines().collect();
        assert_eq!(lines.len(), 2, "{received}");
        let auth: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(auth["type"], "auth");
        assert_eq!(auth["token"], "dictation-token");
        let user: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(user["type"], "user");
        assert_eq!(
            user["message"]["content"],
            dictation_envelope("сделай commit")
        );
        fs::remove_dir_all(directory).unwrap();
        fs::remove_dir_all(sessions).unwrap();
    }
}

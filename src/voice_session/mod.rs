pub(crate) mod bar_state;
mod desktop;
pub mod state;

use crate::audio::VoiceAudio;
use crate::engine::{voice_error_code, Transcriber};
use crate::journal::{Journal, Phrase};
use crate::live::delivery;
use crate::live::mode::{Mode, ModeGuard};
use crate::live::registry;
use crate::live::target::LiveTarget;
use bar_state::{BarState, DictationBar};
use desktop::DesktopBridge;
use serde::Deserialize;
use state::{
    lock, BoundaryMarker, PasteRequest, Rewrite, Snapshot, Status, Target, VoiceQueue,
    COMMIT_TIMEOUT,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A terminal may still be reading the bracketed paste when Enter arrives.
const MIN_PASTE_TO_ENTER: Duration = Duration::from_millis(300);

/// Where a dictation run delivers its batch (`T-19`). The default, `window`,
/// is the universal paste path and is never changed by this choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DictationMode {
    #[default]
    Window,
    Session,
}

/// The panel's choice for the next dictation run. It is read and consumed
/// when that run starts, so nothing is remembered between runs.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct DictationChoice {
    #[serde(default)]
    pub mode: DictationMode,
    /// `sessionId` from `diktor live targets`; ignored in window mode.
    #[serde(default)]
    pub target: Option<String>,
}

/// The choice fixed at run start. Session mode keeps the resolved target and
/// the registry directory for the whole run; the queue's batch boundary is
/// untouched.
#[derive(Debug)]
enum RunDelivery {
    Window,
    Session {
        target: LiveTarget,
        sessions_dir: PathBuf,
    },
}

/// Resolve a panel choice into a run's delivery. Session mode without a
/// target is refused before any microphone work; a session that closed is an
/// error naming it, never a retarget.
fn resolve_delivery(choice: &DictationChoice, sessions_dir: &Path) -> Result<RunDelivery, String> {
    match choice.mode {
        DictationMode::Window => Ok(RunDelivery::Window),
        DictationMode::Session => {
            let id = choice
                .target
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    "выберите сессию: без неё диктовка в сессию не стартует".to_string()
                })?;
            let target =
                registry::resolve_in(sessions_dir, id).map_err(|error| format!("{error:#}"))?;
            Ok(RunDelivery::Session {
                target,
                sessions_dir: sessions_dir.to_path_buf(),
            })
        }
    }
}

/// One batch of `take_paste` texts. In window mode they are inserted into the
/// terminal; in session mode they become one message at the same batch
/// boundary (the manager consumes `take_submit` without forwarding it).
#[derive(Default)]
struct SessionBatch {
    requests: Vec<PasteRequest>,
}

impl SessionBatch {
    fn accept(&mut self, request: PasteRequest) {
        self.requests.push(request);
    }

    fn is_empty(&self) -> bool {
        self.requests.is_empty()
    }

    /// The batch text that a window run would have inserted, as one string.
    fn text(&self) -> String {
        self.requests
            .iter()
            .map(|request| request.text.trim())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn take(&mut self) -> Vec<PasteRequest> {
        std::mem::take(&mut self.requests)
    }
}

/// Send one dictation batch into the chosen session over the shared inbox
/// client; no paste, no Enter. An empty batch sends nothing.
fn send_session(target: &LiveTarget, sessions_dir: &Path, text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Ok(());
    }
    delivery::send_to(target, sessions_dir, &delivery::dictation_envelope(text))
        .map_err(|error| format!("{error:#}"))
}

/// Test safety net: with `DIKTOR_ONLY_WINDOW=<Hyprland window address>` set,
/// every paste and Enter aimed at any other window is refused before the
/// helper is asked (the helper still checks focus itself).
/// Whether voice mode ignores the window with this `app_id`.
fn is_ignored_app(app_id: &str, ignore_apps: &[String]) -> bool {
    // Telegram appends an instance suffix to its id ("org.telegram.desktop._5ef0..."),
    // so an entry also covers what follows it after a dot.
    let app_id = app_id.to_ascii_lowercase();
    ignore_apps.iter().any(|app| {
        app_id
            .strip_prefix(&app.to_ascii_lowercase())
            .is_some_and(|rest| rest.is_empty() || (!app.is_empty() && rest.starts_with('.')))
    })
}

/// Whether the window delivery presses Enter for a batch aimed at `app_id`.
fn should_press_enter(send_enter: bool, app_id: &str, ignore_apps: &[String]) -> bool {
    send_enter && !is_ignored_app(app_id, ignore_apps)
}

fn only_window_allows(target: &Target) -> Result<(), String> {
    match std::env::var("DIKTOR_ONLY_WINDOW") {
        Ok(only) if only != target.id => {
            log::warn!(
                "Voice delivery to {} refused: DIKTOR_ONLY_WINDOW={only}",
                target.id
            );
            Err("target_changed".into())
        }
        _ => Ok(()),
    }
}

/// Pause before a dead helper is replaced; doubles after every failed start.
const HELPER_RESTART_MIN: Duration = Duration::from_secs(1);
const HELPER_RESTART_MAX: Duration = Duration::from_secs(60);

/// Owns persistent voice lifecycle (the Handy fork's `VoiceSessionManager`
/// without the Tauri app and overlay). Model work and desktop IPC never run
/// on the audio thread; stopping invalidates permission to paste synchronously.
pub struct VoiceSessionManager {
    audio: Arc<VoiceAudio>,
    transcription: Arc<Transcriber>,
    desktop: Mutex<Option<Arc<DesktopBridge>>>,
    session: Mutex<Option<Arc<VoiceQueue>>>,
    generation: AtomicU64,
    busy: AtomicBool,
    /// Every recognised phrase, on disk before its paste.
    journal: Arc<Journal>,
    /// The popup's phrases, reloaded whenever the journal changes them.
    rescue: Mutex<Vec<Phrase>>,
    /// Hyprland only: state goes to the Omarchy bar widget. The live manager
    /// holds the same lock, so both modes write one file.
    bar: Arc<OnceLock<Arc<BarState>>>,
    runtime: PathBuf,
    /// The glossary, applied to every final phrase.
    rewrite: Option<Rewrite>,
    /// The microphone is one physical device; live and dictation are exclusive.
    mode: Arc<ModeGuard>,
    /// The panel's choice for the next dictation run, not yet consumed.
    dictation: Mutex<Option<DictationChoice>>,
    /// What the bar file reports: the current or next run's delivery.
    dictation_bar: Mutex<DictationBar>,
    /// `voice_send_enter`: press Enter after a window delivery.
    send_enter: bool,
    /// `voice_ignore_apps`: no paste and no Enter while these are focused.
    ignore_apps: Vec<String>,
}

/// Window-delivery settings from the config.
pub struct DeliveryOptions {
    pub send_enter: bool,
    pub ignore_apps: Vec<String>,
}

impl VoiceSessionManager {
    pub fn new(
        audio: Arc<VoiceAudio>,
        transcription: Arc<Transcriber>,
        journal: Arc<Journal>,
        runtime: PathBuf,
        rewrite: Option<Rewrite>,
        mode: Arc<ModeGuard>,
        options: DeliveryOptions,
    ) -> Arc<Self> {
        let manager = Arc::new(Self {
            audio,
            transcription,
            desktop: Mutex::new(None),
            session: Mutex::new(None),
            generation: AtomicU64::new(0),
            busy: AtomicBool::new(false),
            journal,
            rescue: Mutex::new(Vec::new()),
            bar: Arc::new(OnceLock::new()),
            runtime,
            rewrite,
            mode,
            dictation: Mutex::new(None),
            dictation_bar: Mutex::new(DictationBar::default()),
            send_enter: options.send_enter,
            ignore_apps: options.ignore_apps,
        });
        manager.reload_rescue();
        manager
    }

    /// The bar file lock, shared with the live manager.
    pub(crate) fn bar_handle(&self) -> Arc<OnceLock<Arc<BarState>>> {
        Arc::clone(&self.bar)
    }

    /// Starts the desktop helper (Hyprland or KDE, from XDG_CURRENT_DESKTOP).
    pub fn initialize(self: &Arc<Self>) {
        let manager = Arc::clone(self);
        std::thread::spawn(move || manager.start_desktop());
    }

    /// One helper start; `true` when the helper is ready.
    fn start_desktop(self: &Arc<Self>) -> bool {
        let weak = Arc::downgrade(self);
        match DesktopBridge::start(move |event, _target| {
            let Some(manager) = weak.upgrade() else {
                return;
            };
            match event.as_str() {
                "toggle" => {
                    let _ = manager.toggle();
                }
                "failed" => {
                    if let Some(queue) = lock(&manager.session).as_ref() {
                        queue.fault("desktop");
                    }
                    manager.replace_dead_desktop();
                }
                _ => {}
            }
        }) {
            Ok(bridge) => {
                let desktop = if bridge.bar_indicator() {
                    "Hyprland"
                } else {
                    "KDE"
                };
                if bridge.bar_indicator() {
                    let _ = self.bar.set(Arc::new(BarState::new(self.runtime.clone())));
                    // Also shows text an earlier run could not insert.
                    self.refresh_bar(None);
                }
                *lock(&self.desktop) = Some(bridge);
                log::info!("Persistent voice keyboard ready ({desktop}); mode off");
                true
            }
            Err(error) => {
                log::warn!("Persistent voice keyboard unavailable: {error}");
                false
            }
        }
    }

    /// The helper died under a running daemon (its watchdog kills one that
    /// hangs, e.g. swapped out). A dead bridge refuses every toggle, so it is
    /// dropped and a new helper is started. A helper that was never ready, and
    /// the one `shutdown` took out, are not restarted.
    fn replace_dead_desktop(self: &Arc<Self>) {
        let dead = lock(&self.desktop).take();
        if dead.is_none() {
            return;
        }
        log::warn!("Persistent voice keyboard helper died; restarting it");
        let manager = Arc::clone(self);
        std::thread::spawn(move || {
            let mut pause = HELPER_RESTART_MIN;
            loop {
                std::thread::sleep(pause);
                if manager.start_desktop() {
                    return;
                }
                pause = (pause * 2).min(HELPER_RESTART_MAX);
            }
        });
    }

    pub fn snapshot(&self) -> Option<Snapshot> {
        lock(&self.session).as_ref().map(|queue| queue.snapshot())
    }

    /// The panel/CLI sets where the next dictation run delivers. A session
    /// choice without a target is refused here, visibly, and nothing is
    /// stored; the default is always `window`.
    pub fn set_dictation_delivery(&self, choice: DictationChoice) -> Result<(), String> {
        if choice.mode == DictationMode::Session
            && choice
                .target
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
        {
            return Err("выберите сессию: без неё диктовка в сессию не стартует".into());
        }
        let dictation = match choice.mode {
            DictationMode::Window => DictationBar::window(),
            DictationMode::Session => {
                let id = choice.target.as_deref().unwrap_or_default().trim();
                let name = registry::resolve_in(&registry::sessions_dir(), id)
                    .map(|target| target.name)
                    .unwrap_or_else(|_| id.to_string());
                DictationBar::session(id, &name)
            }
        };
        *lock(&self.dictation_bar) = dictation;
        *lock(&self.dictation) = Some(choice);
        self.refresh_bar(self.snapshot().as_ref());
        Ok(())
    }

    /// Start or stop dictation. A live run owns the microphone, so a start is
    /// refused with a visible reason and the live run keeps going.
    pub fn toggle(self: &Arc<Self>) -> Result<(), String> {
        // Toggling either way closes the rescue popup; the text stays waiting.
        self.dismiss_rescue();
        if self.busy.load(Ordering::Acquire) {
            self.stop();
            return Ok(());
        }
        if let Err(reason) = self.mode.acquire(Mode::Dictation) {
            log::warn!("Voice toggle refused: {reason}");
            return Err(reason);
        }
        if self
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            self.mode.release(Mode::Dictation);
            return Ok(());
        }
        // Read the choice once, here: the run never changes it. A refused
        // start keeps it for the owner's next attempt.
        let choice = lock(&self.dictation).take().unwrap_or_default();
        let delivery = match resolve_delivery(&choice, &registry::sessions_dir()) {
            Ok(delivery) => delivery,
            Err(reason) => {
                *lock(&self.dictation) = Some(choice);
                self.busy.store(false, Ordering::Release);
                self.mode.release(Mode::Dictation);
                log::warn!("Voice toggle refused: {reason}");
                return Err(reason);
            }
        };
        // The bar file reports the delivery this run actually uses.
        *lock(&self.dictation_bar) = match &delivery {
            RunDelivery::Window => DictationBar::window(),
            RunDelivery::Session { target, .. } => {
                DictationBar::session(&target.session_id, &target.name)
            }
        };
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let queue = Arc::new(VoiceQueue::with_rewrite(generation, self.rewrite.clone()));
        *lock(&self.session) = Some(Arc::clone(&queue));
        let manager = Arc::clone(self);
        std::thread::spawn(move || manager.run(queue, delivery));
        Ok(())
    }

    fn run(self: Arc<Self>, queue: Arc<VoiceQueue>, delivery: RunDelivery) {
        let generation = queue.snapshot().generation;
        let bridge = lock(&self.desktop).clone();
        let mut captured = false;
        let startup = (|| -> Result<(), String> {
            if self.audio.is_recording() || self.transcription.voice_worker_busy() {
                return Err("busy".into());
            }
            let bridge = bridge.as_ref().ok_or("desktop")?;
            self.publish(&queue);
            bridge.enable(generation)?;
            if !queue.active() {
                return Ok(());
            }
            self.publish(&queue);
            let ready = self
                .transcription
                .start_voice_session(Arc::clone(&queue))
                .map_err(|error| {
                    log::error!("Voice start: {error:#}");
                    voice_error_code(&error).to_string()
                })?;
            if !queue.active() {
                return Ok(());
            }
            let capture_ready = self.audio.start_voice_recording().map_err(|error| {
                log::error!("Voice microphone: {error}");
                "microphone".to_string()
            })?;
            captured = true;
            queue.armed();
            if !capture_ready.wait_timeout(Duration::from_secs(5)) {
                return Err("microphone".into());
            }
            // Capture buffers during model loading, after helper enable ACK.
            let began = Instant::now();
            while queue.active() {
                match ready.recv_timeout(Duration::from_millis(50)) {
                    Ok(Ok(())) => {
                        queue.ready();
                        return Ok(());
                    }
                    Ok(Err(error)) => return Err(error),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        return Err("model".into())
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                }
                self.commit_silence(&queue);
                self.publish(&queue);
                if began.elapsed() > Duration::from_secs(60) {
                    return Err("timeout".into());
                }
            }
            Ok(())
        })();
        if let Err(error) = startup {
            queue.fault(&error);
        }
        let mut previous_revision = u64::MAX;
        let mut committing_since: Option<(u64, Instant)> = None;
        let mut last_paste = Instant::now();
        // Journaled phrases of this session still waiting for an outcome.
        let mut in_flight = Vec::new();
        // Session mode: `take_paste` texts of the current batch. The batch
        // boundary (`take_submit`) closes one message; nothing is inserted.
        let mut session_batch = SessionBatch::default();
        while queue.active() {
            self.commit_silence(&queue);
            self.journal_finals(&queue, &mut in_flight);
            let snapshot = queue.snapshot();
            if snapshot.revision != previous_revision {
                self.publish(&queue);
                previous_revision = snapshot.revision;
            }
            if snapshot.status == Status::Committing {
                if committing_since.is_none_or(|(phrase, _)| phrase != snapshot.phrase) {
                    committing_since = Some((snapshot.phrase, Instant::now()));
                }
                if committing_since.is_some_and(|(_, began)| began.elapsed() > COMMIT_TIMEOUT) {
                    log::warn!(
                        "Voice phrase {} not delivered within {COMMIT_TIMEOUT:?}",
                        snapshot.phrase
                    );
                    queue.fault("timeout");
                }
            } else {
                committing_since = None;
            }
            if captured && !self.audio.voice_capture_healthy() {
                log::warn!("Voice microphone capture unhealthy");
                queue.fault("microphone");
            }
            if let Some(request) = queue.take_paste() {
                // A phrase finalised since the loop's first write is on disk
                // before its paste too.
                self.journal_finals(&queue, &mut in_flight);
                match &delivery {
                    RunDelivery::Window => {
                        if is_ignored_app(&request.target.app_id, &self.ignore_apps) {
                            log::info!(
                                "Voice phrase {} ignored: app_id={} is in voice_ignore_apps",
                                request.phrase,
                                request.target.app_id
                            );
                            self.journal_ignored(&request, &mut in_flight);
                            // Advances the queue like a paste, so no fault.
                            queue.paste_done(request.generation, request.phrase, Ok(()));
                        } else if let Some(bridge) = &bridge {
                            let began = Instant::now();
                            let result = if self.generation.load(Ordering::Acquire)
                                == request.generation
                                && queue.active()
                            {
                                only_window_allows(&request.target)
                                    .and_then(|()| bridge.paste(&request))
                            } else {
                                Err("cancelled".into())
                            };
                            log::info!(
                                "Voice paste phrase {} ({} chars) app_id={} in {:?}: {result:?}",
                                request.phrase,
                                request.text.chars().count(),
                                request.target.app_id,
                                began.elapsed()
                            );
                            log::debug!("Voice phrase {} text: {}", request.phrase, request.text);
                            if result.is_ok() {
                                last_paste = Instant::now();
                            }
                            self.journal_outcome(&request, &result, &mut in_flight);
                            queue.paste_done(request.generation, request.phrase, result);
                        }
                    }
                    RunDelivery::Session { .. } => {
                        // The text `take_paste` would insert is held for the
                        // batch; the queue still advances as if it landed, so
                        // the phrase boundary and the journal stay unchanged.
                        session_batch.accept(request.clone());
                        queue.paste_done(request.generation, request.phrase, Ok(()));
                    }
                }
            }
            if last_paste.elapsed() >= MIN_PASTE_TO_ENTER {
                match &delivery {
                    RunDelivery::Window => {
                        if let (Some(bridge), Some(request)) = (&bridge, queue.take_submit()) {
                            let result = if !should_press_enter(
                                self.send_enter,
                                &request.target.app_id,
                                &self.ignore_apps,
                            ) {
                                log::info!(
                                    "Voice Enter skipped (voice_send_enter=false or app_id={} ignored)",
                                    request.target.app_id
                                );
                                Ok(())
                            } else if self.generation.load(Ordering::Acquire) == request.generation
                                && queue.active()
                            {
                                only_window_allows(&request.target).and_then(|()| {
                                    bridge.submit(request.generation, &request.target)
                                })
                            } else {
                                Err("cancelled".into())
                            };
                            log::info!("Voice Enter app_id={}: {result:?}", request.target.app_id);
                            queue.submit_done(request.generation, result);
                        }
                    }
                    RunDelivery::Session {
                        target,
                        sessions_dir,
                    } => {
                        if let Some(request) = queue.take_submit() {
                            let text = session_batch.text();
                            let result = send_session(target, sessions_dir, &text);
                            match &result {
                                Ok(()) => log::info!(
                                    "Voice batch to session {} ({} chars): sent",
                                    target.session_id,
                                    text.chars().count()
                                ),
                                Err(error) => log::warn!(
                                    "Voice batch to session {} not sent: {error}",
                                    target.session_id
                                ),
                            }
                            for pasted in session_batch.take() {
                                self.journal_outcome(&pasted, &result, &mut in_flight);
                            }
                            // No paste, no Enter: the boundary only closes
                            // the message.
                            queue.submit_done(request.generation, Ok(()));
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        // The owner's stop ends the batch too: send what was finalized but
        // had not reached a boundary yet, so no dictated text dies in memory.
        if let RunDelivery::Session {
            target,
            sessions_dir,
        } = &delivery
        {
            if !session_batch.is_empty() {
                let text = session_batch.text();
                let result = send_session(target, sessions_dir, &text);
                if let Err(error) = &result {
                    log::warn!(
                        "Voice final batch to session {} not sent: {error}",
                        target.session_id
                    );
                }
                for pasted in session_batch.take() {
                    self.journal_outcome(&pasted, &result, &mut in_flight);
                }
            }
        }
        // On errors preserve draft text. Both normal off and faults release keys.
        if let Some(bridge) = &bridge {
            bridge.disable();
        }
        self.journal_leftovers(&queue, &mut in_flight);
        if captured {
            self.audio.cancel_recording();
        }
        self.publish(&queue);
        // No new generation may start until the previous lease is actually free.
        while self.transcription.voice_worker_busy() {
            std::thread::sleep(Duration::from_millis(30));
        }
        queue.stopped();
        // The choice is per run: after it ends the bar reports the default.
        *lock(&self.dictation_bar) = DictationBar::window();
        self.publish(&queue);
        self.busy.store(false, Ordering::Release);
        // The microphone is free again only after the lease is actually gone.
        self.mode.release(Mode::Dictation);
    }

    fn publish(&self, queue: &VoiceQueue) {
        let snapshot = queue.snapshot();
        log::debug!(
            "Voice state {:?} phrase {} speech {}",
            snapshot.status,
            snapshot.phrase,
            snapshot.speech_active
        );
        self.refresh_bar(Some(&snapshot));
    }

    /// Every final phrase not yet on disk is written (fsync) now, before
    /// the loop can take its paste.
    fn journal_finals(&self, queue: &VoiceQueue, in_flight: &mut Vec<u64>) {
        for final_text in queue.take_unjournaled() {
            let phrase = final_text.phrase;
            match self.journal.phrase(
                final_text.generation,
                phrase,
                &final_text.text,
                final_text.raw.as_deref(),
                final_text.target.as_ref(),
            ) {
                Ok(()) => in_flight.push(phrase),
                Err(error) => log::error!("Voice phrase {phrase} not journaled: {error}"),
            }
        }
    }

    /// An ignored phrase: settled as `ignored_app`, never offered by the popup.
    fn journal_ignored(&self, request: &PasteRequest, in_flight: &mut Vec<u64>) {
        let before = in_flight.len();
        in_flight.retain(|phrase| *phrase != request.phrase);
        if in_flight.len() == before {
            return;
        }
        if let Err(error) =
            self.journal
                .ignored(request.generation, request.phrase, &request.target)
        {
            log::error!(
                "Voice phrase {} outcome not journaled: {error}",
                request.phrase
            );
        }
    }

    fn journal_outcome(
        &self,
        request: &PasteRequest,
        result: &Result<(), String>,
        in_flight: &mut Vec<u64>,
    ) {
        let before = in_flight.len();
        in_flight.retain(|phrase| *phrase != request.phrase);
        if in_flight.len() == before {
            return;
        }
        let (generation, phrase) = (request.generation, request.phrase);
        let written = match result {
            Ok(()) => self.journal.delivered(generation, phrase, &request.target),
            Err(reason) => self
                .journal
                .failed(generation, phrase, reason, Some(&request.target)),
        };
        if let Err(error) = written {
            log::error!("Voice phrase {phrase} outcome not journaled: {error}");
        }
        if result.is_err() {
            self.reload_rescue();
        }
    }

    /// When a session ends nothing dictated may live only in memory: finals
    /// that never reached a paste, speech still being decoded, and phrases
    /// whose paste never reported back are kept as failed.
    fn journal_leftovers(&self, queue: &VoiceQueue, in_flight: &mut Vec<u64>) {
        self.journal_finals(queue, in_flight);
        let snapshot = queue.snapshot();
        let unfinished = queue.unfinished_text();
        if !unfinished.is_empty() {
            // The rescue copy gets the glossary too; the raw text stays beside it.
            let text = queue.rewrite(&unfinished);
            let raw = (text != unfinished).then_some(unfinished.as_str());
            // Phrase numbers start at 1, so 0 cannot collide.
            match self
                .journal
                .phrase(snapshot.generation, 0, &text, raw, None)
            {
                Ok(()) => in_flight.push(0),
                Err(error) => log::error!("Voice unfinished text not journaled: {error}"),
            }
        }
        let reason = snapshot.error.unwrap_or_else(|| "cancelled".to_string());
        for phrase in in_flight.drain(..) {
            log::warn!("Voice phrase {phrase} kept undelivered: {reason}");
            if let Err(error) = self
                .journal
                .failed(snapshot.generation, phrase, &reason, None)
            {
                log::error!("Voice phrase {phrase} outcome not journaled: {error}");
            }
        }
        self.reload_rescue();
    }

    /// Re-reads the popup's phrases (after a failure, copy or dismiss).
    pub fn reload_rescue(&self) {
        match self.journal.rescue() {
            Ok(rescue) => *lock(&self.rescue) = rescue,
            Err(error) => log::error!("Voice journal not readable: {error}"),
        }
    }

    /// Hyprland: the bar icon follows the session, the popup the journal.
    pub fn refresh_bar(&self, snapshot: Option<&Snapshot>) {
        if let Some(bar) = self.bar.get() {
            bar.show(
                snapshot,
                &lock(&self.rescue),
                &self.transcription.language(),
                lock(&self.dictation_bar).clone(),
            );
        }
    }

    /// Closes the rescue popup; its phrases stay waiting for `diktor copy`.
    fn dismiss_rescue(&self) {
        let ids: Vec<i64> = lock(&self.rescue).iter().map(|p| p.id).collect();
        if ids.is_empty() {
            return;
        }
        if let Err(error) = self.journal.dismissed(&ids) {
            log::error!("Voice rescue not dismissed: {error}");
        }
        self.reload_rescue();
        self.refresh_bar(self.snapshot().as_ref());
    }

    fn commit_silence(self: &Arc<Self>, queue: &Arc<VoiceQueue>) {
        let Some(phrase) = queue.reserve_silence_boundary() else {
            return;
        };
        // Marker first: its FIFO position is the moment silence was measured,
        // so speech during the slow focus query starts the next phrase instead
        // of cancelling this one.
        let marker = BoundaryMarker::new(Arc::clone(queue));
        if let Err(error) = self.audio.voice_boundary(Box::new(move || marker.commit())) {
            log::warn!("Voice boundary marker for phrase {phrase} not queued: {error}");
            queue.fault("microphone");
            return;
        }
        let bridge = lock(&self.desktop).clone();
        let queue = Arc::clone(queue);
        std::thread::spawn(move || {
            let began = Instant::now();
            match bridge
                .ok_or_else(|| "desktop".to_string())
                .and_then(|b| b.target())
            {
                Ok(target) => {
                    log::info!(
                        "Voice phrase {phrase} focus query took {:?}",
                        began.elapsed()
                    );
                    queue.set_target(phrase, target);
                }
                Err(error) => {
                    log::warn!(
                        "Voice phrase {phrase} focus query failed after {:?}: {error}",
                        began.elapsed()
                    );
                    queue.fault("target_unavailable");
                }
            }
        });
    }

    /// Voice off: unpasted text survives as a copyable draft. No-op when off.
    pub fn stop(&self) {
        self.stop_session(true);
    }

    fn stop_session(&self, keep_draft: bool) {
        let queue = lock(&self.session).clone();
        if let Some(queue) = queue {
            if queue.snapshot().status == Status::Stopping {
                return;
            }
            self.generation.fetch_add(1, Ordering::AcqRel);
            if !(keep_draft && queue.cancel_keeping_draft()) {
                self.transcription.end_voice_session(&queue);
            }
            if let Some(bridge) = lock(&self.desktop).as_ref() {
                if bridge.set_generation(0).is_err() {
                    bridge.kill();
                }
            }
            if !self.busy.load(Ordering::Acquire) {
                queue.stopped();
            }
            self.publish(&queue);
        }
    }

    /// Daemon exit: ends the session and stops the helper, which restores
    /// Hyprland's follow_mouse.
    pub fn shutdown(&self) {
        self.stop_session(false);
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.busy.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(30));
        }
        // Taken out first: the helper's exit must not look like a crash.
        let bridge = lock(&self.desktop).take();
        if let Some(bridge) = bridge {
            bridge.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignored_app_matches_exactly_ignoring_case() {
        let apps = vec!["org.telegram.desktop".to_string(), "TelegramDesktop".into()];
        assert!(is_ignored_app("org.telegram.desktop", &apps));
        assert!(is_ignored_app("telegramdesktop", &apps));
        assert!(is_ignored_app(
            "org.telegram.desktop._5ef0a0ce6dba469e3dac5840028bcd6c",
            &apps
        ));
        assert!(!is_ignored_app("org.telegram.desktopx", &apps));
        assert!(!is_ignored_app("org.telegram", &apps));
        assert!(!is_ignored_app("kitty", &apps));
        assert!(!is_ignored_app("org.telegram.desktop", &[]));
    }

    #[test]
    fn enter_needs_the_setting_and_a_window_not_ignored() {
        let apps = vec!["org.telegram.desktop".to_string()];
        assert!(should_press_enter(true, "kitty", &apps));
        assert!(!should_press_enter(false, "kitty", &apps));
        assert!(!should_press_enter(true, "org.telegram.desktop", &apps));
    }

    /// A manager whose model and microphone are never opened: the mode guard
    /// refuses before any device work. Each test gets its own journal
    /// directory: tests run in parallel and SQLite cannot share one file.
    fn quiet_manager(mode: Arc<ModeGuard>, name: &str) -> Arc<VoiceSessionManager> {
        let directory =
            std::env::temp_dir().join(format!("diktor-voice-mode-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let route = Arc::new(crate::engine::VoiceRoute::default());
        let audio = Arc::new(VoiceAudio::new(
            None,
            None,
            PathBuf::from("/nonexistent/silero_vad.onnx"),
            Arc::clone(&route),
        ));
        let transcription = Transcriber::new(
            PathBuf::from("/nonexistent/model.gguf"),
            transcribe_cpp::Backend::Cpu,
            "auto".into(),
            route,
        );
        let journal = Arc::new(Journal::open(&directory, 30, 1_000).unwrap());
        VoiceSessionManager::new(
            audio,
            transcription,
            journal,
            directory,
            None,
            mode,
            DeliveryOptions {
                send_enter: true,
                ignore_apps: Vec::new(),
            },
        )
    }

    #[test]
    fn dictation_is_refused_while_live_owns_the_microphone() {
        let mode = Arc::new(ModeGuard::default());
        mode.acquire(Mode::Live).unwrap();
        let manager = quiet_manager(Arc::clone(&mode), "live-owns-mic");
        assert_eq!(
            manager.toggle().unwrap_err(),
            "идёт live: остановите его перед диктовкой"
        );
        // Refused before any microphone work: no run, no second consumer.
        assert!(!manager.busy.load(Ordering::Acquire));
        assert!(lock(&manager.session).is_none());
        assert_eq!(mode.owner(), Some(Mode::Live));
    }

    #[test]
    fn window_is_the_default_and_session_without_a_target_is_refused() {
        assert_eq!(DictationChoice::default().mode, DictationMode::Window);
        let manager = quiet_manager(Arc::new(ModeGuard::default()), "window-default");
        let error = manager
            .set_dictation_delivery(DictationChoice {
                mode: DictationMode::Session,
                target: None,
            })
            .unwrap_err();
        assert!(error.contains("выберите сессию"), "{error}");
        // Nothing was stored, so the next run stays on the default.
        assert!(lock(&manager.dictation).is_none());
        // The run-start check refuses too, before any microphone work.
        assert!(resolve_delivery(
            &DictationChoice {
                mode: DictationMode::Session,
                target: Some("  ".into()),
            },
            Path::new("/nonexistent/sessions"),
        )
        .is_err());
    }

    #[test]
    fn a_session_choice_resolves_by_id_and_never_to_another_session() {
        let directory =
            std::env::temp_dir().join(format!("diktor-dictation-registry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let pid = std::process::id();
        std::fs::write(
            directory.join(format!("{pid}.json")),
            format!(
                r#"{{"pid":{pid},"sessionId":"chosen","cwd":"/w",
                "messagingSocketPath":"/run/user/1000/chosen.sock"}}"#
            ),
        )
        .unwrap();
        let delivery = resolve_delivery(
            &DictationChoice {
                mode: DictationMode::Session,
                target: Some("chosen".into()),
            },
            &directory,
        )
        .unwrap();
        match delivery {
            RunDelivery::Session { target, .. } => {
                assert_eq!(target.session_id, "chosen");
                assert_eq!(target.pid, pid);
            }
            RunDelivery::Window => panic!("session mode resolved to the window path"),
        }
        let error = resolve_delivery(
            &DictationChoice {
                mode: DictationMode::Session,
                target: Some("closed".into()),
            },
            &directory,
        )
        .unwrap_err();
        assert!(error.contains("closed"), "{error}");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn one_session_batch_becomes_one_message_text() {
        let target = Target {
            id: "A".into(),
            app_id: "app".into(),
            pid: 1,
            output: String::new(),
            output_x: 0,
            output_y: 0,
        };
        let request = |phrase, text: &str| PasteRequest {
            generation: 7,
            phrase,
            target: target.clone(),
            text: text.into(),
        };
        let mut batch = SessionBatch::default();
        assert!(batch.is_empty());
        batch.accept(request(1, "привет"));
        // `take_paste` prefixes later phrases of one batch with a space.
        batch.accept(request(2, " как дела"));
        batch.accept(request(3, "  "));
        assert_eq!(batch.text(), "привет как дела");
        let requests = batch.take();
        assert_eq!(requests.len(), 3);
        assert!(batch.is_empty());
    }

    #[test]
    fn the_panel_payload_deserializes_to_a_per_run_choice() {
        let session: DictationChoice =
            serde_json::from_str(r#"{"mode":"session","target":"abc123"}"#).unwrap();
        assert_eq!(session.mode, DictationMode::Session);
        assert_eq!(session.target.as_deref(), Some("abc123"));
        let window: DictationChoice =
            serde_json::from_str(r#"{"mode":"window","target":null}"#).unwrap();
        assert_eq!(window.mode, DictationMode::Window);
        // An empty object is the documented default.
        let default: DictationChoice = serde_json::from_str("{}").unwrap();
        assert_eq!(default.mode, DictationMode::Window);
        assert!(default.target.is_none());
    }
}

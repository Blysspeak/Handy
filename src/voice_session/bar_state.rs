//! Voice state for the Omarchy bar widget (contrib/omarchy/diktor.qml). The
//! widget watches one small JSON file, replaced atomically and only when what
//! the bar shows changes:
//!
//! `{state, tooltip, language, rescue, icon, live, dictation}`
//!
//! `state` is only the live voice state (off / listening / speech / sending /
//! error). `rescue` is text no window received: the widget shows it in a popup
//! with Copy (`diktor copy`) and Close (`diktor dismiss`). `icon` applies the
//! bar icon precedence: error, then live, then speech, then listening, then
//! off. `live` and `dictation` carry the live run and the dictation delivery
//! choice for the bar (`../specs/live-mode.md`, use case 6).
use super::state::{lock, Snapshot, Status};
use crate::journal::{joined, Phrase};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Mutex;

/// Tooltip for a voice status.
fn status_text(key: &str) -> &'static str {
    match key {
        "loading" => "Подключаю…",
        "listening" => "Слушаю",
        "speech" => "Слышу речь…",
        "committing" => "Отправляю…",
        "stopping" => "Останавливаю…",
        _ => "",
    }
}

/// Why a phrase or the session stopped; unknown codes read as "model".
pub fn reason_text(code: &str) -> &'static str {
    match code {
        "target_changed" => "Вернитесь в выбранное окно или скопируйте черновик.",
        "target_unavailable" => "Выбранное окно недоступно. Можно скопировать черновик.",
        "unsupported_desktop" => "Для голосового режима нужен Hyprland или KDE Wayland.",
        "backlog" => "Распознавание не успевает. Режим остановлен; проверьте черновик.",
        "out_of_memory" => "Недостаточно памяти для распознавания. Попробуйте модель поменьше.",
        "unsupported_model" => {
            "Модель не поддерживает распознавание в реальном времени. Проверьте модель и язык."
        }
        "microphone" => "Микрофон отключился. Проверьте подключение и включите режим снова.",
        "timeout" => {
            "Распознавание заняло слишком много времени. Режим остановлен; проверьте черновик."
        }
        "desktop" => {
            "Не удалось вставить текст. Вернитесь в выбранное окно или скопируйте черновик."
        }
        "busy" => "Предыдущая запись ещё завершается. Попробуйте чуть позже.",
        "cancelled" => "Вставка отменена. Можно скопировать черновик.",
        "delivery_uncertain" => {
            "Текст мог быть вставлен или отправлен. Проверьте окно; черновик сохранён."
        }
        "interrupted" => "Диктор остановился до вставки текста. Текст сохранён.",
        _ => "Распознавание прервалось. Выключите режим и попробуйте снова.",
    }
}

/// A bound Claude session as the bar shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BarTarget {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub name: String,
}

/// One live track. `speaking` follows the track's in-flight segment; `last` is
/// the last finalized segment text, never the changing partial.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LiveTrack {
    pub channel: &'static str,
    pub speaking: bool,
    pub last: String,
}

/// The live section; `None` in the file whenever live is off.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LiveBar {
    pub active: bool,
    pub target: Option<BarTarget>,
    /// At most one entry per channel.
    pub tracks: Vec<LiveTrack>,
    /// "idle" | "pending" | "failed".
    pub delivery: &'static str,
    pub error: Option<String>,
}

/// Where dictation delivers: the focused window (default) or one session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DictationBar {
    /// "window" | "session".
    pub delivery: &'static str,
    pub target: Option<BarTarget>,
}

impl Default for DictationBar {
    fn default() -> Self {
        Self {
            delivery: "window",
            target: None,
        }
    }
}

impl DictationBar {
    pub fn window() -> Self {
        Self::default()
    }

    pub fn session(session_id: &str, name: &str) -> Self {
        Self {
            delivery: "session",
            target: Some(BarTarget {
                session_id: session_id.to_string(),
                name: name.to_string(),
            }),
        }
    }
}

/// What the bar icon shows. The precedence is the spec's: error, then live,
/// then speech, then listening, then off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum IconMode {
    Error,
    Live,
    Speech,
    Listening,
    Off,
}

pub fn icon_mode(state: &str, live: Option<&LiveBar>) -> IconMode {
    if state == "error" || live.is_some_and(|live| live.error.is_some()) {
        IconMode::Error
    } else if live.is_some_and(|live| live.active) {
        IconMode::Live
    } else if state == "speech" {
        IconMode::Speech
    } else if state == "listening" || state == "sending" {
        IconMode::Listening
    } else {
        IconMode::Off
    }
}

/// What the bar shows. Comparing this, not the snapshot, skips countdown and
/// level-only ticks and keeps the file untouched when nothing visible moved.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Shown {
    state: &'static str,
    tooltip: &'static str,
    language: String,
    rescue: Vec<Phrase>,
    live: Option<LiveBar>,
    dictation: DictationBar,
}

fn shown(
    snapshot: Option<&Snapshot>,
    rescue: &[Phrase],
    language: &str,
    live: Option<LiveBar>,
    dictation: DictationBar,
) -> Shown {
    let (state, tooltip) = match snapshot.map(|s| (s.status, s.speech_active, s.error.as_deref())) {
        None | Some((Status::Off, ..)) => ("off", ""),
        Some((Status::Stopping, ..)) => ("off", status_text("stopping")),
        Some((Status::Loading, ..)) => ("listening", status_text("loading")),
        Some((Status::Listening, true, _)) => ("speech", status_text("speech")),
        Some((Status::Listening, false, _)) => ("listening", status_text("listening")),
        Some((Status::Committing, ..)) => ("sending", status_text("committing")),
        // A refused paste keeps listening; its text is in the popup.
        Some((Status::Draft, ..)) => ("listening", status_text("listening")),
        Some((Status::Error, _, error)) => ("error", reason_text(error.unwrap_or("model"))),
    };
    Shown {
        state,
        tooltip,
        language: language.to_string(),
        rescue: rescue.to_vec(),
        live,
        dictation,
    }
}

#[derive(Serialize)]
struct RescueFile {
    /// Newest phrase id: a new failure reopens a popup the bar had hidden.
    id: String,
    count: usize,
    title: String,
    reason: &'static str,
    /// Every phrase the popup rescues, oldest first; Copy copies these.
    text: String,
    copy: &'static str,
    close: &'static str,
}

#[derive(Serialize)]
struct BarFile<'a> {
    state: &'a str,
    tooltip: &'a str,
    /// Recognition language: "auto", "ru", "en", ...
    language: &'a str,
    rescue: Option<RescueFile>,
    icon: IconMode,
    live: Option<&'a LiveBar>,
    dictation: &'a DictationBar,
}

fn render(shown: &Shown) -> BarFile<'_> {
    let rescue = shown.rescue.last().map(|newest| RescueFile {
        id: newest.id.to_string(),
        count: shown.rescue.len(),
        title: format!("Не вставлено: {}", shown.rescue.len()),
        reason: reason_text(&newest.reason),
        text: joined(&shown.rescue),
        copy: "Скопировать",
        close: "Закрыть",
    });
    BarFile {
        state: shown.state,
        tooltip: shown.tooltip,
        language: &shown.language,
        rescue,
        icon: icon_mode(shown.state, shown.live.as_ref()),
        live: shown.live.as_ref(),
        dictation: &shown.dictation,
    }
}

pub struct BarState {
    path: PathBuf,
    live: Mutex<Option<LiveBar>>,
    last: Mutex<Option<Shown>>,
}

impl BarState {
    /// `<runtime dir>/voice-state.json`, the file the widget watches.
    pub fn new(runtime: PathBuf) -> Self {
        Self {
            path: runtime.join("voice-state.json"),
            live: Mutex::new(None),
            last: Mutex::new(None),
        }
    }

    /// `snapshot` None is "voice mode off"; written at startup so a crash
    /// cannot leave a stale "listening" behind.
    pub fn show(
        &self,
        snapshot: Option<&Snapshot>,
        rescue: &[Phrase],
        language: &str,
        dictation: DictationBar,
    ) {
        let live = lock(&self.live).clone();
        self.commit(shown(snapshot, rescue, language, live, dictation));
    }

    /// The live section changed. A different `speaking` or `last` rewrites the
    /// file; the same one (a level-only tick) does not.
    pub fn set_live(&self, live: Option<LiveBar>) {
        {
            let mut held = lock(&self.live);
            if *held == live {
                return;
            }
            *held = live;
        }
        let Some(mut last) = lock(&self.last).clone() else {
            return;
        };
        last.live = lock(&self.live).clone();
        self.commit(last);
    }

    fn commit(&self, shown: Shown) {
        let mut last = lock(&self.last);
        if last.as_ref() == Some(&shown) {
            return;
        }
        match self.write(&render(&shown)) {
            Ok(()) => *last = Some(shown),
            Err(error) => log::warn!("Voice bar state not written: {error}"),
        }
    }

    fn write(&self, file: &BarFile) -> std::io::Result<()> {
        let directory = self.path.parent().ok_or(std::io::ErrorKind::NotFound)?;
        std::fs::create_dir_all(directory)?;
        use std::os::unix::fs::PermissionsExt;
        // The popup quotes dictated text: owner-only.
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))?;
        let temporary = self.path.with_extension("json.tmp");
        std::fs::write(&temporary, serde_json::to_vec(file)?)?;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(temporary, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn snapshot(status: Status, speech: bool, error: Option<&str>) -> Snapshot {
        Snapshot {
            generation: 1,
            phrase: 1,
            revision: 1,
            status,
            committed: String::new(),
            tentative: String::new(),
            draft: String::new(),
            error: error.map(str::to_owned),
            speech_active: speech,
            silence_remaining_ms: None,
            send_remaining_ms: None,
        }
    }

    fn phrase(id: i64, text: &str, reason: &str) -> Phrase {
        Phrase {
            id,
            created_at: id,
            text: text.into(),
            reason: reason.into(),
        }
    }

    fn live() -> LiveBar {
        LiveBar {
            active: true,
            target: Some(BarTarget {
                session_id: "session-1".into(),
                name: "diktor-live".into(),
            }),
            tracks: vec![
                LiveTrack {
                    channel: "mic",
                    speaking: true,
                    last: "привет".into(),
                },
                LiveTrack {
                    channel: "system",
                    speaking: false,
                    last: "как дела".into(),
                },
            ],
            delivery: "pending",
            error: None,
        }
    }

    #[test]
    fn icon_is_only_the_live_state_even_with_text_to_rescue() {
        let rescue = [phrase(1, "текст", "target_changed")];
        let state = |status, speech| {
            shown(
                Some(&snapshot(status, speech, None)),
                &rescue,
                "auto",
                None,
                DictationBar::default(),
            )
            .state
        };
        assert_eq!(
            shown(None, &rescue, "auto", None, DictationBar::default()).state,
            "off"
        );
        assert_eq!(state(Status::Off, false), "off");
        assert_eq!(state(Status::Stopping, false), "off");
        assert_eq!(state(Status::Loading, false), "listening");
        assert_eq!(state(Status::Listening, false), "listening");
        assert_eq!(state(Status::Listening, true), "speech");
        assert_eq!(state(Status::Committing, false), "sending");
        assert_eq!(state(Status::Draft, false), "listening");
        assert_eq!(state(Status::Error, false), "error");
    }

    #[test]
    fn rescue_popup_carries_every_phrase_and_the_newest_reason() {
        let shown = shown(
            None,
            &[
                phrase(3, "первая ", "target_changed"),
                phrase(5, "вторая", "interrupted"),
            ],
            "en",
            None,
            DictationBar::default(),
        );
        let json: Value = serde_json::to_value(render(&shown)).unwrap();
        assert_eq!(json["state"], "off");
        assert_eq!(json["language"], "en");
        assert_eq!(json["rescue"]["id"], "5");
        assert_eq!(json["rescue"]["count"], 2);
        assert_eq!(json["rescue"]["title"], "Не вставлено: 2");
        assert_eq!(json["rescue"]["text"], "первая вторая");
        assert_eq!(json["rescue"]["reason"], reason_text("interrupted"));
        assert_eq!(json["rescue"]["copy"], "Скопировать");
        assert_eq!(json["rescue"]["close"], "Закрыть");
        let none: Value = serde_json::to_value(render(&super::shown(
            None,
            &[],
            "auto",
            None,
            DictationBar::default(),
        )))
        .unwrap();
        assert!(none["rescue"].is_null());
        let error = super::shown(
            Some(&snapshot(Status::Error, false, Some("weird"))),
            &[],
            "auto",
            None,
            DictationBar::default(),
        );
        assert_eq!(error.tooltip, reason_text("model"));
    }

    #[test]
    fn live_fields_serialize_without_disturbing_the_dictation_state() {
        let rescue = [phrase(1, "текст", "target_changed")];
        let shown = shown(
            Some(&snapshot(Status::Listening, false, None)),
            &rescue,
            "ru",
            Some(live()),
            DictationBar::default(),
        );
        let json: Value = serde_json::to_value(render(&shown)).unwrap();
        // The dictation state and its rescue are exactly as before.
        assert_eq!(json["state"], "listening");
        assert_eq!(json["rescue"]["text"], "текст");
        assert_eq!(json["live"]["active"], true);
        assert_eq!(json["live"]["target"]["sessionId"], "session-1");
        assert_eq!(json["live"]["target"]["name"], "diktor-live");
        assert_eq!(json["live"]["delivery"], "pending");
        assert!(json["live"]["error"].is_null());
        let tracks = json["live"]["tracks"].as_array().unwrap();
        assert_eq!(tracks.len(), 2, "at most one entry per channel");
        assert_eq!(tracks[0]["channel"], "mic");
        assert_eq!(tracks[0]["speaking"], true);
        assert_eq!(tracks[0]["last"], "привет");
        assert_eq!(tracks[1]["channel"], "system");
        assert_eq!(json["dictation"]["delivery"], "window");
        assert!(json["dictation"]["target"].is_null());
    }

    #[test]
    fn the_icon_follows_the_mode_precedence() {
        let active = |error: Option<&str>| LiveBar {
            error: error.map(str::to_owned),
            ..live()
        };
        assert_eq!(
            icon_mode("error", Some(&active(None))),
            IconMode::Error,
            "dictation error wins over live"
        );
        assert_eq!(
            icon_mode("off", Some(&active(Some("сессия закрыта")))),
            IconMode::Error,
            "a live error wins over live"
        );
        assert_eq!(icon_mode("speech", Some(&active(None))), IconMode::Live);
        assert_eq!(icon_mode("speech", None), IconMode::Speech);
        assert_eq!(icon_mode("listening", None), IconMode::Listening);
        assert_eq!(icon_mode("sending", None), IconMode::Listening);
        assert_eq!(icon_mode("off", None), IconMode::Off);
    }

    #[test]
    fn writes_only_real_changes_and_owner_only() {
        let directory = std::env::temp_dir().join(format!("diktor-bar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let bar = BarState::new(directory.clone());
        bar.set_live(Some(live()));
        let mut listening = snapshot(Status::Listening, false, None);
        bar.show(Some(&listening), &[], "ru", DictationBar::default());
        let first = std::fs::metadata(&bar.path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        // A level-only tick (revision and countdown) renders the same file.
        listening.revision += 1;
        listening.silence_remaining_ms = Some(500);
        bar.show(Some(&listening), &[], "ru", DictationBar::default());
        bar.set_live(Some(live()));
        assert_eq!(
            std::fs::metadata(&bar.path).unwrap().modified().unwrap(),
            first
        );
        // A `speaking` change counts and is written.
        let mut speaking = live();
        speaking.tracks[0].speaking = false;
        bar.set_live(Some(speaking));
        assert_ne!(
            std::fs::metadata(&bar.path).unwrap().modified().unwrap(),
            first
        );
        bar.show(
            None,
            &[phrase(1, "текст", "cancelled")],
            "ru",
            DictationBar::window(),
        );
        let written: Value = serde_json::from_slice(&std::fs::read(&bar.path).unwrap()).unwrap();
        assert_eq!(written["state"], "off");
        assert_eq!(written["rescue"]["text"], "текст");
        assert_eq!(written["live"]["active"], true);
        assert_eq!(written["icon"], "live");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&bar.path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

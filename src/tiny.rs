//! tinyasr (github.com/dkaraush/tinyasr, GPL-3.0): the on-device recogniser of
//! the Telegram apps, a 38 MB `.tzf` model on the CPU. Its Silero VAD file sits
//! next to the model as `tinyasr-silero_vad.onnx`.
use crate::engine::{voice_language, VoiceEngine, VoicePhraseStream};
use crate::voice_session::state::lock;
use anyhow::{Context, Result};
use std::path::Path;
use std::sync::Mutex;
use tinyasr::{Event, Files, Models, Options, Session, Word};

const VAD_FILE: &str = "tinyasr-silero_vad.onnx";
/// Results do not depend on the number of threads, only the delay does.
const THREADS: usize = 4;

pub fn is_tinyasr(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "tzf")
}

pub struct TinyModel(Models);

impl TinyModel {
    pub fn load(path: &Path) -> Result<Self> {
        let vad_path = path.with_file_name(VAD_FILE);
        let asr = std::fs::read(path).with_context(|| path.display().to_string())?;
        let vad = std::fs::read(&vad_path).with_context(|| vad_path.display().to_string())?;
        let mut models = Models::load(Files {
            asr: &asr,
            vad: &vad,
        })
        .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
        models.set_threads(THREADS);
        Ok(Self(models))
    }

    pub fn languages(&self) -> Vec<String> {
        self.0.langs().into_iter().map(str::to_string).collect()
    }
}

pub struct TinyVoiceEngine<'a> {
    pub model: &'a TinyModel,
    /// Read at every phrase: `diktor lang` applies from the next phrase on.
    pub language: &'a Mutex<String>,
}

impl VoiceEngine for TinyVoiceEngine<'_> {
    fn begin(&mut self) -> Result<Box<dyn VoicePhraseStream + '_>> {
        let requested = lock(self.language).clone();
        let language = voice_language(&requested, &self.model.languages())?;
        // `auto` (None) lets the model choose among all of its languages.
        let allowed: Vec<&str> = language.as_deref().into_iter().collect();
        Ok(Box::new(TinyStream {
            session: Session::new(
                &self.model.0,
                &allowed,
                Options {
                    // The voice session finds the end of the phrase: pauses to think
                    // must not write a full stop in the middle of it.
                    hold_pauses: true,
                    ..Options::default()
                },
            ),
            committed: String::new(),
            tentative: String::new(),
        }))
    }
}

struct TinyStream<'a> {
    session: Session<'a>,
    committed: String,
    tentative: String,
}

impl TinyStream<'_> {
    fn apply(&mut self, events: Vec<Event>) {
        for event in events {
            match event {
                Event::Commit(words) => append(&mut self.committed, &words),
                Event::Partial { open, tail } => {
                    // The text after the committed part starts with its separator.
                    let mut all = self.committed.clone();
                    append(&mut all, &open);
                    append(&mut all, &tail);
                    self.tentative = all.split_off(self.committed.len());
                }
                Event::Language(_) | Event::Eou { .. } => {}
            }
        }
    }
}

impl VoicePhraseStream for TinyStream<'_> {
    fn feed(&mut self, pcm: &[f32]) -> Result<(String, String)> {
        let events = self.session.push(pcm);
        self.apply(events);
        Ok((self.committed.clone(), self.tentative.clone()))
    }

    fn finalize(&mut self) -> Result<String> {
        let events = self.session.finish();
        self.apply(events);
        Ok(drop_stop_after_number(std::mem::take(&mut self.committed)))
    }
}

/// "20." at the end of a phrase: the owner does not want a full stop there.
fn drop_stop_after_number(mut text: String) -> String {
    let number = text
        .strip_suffix('.')
        .is_some_and(|rest| rest.ends_with(|c: char| c.is_ascii_digit()));
    if number {
        text.pop();
    }
    text
}

fn append(text: &mut String, words: &[Word]) {
    for word in words {
        if !text.is_empty() && !word.join {
            text.push(' ');
        }
        text.push_str(&word.text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(text: &str, join: bool) -> Word {
        Word {
            text: text.into(),
            start: 0.0,
            end: 0.0,
            join,
        }
    }

    #[test]
    fn words_are_spaced_unless_the_model_joins_them() {
        let mut text = String::new();
        append(&mut text, &[word("Привет,", false), word("мир", false)]);
        append(&mut text, &[word("!", true)]);
        assert_eq!(text, "Привет, мир!");
    }

    #[test]
    fn a_phrase_ending_in_a_number_gets_no_full_stop() {
        let end = |text: &str| drop_stop_after_number(text.into());
        assert_eq!(end("15+15 получается 30."), "15+15 получается 30");
        assert_eq!(end("Минус 5 градусов."), "Минус 5 градусов.");
        assert_eq!(end("30..."), "30...");
        assert_eq!(end("Сколько, 30?"), "Сколько, 30?");
    }

    #[test]
    fn only_tzf_files_run_in_tinyasr() {
        assert!(is_tinyasr(Path::new("/m/tinyasr-en-ru-uk.tzf")));
        assert!(!is_tinyasr(Path::new("/m/nemotron.gguf")));
    }
}

//! One microphone, one owner at a time (ADR-0001, `T-16`).
//!
//! Dictation and live share a single physical input. Dictation keeps its
//! open-on-start / close-on-stop behavior; live opens the recorder for its run
//! and closes it on stop. While one mode owns the microphone the other refuses
//! to start with a visible reason, and the owner keeps running.
use crate::voice_session::state::lock;
use std::sync::Mutex;

/// The two consumers of the microphone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Dictation,
    Live,
}

impl Mode {
    /// The refusal shown when the other mode already holds the microphone.
    pub fn busy_reason(self) -> &'static str {
        match self {
            Self::Dictation => "идёт диктовка: остановите её перед live",
            Self::Live => "идёт live: остановите его перед диктовкой",
        }
    }
}

/// Who owns the microphone right now. Process-wide because both modes run in
/// the same daemon and the device is physical, not per thread.
#[derive(Default)]
pub struct ModeGuard {
    owner: Mutex<Option<Mode>>,
}

impl ModeGuard {
    /// Take the microphone for `mode`; a held microphone is a visible refusal,
    /// never a second open. Re-taking the same mode is a no-op so a caller that
    /// already owns it does not fail against itself.
    pub fn acquire(&self, mode: Mode) -> Result<(), String> {
        let mut owner = lock(&self.owner);
        match *owner {
            Some(current) if current == mode => Ok(()),
            Some(current) => Err(current.busy_reason().to_string()),
            None => {
                *owner = Some(mode);
                Ok(())
            }
        }
    }

    /// Release only if `mode` is still the owner: a late stop of the previous
    /// run must not free a microphone a newer run has taken.
    pub fn release(&self, mode: Mode) {
        let mut owner = lock(&self.owner);
        if *owner == Some(mode) {
            *owner = None;
        }
    }

    /// Who owns the microphone; exercised by the exclusivity tests.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn owner(&self) -> Option<Mode> {
        *lock(&self.owner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_is_refused_while_dictation_owns_the_microphone() {
        let guard = ModeGuard::default();
        guard.acquire(Mode::Dictation).unwrap();
        assert_eq!(
            guard.acquire(Mode::Live),
            Err("идёт диктовка: остановите её перед live".to_string())
        );
        assert_eq!(guard.owner(), Some(Mode::Dictation));
    }

    #[test]
    fn dictation_is_refused_while_live_owns_the_microphone() {
        let guard = ModeGuard::default();
        guard.acquire(Mode::Live).unwrap();
        assert_eq!(
            guard.acquire(Mode::Dictation),
            Err("идёт live: остановите его перед диктовкой".to_string())
        );
        assert_eq!(guard.owner(), Some(Mode::Live));
    }

    #[test]
    fn the_other_mode_opens_after_the_owner_stops() {
        let guard = ModeGuard::default();
        guard.acquire(Mode::Live).unwrap();
        guard.release(Mode::Live);
        assert!(guard.acquire(Mode::Dictation).is_ok());
        assert_eq!(guard.owner(), Some(Mode::Dictation));
        // A late stop of the run that no longer owns anything changes nothing.
        guard.release(Mode::Live);
        assert_eq!(guard.owner(), Some(Mode::Dictation));
    }
}

//! `diktor live targets`: scan `~/.claude/sessions/*.json`, drop entries that
//! are dead, malformed or have no usable inbox socket, and sort the rest.
//!
//! The registry is written by Claude Code, not by Diktor, so every field is
//! optional here and an unreadable entry is skipped, never fatal. Listing is
//! read-only: no socket is opened and nothing is written.
use crate::live::target::{LiveTarget, NameSource};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// One raw registry object. `rename_all` maps the camelCase wire names;
/// unknown fields are ignored by serde by default.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegistryEntry {
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    name_source: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    updated_at: Option<u64>,
    #[serde(default)]
    messaging_socket_path: Option<String>,
}

impl RegistryEntry {
    /// `None` skips the row: the required fields are absent, the process is
    /// gone, or the socket path cannot be used as an absolute path.
    fn into_target(self) -> Option<LiveTarget> {
        let pid = self.pid?;
        let session_id = self.session_id.filter(|id| !id.is_empty())?;
        let socket = self.messaging_socket_path.filter(|path| !path.is_empty())?;
        if !Path::new(&socket).is_absolute() || !pid_alive(pid) {
            return None;
        }
        let name_source = match self.name_source.as_deref() {
            Some("user") => NameSource::User,
            _ => NameSource::Derived,
        };
        let name = self
            .name
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| session_id.chars().take(8).collect());
        Some(LiveTarget {
            session_id,
            name,
            name_source,
            cwd: self.cwd.unwrap_or_default(),
            status: self.status.unwrap_or_default(),
            pid,
            updated_at: self.updated_at.unwrap_or(0),
            socket,
            user_named: name_source == NameSource::User,
        })
    }
}

/// `~/.claude/sessions`, where Claude Code registers its running sessions.
pub fn sessions_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".claude/sessions")
}

/// The live targets of the real registry.
pub fn targets() -> anyhow::Result<Vec<LiveTarget>> {
    targets_in(&sessions_dir())
}

/// Resolve the session the owner chose by its stable `sessionId`. A missing,
/// dead or socketless row is a visible error naming the id; delivery never
/// falls back to another session (`T-11`).
pub fn resolve_in(directory: &Path, session_id: &str) -> anyhow::Result<LiveTarget> {
    targets_in(directory)?
        .into_iter()
        .find(|target| target.session_id == session_id)
        .ok_or_else(|| anyhow::anyhow!("сессия {session_id} не найдена (diktor live targets)"))
}

/// Parse and sort the registry in `directory`; a missing directory is an
/// empty registry, not an error.
pub fn targets_in(directory: &Path) -> anyhow::Result<Vec<LiveTarget>> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(anyhow::anyhow!("{}: {error}", directory.display())),
    };
    let mut targets = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(std::ffi::OsStr::to_str) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(entry) = serde_json::from_str::<RegistryEntry>(&text) else {
            continue;
        };
        if let Some(target) = entry.into_target() {
            targets.push(target);
        }
    }
    sort(&mut targets);
    Ok(targets)
}

/// User-named sessions first, then the newest `updatedAt`, ties by name.
fn sort(targets: &mut [LiveTarget]) {
    targets.sort_by(|a, b| {
        (a.name_source != NameSource::User)
            .cmp(&(b.name_source != NameSource::User))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.name.cmp(&b.name))
    });
}

/// `kill(pid, 0)`: signal 0 checks existence without touching the process.
/// `EPERM` means it exists but belongs to another user, so it is alive too.
fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 neither delivers a signal nor changes any state.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("diktor-live-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn write(directory: &Path, file: &str, text: &str) {
        fs::write(directory.join(file), text).unwrap();
    }

    #[test]
    fn user_named_sessions_sort_first_and_share_one_cwd() {
        let directory = fixture("registry-order");
        let live = std::process::id();
        write(
            &directory,
            &format!("{live}.json"),
            &format!(
                r#"{{"pid":{live},"sessionId":"aaaaaaaa-user","cwd":"/shared",
                "name":"named","nameSource":"user","status":"idle",
                "messagingSocketPath":"/run/user/1000/a.sock","updatedAt":10}}"#
            ),
        );
        write(
            &directory,
            "1.json",
            r#"{"pid":1,"sessionId":"bbbbbbbb-derived","cwd":"/shared",
            "name":"derived","nameSource":"derived","status":"busy",
            "messagingSocketPath":"/run/user/1000/b.sock","updatedAt":20}"#,
        );
        write(&directory, "truncated.json", r#"{"pid":"#);
        let targets = targets_in(&directory).unwrap();
        assert_eq!(
            targets.len(),
            2,
            "both rows survive because sessionId differs"
        );
        assert_eq!(targets[0].session_id, "aaaaaaaa-user");
        assert!(targets[0].user_named);
        assert_eq!(targets[1].session_id, "bbbbbbbb-derived");
        assert!(!targets[1].user_named);
        assert_eq!(targets[0].cwd, targets[1].cwd);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn malformed_and_socketless_entries_are_skipped_not_fatal() {
        let directory = fixture("registry-malformed");
        let live = std::process::id();
        write(
            &directory,
            "good.json",
            &format!(
                r#"{{"pid":{live},"sessionId":"good","cwd":"/w",
                "messagingSocketPath":"/run/user/1000/good.sock"}}"#
            ),
        );
        write(&directory, "truncated.json", r#"{"pid":"#);
        write(
            &directory,
            "no-socket.json",
            &format!(r#"{{"pid":{live},"sessionId":"no-socket"}}"#),
        );
        write(&directory, "notes.txt", "not a registry file");
        let targets = targets_in(&directory).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].session_id, "good");
        assert_eq!(targets[0].name, "good");
        assert_eq!(targets[0].name_source, NameSource::Derived);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn dead_pids_are_dropped() {
        let directory = fixture("registry-dead");
        write(
            &directory,
            "dead.json",
            r#"{"pid":2147483647,"sessionId":"dead",
            "messagingSocketPath":"/run/user/1000/dead.sock"}"#,
        );
        assert!(targets_in(&directory).unwrap().is_empty());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_missing_registry_is_empty() {
        let directory = std::env::temp_dir().join(format!(
            "diktor-live-registry-absent-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        assert!(targets_in(&directory).unwrap().is_empty());
    }

    #[test]
    fn a_chosen_session_resolves_by_id_and_never_falls_back() {
        let directory = fixture("registry-resolve");
        let live = std::process::id();
        write(
            &directory,
            &format!("{live}.json"),
            &format!(
                r#"{{"pid":{live},"sessionId":"chosen","cwd":"/w",
                "messagingSocketPath":"/run/user/1000/chosen.sock"}}"#
            ),
        );
        write(
            &directory,
            "dead.json",
            r#"{"pid":2147483647,"sessionId":"gone",
            "messagingSocketPath":"/run/user/1000/gone.sock"}"#,
        );
        let target = resolve_in(&directory, "chosen").unwrap();
        assert_eq!(target.session_id, "chosen");
        assert_eq!(target.pid, live);
        // A session that closed after the choice was made is an error, not
        // another session.
        let error = resolve_in(&directory, "gone").unwrap_err().to_string();
        assert!(error.contains("gone"), "{error}");
        fs::remove_dir_all(directory).unwrap();
    }
}

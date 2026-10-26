//! `diktor hotkeys --json`: where Hyprland starts dictation, read only.
//!
//! The panel shows the current binding and the file it came from; it never
//! edits or writes the owner's Hyprland files (`../specs/live-mode.md`, use
//! case 7). The observed Omarchy binding is `SUPER + CTRL + X` to
//! `~/.local/bin/diktor toggle` in `~/.config/hypr/bindings.lua`.
//!
//! Both config dialects are read: Lua (`o.bind("SUPER + CTRL + X", …)`, the
//! Omarchy/`hyprland.lua` form) and the classic Hyprland `.conf`
//! (`bind = SUPER CTRL, X, exec, …`). A commented Lua line is skipped. A
//! missing file or a file without the binding is not an error: the reply is
//! `binding: null` plus the path that was checked, so the panel can render
//! "not found".
use regex::Regex;
use serde::Serialize;
use std::path::{Path, PathBuf};

/// The files that carry binds in the usual Hyprland setups, most likely first.
pub const CANDIDATES: [&str; 4] = [
    "bindings.lua",
    "hyprland.lua",
    "hyprland.conf",
    "bindings.conf",
];

/// The answer the panel reads: no binding is `null`, not an error.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Hotkeys {
    pub binding: Option<String>,
    /// The file the binding came from, or the first existing candidate that
    /// was searched when nothing was found.
    pub file: String,
}

/// Scan the real `$XDG_CONFIG_HOME/hypr` (usually `~/.config/hypr`).
pub fn scan() -> Hotkeys {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".config")
        });
    scan_in(&config.join("hypr"))
}

/// Scan an explicit Hyprland config directory; fixture tests use this.
pub fn scan_in(directory: &Path) -> Hotkeys {
    let candidates: Vec<PathBuf> = CANDIDATES.iter().map(|name| directory.join(name)).collect();
    let mut checked = None;
    for path in &candidates {
        if !path.is_file() {
            continue;
        }
        checked.get_or_insert_with(|| path.clone());
        let Ok(text) = std::fs::read_to_string(path) else {
            // Unreadable is treated as absent; the panel still gets a path.
            continue;
        };
        if let Some(binding) = parse(&text) {
            return Hotkeys {
                binding: Some(binding),
                file: path.display().to_string(),
            };
        }
    }
    let file = checked.unwrap_or_else(|| candidates[0].clone());
    Hotkeys {
        binding: None,
        file: file.display().to_string(),
    }
}

/// Find the `diktor … toggle` bind in either dialect.
fn parse(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim_start();
        // Lua comments, the file style of the observed config.
        if trimmed.starts_with("--") {
            continue;
        }
        if let Some(binding) = parse_lua(trimmed) {
            return Some(binding);
        }
        if let Some(binding) = parse_conf(trimmed) {
            return Some(binding);
        }
    }
    None
}

/// `o.bind("SUPER + CTRL + X", "…", os.getenv("HOME") .. "/.local/bin/diktor toggle")`
fn parse_lua(line: &str) -> Option<String> {
    static BIND: std::sync::OnceLock<Option<Regex>> = std::sync::OnceLock::new();
    let regex = BIND
        .get_or_init(|| Regex::new(r#"bind\s*\(\s*"([^"]+)"(.*)"#).ok())
        .as_ref()?;
    let captures = regex.captures(line)?;
    let rest = captures.get(2)?.as_str();
    // Lower case only: the command is `diktor toggle`; the description
    // ("Toggle Diktor voice mode") must not count on its own.
    if !rest.contains("diktor") || !rest.contains("toggle") {
        return None;
    }
    Some(captures.get(1)?.as_str().trim().to_string())
}

/// `bind = SUPER CTRL, X, exec, ~/.local/bin/diktor toggle`
fn parse_conf(line: &str) -> Option<String> {
    let (key, value) = line.split_once('=')?;
    if !key.trim().starts_with("bind") {
        return None;
    }
    let mut parts = value.splitn(3, ',');
    let modifiers = parts.next()?.trim();
    let key = parts.next()?.trim();
    let command = parts.next()?;
    if !command.contains("diktor") || !command.contains("toggle") {
        return None;
    }
    let modifiers = modifiers.split_whitespace().collect::<Vec<_>>().join(" + ");
    Some(if modifiers.is_empty() {
        key.to_string()
    } else {
        format!("{modifiers} + {key}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("diktor-hotkeys-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn the_observed_omarchy_lua_binding_is_found_and_a_comment_is_skipped() {
        let directory = fixture("lua");
        fs::write(
            directory.join("bindings.lua"),
            "-- Diktor voice mode: diktor toggle\n\
-- o.bind(\"SUPER + CTRL + D\", \"old\", \"/.local/bin/diktor toggle\")\n\
o.bind(\"SUPER + Q\", \"Close window\", hl.dsp.window.close())\n\
o.bind(\"SUPER + CTRL + X\", \"Toggle Diktor voice mode\", os.getenv(\"HOME\") .. \"/.local/bin/diktor toggle\")\n",
        )
        .unwrap();
        let found = scan_in(&directory);
        assert_eq!(found.binding.as_deref(), Some("SUPER + CTRL + X"));
        assert_eq!(
            found.file,
            directory.join("bindings.lua").display().to_string()
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_classic_hyprland_conf_is_read_too() {
        let directory = fixture("conf");
        fs::write(
            directory.join("hyprland.conf"),
            "bind = SUPER SHIFT, Q, exit,\n\
bind = SUPER CTRL, X, exec, ~/.local/bin/diktor toggle\n",
        )
        .unwrap();
        let found = scan_in(&directory);
        assert_eq!(found.binding.as_deref(), Some("SUPER + CTRL + X"));
        assert_eq!(
            found.file,
            directory.join("hyprland.conf").display().to_string()
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_missing_file_or_binding_is_null_with_the_checked_path() {
        let directory = fixture("absent");
        let none = scan_in(&directory);
        assert_eq!(none.binding, None);
        assert_eq!(
            none.file,
            directory.join("bindings.lua").display().to_string()
        );

        // The file exists but carries no diktor bind: report that file.
        fs::write(
            directory.join("bindings.lua"),
            "o.bind(\"SUPER + Q\", \"Close window\", hl.dsp.window.close())\n",
        )
        .unwrap();
        let found = scan_in(&directory);
        assert_eq!(found.binding, None);
        assert_eq!(
            found.file,
            directory.join("bindings.lua").display().to_string()
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn the_json_shape_is_binding_and_file() {
        let found = Hotkeys {
            binding: None,
            file: "/home/x/.config/hypr/bindings.lua".into(),
        };
        let json = serde_json::to_value(&found).unwrap();
        assert_eq!(json["binding"], serde_json::Value::Null);
        assert_eq!(json["file"], "/home/x/.config/hypr/bindings.lua");
    }
}

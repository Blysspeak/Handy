//! One row of the live target picker: a running Claude Code session that
//! accepts messages on its inbox socket.
use serde::Serialize;

/// Registry `nameSource`: whether the owner named the session or Claude
/// derived the name from the working directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NameSource {
    User,
    Derived,
}

/// A live-session target. Built by `registry::targets`, rendered by the panel
/// as JSON; the registry itself is untrusted and its unknown fields are
/// dropped before this type exists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LiveTarget {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub name: String,
    #[serde(rename = "nameSource")]
    pub name_source: NameSource,
    pub cwd: String,
    pub status: String,
    pub pid: u32,
    #[serde(rename = "updatedAt")]
    pub updated_at: u64,
    /// The registry's `messagingSocketPath`: the session's inbox socket.
    #[serde(rename = "messagingSocketPath")]
    pub socket: String,
    /// `nameSource == "user"`. The panel draws derived names with `авто`.
    #[serde(rename = "user_named")]
    pub user_named: bool,
}

//! The `ws run` session a record names.

/// What [`super::Registry::end_session`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnd {
    /// The record names no such session (any more): nothing was written.
    NotRecorded,
    /// Cleared; the workspace is released (now, or by a release given while
    /// the session ran).
    Released,
    /// Cleared; the workspace is kept (`ws release --undo` while it ran).
    Kept,
}

impl SessionEnd {
    /// Whether the session was cleared.
    pub fn wrote(self) -> bool {
        self != SessionEnd::NotRecorded
    }
}

/// A `ws run` session: where its processes live (Linux: a systemd user
/// scope; Windows: a job object its runner holds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// Linux: `ckpt-ws-<workspace id>-<random>.scope`. Windows:
    /// `job:<random>` (the job has no name; this one only tells sessions
    /// apart).
    pub unit: String,
    pub started_at: String,
    /// `<pid>:<start time>` of the `ckpt ws run` process that started it:
    /// while that process lives the session is live, scope or no scope yet
    /// (H119: the scope is created after the session is recorded). Windows:
    /// the start time is the process's creation time (FILETIME ticks).
    pub runner: Option<String>,
    /// Windows: `<machine guid>/<boot id>` of the boot the runner ran in
    /// (`checkpoint_fs::windows_boot_id`). A runner's pid means nothing on
    /// another installation or in another boot. `None` on Linux.
    pub boot: Option<String>,
    /// `ws release --undo` while the session ran: its end is not a release
    /// (the person keeps the workspace).
    pub keep: bool,
}

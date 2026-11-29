//! Persistent `hrn-mux` session storage (`mux-sessions.json`) and safe native CLI resume checks.
//!
//! Snapshots live tabs (Director, Sub-directors, and L1 Sessions) atomically inside the daemon's
//! local data directory so `hrn daemon` restores workspaces, tabs, titles, models, and native
//! driver session IDs (`--resume` / `codex resume`) across restarts.

use crate::toml_write;
use hrn_edge_ipc::auth::now_unix_ms;
use hrn_edge_ipc::{AgentDriverKind, TabRole};
use hrn_kernel::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// On-disk schema version for `mux-sessions.json`.
pub(crate) const PERSISTED_MUX_SCHEMA_VERSION: u32 = 1;
/// Filename inside the daemon `data_dir` storing persisted mux tabs.
pub(crate) const MUX_SESSIONS_FILENAME: &str = "mux-sessions.json";

const fn default_cols() -> u16 {
    120
}

const fn default_rows() -> u16 {
    36
}

/// Persisted snapshot of open `hrn-mux` tabs stored in `<data_dir>/mux-sessions.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistedMuxState {
    /// Schema version (`PERSISTED_MUX_SCHEMA_VERSION`).
    #[serde(default = "default_schema_version")]
    pub(crate) version: u32,
    /// Unix timestamp in milliseconds when the snapshot was written.
    #[serde(default)]
    pub(crate) saved_at_ms: u64,
    /// Ordered list of live tabs to restore on daemon boot (sorted by tab index).
    #[serde(default)]
    pub(crate) tabs: Vec<PersistedTabRecord>,
}

const fn default_schema_version() -> u32 {
    PERSISTED_MUX_SCHEMA_VERSION
}

impl Default for PersistedMuxState {
    fn default() -> Self {
        Self {
            version: PERSISTED_MUX_SCHEMA_VERSION,
            saved_at_ms: 0,
            tabs: Vec::new(),
        }
    }
}

/// One persisted `hrn-mux` tab entry sufficient to respawn and natively resume its CLI session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistedTabRecord {
    /// Orchestration role (`director`, `subdirector`, or `session`).
    pub(crate) role: TabRole,
    /// Root working directory of the owning workspace (stable across workspace ID reallocation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) workspace_cwd: Option<String>,
    /// User-visible tab title.
    pub(crate) title: String,
    /// Driver kind (`claude`, `codex`, `agy`, `hrn`, or `shell`).
    pub(crate) driver: AgentDriverKind,
    /// Tab working directory.
    pub(crate) cwd: String,
    /// Optional model override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    /// Native driver session / conversation ID learned from CLI hooks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cli_session_id: Option<String>,
    /// Native transcript file path learned from CLI hooks (verified on disk before resuming).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) transcript_path: Option<String>,
    /// Last known terminal column count.
    #[serde(default = "default_cols")]
    pub(crate) cols: u16,
    /// Last known terminal row count.
    #[serde(default = "default_rows")]
    pub(crate) rows: u16,
}

/// Return `<data_dir>/mux-sessions.json`.
#[must_use]
pub(crate) fn session_store_path(data_dir: &Path) -> PathBuf {
    data_dir.join(MUX_SESSIONS_FILENAME)
}

/// Load persisted tabs from `<data_dir>/mux-sessions.json`.
///
/// Missing, unreadable, or corrupted files return an empty [`PersistedMuxState`] so daemon boot
/// never fails due to a stale state file.
#[must_use]
pub(crate) fn load_persisted_sessions(data_dir: &Path) -> PersistedMuxState {
    let path = session_store_path(data_dir);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return PersistedMuxState::default();
    };
    serde_json::from_str::<PersistedMuxState>(&raw).unwrap_or_default()
}

/// Atomically persist `tabs` into `<data_dir>/mux-sessions.json`.
pub(crate) fn save_persisted_sessions(
    data_dir: &Path,
    tabs: Vec<PersistedTabRecord>,
) -> Result<()> {
    let path = session_store_path(data_dir);
    let state = PersistedMuxState {
        version: PERSISTED_MUX_SCHEMA_VERSION,
        saved_at_ms: now_unix_ms(),
        tabs,
    };
    let json = serde_json::to_string_pretty(&state)?;
    toml_write::atomic_write(&path, &format!("{json}\n"))
}

/// Validate whether a persisted native CLI session ID is safe to pass via `--resume` / `resume`.
///
/// - `AgentDriverKind::Shell` never resumes.
/// - Empty or whitespace-only session IDs return `None`.
/// - When `transcript_path` is recorded, verifies that the transcript file still exists on disk;
///   missing/deleted transcripts gracefully fall back to a fresh session instead of failing launch.
#[must_use]
pub(crate) fn validate_resume_id(
    driver: AgentDriverKind,
    cli_session_id: Option<&str>,
    transcript_path: Option<&str>,
) -> Option<String> {
    if driver == AgentDriverKind::Shell {
        return None;
    }
    let sid = cli_session_id.map(str::trim).filter(|s| !s.is_empty())?;
    if let Some(tp) = transcript_path.map(str::trim).filter(|s| !s.is_empty())
        && !Path::new(tp).is_file()
    {
        return None;
    }
    Some(sid.to_owned())
}

/// Find the saved Global Director record, if any.
#[must_use]
pub(crate) fn find_saved_director(saved: &PersistedMuxState) -> Option<&PersistedTabRecord> {
    saved.tabs.iter().find(|r| r.role == TabRole::Director)
}

/// Find the saved Sub-director record matching `workspace_cwd_key`.
#[must_use]
pub(crate) fn find_saved_subdirector<'a>(
    saved: &'a PersistedMuxState,
    workspace_cwd_key: &str,
    normalize_fn: impl Fn(&Path) -> String,
) -> Option<&'a PersistedTabRecord> {
    saved.tabs.iter().find(|r| {
        if r.role != TabRole::Subdirector {
            return false;
        }
        let candidate = r.workspace_cwd.as_deref().unwrap_or(r.cwd.as_str());
        normalize_fn(Path::new(candidate)) == workspace_cwd_key
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hrn-mux-session-store-{tag}-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn save_and_load_roundtrip_preserves_order_and_fields() {
        let dir = temp_dir("roundtrip");
        let records = vec![
            PersistedTabRecord {
                role: TabRole::Director,
                workspace_cwd: None,
                title: "Director".to_owned(),
                driver: AgentDriverKind::Agy,
                cwd: "C:/Users/Anek/assistant".to_owned(),
                model: None,
                cli_session_id: Some("conv-001".to_owned()),
                transcript_path: Some("C:/tmp/conv-001.jsonl".to_owned()),
                cols: 140,
                rows: 42,
            },
            PersistedTabRecord {
                role: TabRole::Subdirector,
                workspace_cwd: Some("C:/Users/Anek/sidegig".to_owned()),
                title: "Sub-director".to_owned(),
                driver: AgentDriverKind::Claude,
                cwd: "C:/Users/Anek/sidegig".to_owned(),
                model: Some("opus".to_owned()),
                cli_session_id: Some("claude-sd-1".to_owned()),
                transcript_path: None,
                cols: 120,
                rows: 36,
            },
            PersistedTabRecord {
                role: TabRole::Session,
                workspace_cwd: Some("C:/Users/Anek/sidegig".to_owned()),
                title: "dev".to_owned(),
                driver: AgentDriverKind::Codex,
                cwd: "C:/Users/Anek/sidegig".to_owned(),
                model: Some("gpt-5".to_owned()),
                cli_session_id: Some("codex-sess-9".to_owned()),
                transcript_path: None,
                cols: 120,
                rows: 36,
            },
        ];

        save_persisted_sessions(&dir, records.clone()).expect("save mux-sessions.json");
        let loaded = load_persisted_sessions(&dir);
        assert_eq!(loaded.version, PERSISTED_MUX_SCHEMA_VERSION);
        assert!(loaded.saved_at_ms > 0);
        assert_eq!(loaded.tabs, records);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_or_corrupt_store_falls_back_to_empty_state() {
        let dir = temp_dir("corrupt");
        let empty = load_persisted_sessions(&dir);
        assert!(empty.tabs.is_empty());

        std::fs::write(session_store_path(&dir), "{ not valid json").expect("write corrupt");
        let recovered = load_persisted_sessions(&dir);
        assert!(recovered.tabs.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_resume_id_checks_driver_empty_and_transcript_existence() {
        let dir = temp_dir("validate");
        let existing = dir.join("transcript.jsonl");
        std::fs::write(&existing, "{}\n").expect("write transcript");
        let missing = dir.join("deleted.jsonl");

        assert_eq!(
            validate_resume_id(AgentDriverKind::Shell, Some("abc"), existing.to_str(),),
            None
        );
        assert_eq!(
            validate_resume_id(AgentDriverKind::Claude, Some("   "), None),
            None
        );
        assert_eq!(
            validate_resume_id(AgentDriverKind::Claude, Some("sess-1"), None),
            Some("sess-1".to_owned())
        );
        assert_eq!(
            validate_resume_id(AgentDriverKind::Claude, Some("sess-2"), existing.to_str(),),
            Some("sess-2".to_owned())
        );
        assert_eq!(
            validate_resume_id(AgentDriverKind::Claude, Some("sess-3"), missing.to_str(),),
            None
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

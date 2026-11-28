//! RAII temporary file guard shared across git patch staging and sealed share publishing.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Removes its wrapped file path on drop (best-effort), even on cancellation or early error.
#[derive(Debug)]
pub struct TempFileGuard(PathBuf);

impl TempFileGuard {
    /// Wrap an existing or soon-to-be-created file path so it is deleted on drop.
    pub const fn new(path: PathBuf) -> Self {
        Self(path)
    }

    /// Allocate a unique path inside `std::env::temp_dir()` formatted as
    /// `{prefix}-{tag}-{pid}-{seq}.tmp`, removing any stale file at that path.
    pub fn unique(prefix: &str, tag: &str) -> Self {
        let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("{prefix}-{tag}-{}-{n}.tmp", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Self(path)
    }

    /// Borrow the guarded file path.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TempFileGuard {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_temp_file_is_removed_on_drop() {
        let path = {
            let guard = TempFileGuard::unique("hrn-proc", "guard-test");
            std::fs::write(guard.path(), b"hello").expect("write temp file");
            assert!(guard.path().exists());
            guard.path().to_path_buf()
        };
        assert!(!path.exists(), "TempFileGuard must remove file on drop");
    }
}

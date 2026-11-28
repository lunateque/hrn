//! `cargo xtask clean [--auto | --all]`: prune stale scratch artifacts and oversized `target/debug`
//! builds so the workspace never silently balloons to hundreds of gigabytes.

use crate::{Outcome, report, workspace};
use std::fs;
use std::path::Path;

/// Top-level `target/` entries owned by Cargo itself; anything else inside `target/` is treated
/// as stale scratch output (logs, ad-hoc bench folders, research dumps) and removed on `clean`.
const CARGO_OWNED_ENTRIES: &[&str] = &[
    ".rustc_info.json",
    "CACHEDIR.TAG",
    "debug",
    "doc",
    "release",
    "tmp",
];

/// Default threshold for `--auto` mode: prune `target/debug` once it grows past 8 GiB.
const AUTO_DEBUG_LIMIT_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// How aggressively `clean` prunes `target/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Remove non-cargo scratch entries and prune `target/debug` only if it exceeds 8 GiB.
    Auto,
    /// Remove non-cargo scratch entries and `target/debug`, keeping `target/release`.
    Default,
    /// Remove everything inside `target/` (except `CACHEDIR.TAG`).
    All,
}

pub(crate) fn run(mode: Mode) -> Outcome {
    let root = workspace::root()?;
    let target = root.join("target");
    if !target.is_dir() {
        report::out("xtask clean: target/ does not exist");
        return Ok(());
    }

    let mut freed: u64 = 0;
    let mut removed_items: usize = 0;

    let entries = fs::read_dir(&target).map_err(|err| format!("cannot read target/: {err}"))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("cannot read target/ entry: {err}"))?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == "CACHEDIR.TAG" {
            continue;
        }
        let path = entry.path();
        let should_remove = match mode {
            Mode::All => true,
            Mode::Default => name_str == "debug" || !is_cargo_owned(name_str),
            Mode::Auto => {
                if !is_cargo_owned(name_str) {
                    true
                } else if name_str == "debug" {
                    dir_size(&path) > AUTO_DEBUG_LIMIT_BYTES
                } else {
                    false
                }
            }
        };
        if !should_remove {
            continue;
        }
        let size = dir_size(&path);
        if remove_path(&path).is_ok() {
            freed = freed.saturating_add(size);
            removed_items += 1;
        }
    }

    if removed_items == 0 {
        report::out("xtask clean: nothing to prune");
    } else {
        report::out(&format!(
            "xtask clean: removed {removed_items} item(s), freed {}",
            format_bytes(freed)
        ));
    }
    Ok(())
}

fn is_cargo_owned(name: &str) -> bool {
    CARGO_OWNED_ENTRIES.contains(&name) || is_target_triple(name)
}

/// Preserve cross-compilation target triple directories (e.g. `x86_64-unknown-linux-gnu`) unless
/// `--all` is requested.
fn is_target_triple(name: &str) -> bool {
    let parts = name.split('-').count();
    parts >= 3
        && (name.contains("linux")
            || name.contains("windows")
            || name.contains("darwin")
            || name.contains("wasm"))
}

fn dir_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        total = total.saturating_add(dir_size(&entry.path()));
    }
    total
}

fn remove_path(path: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        let whole = bytes / GIB;
        let tenths = ((bytes % GIB) * 10) / GIB;
        format!("{whole}.{tenths} GiB")
    } else if bytes >= MIB {
        let whole = bytes / MIB;
        let tenths = ((bytes % MIB) * 10) / MIB;
        format!("{whole}.{tenths} MiB")
    } else if bytes >= KIB {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_owned_classification() {
        assert!(is_cargo_owned("debug"));
        assert!(is_cargo_owned("release"));
        assert!(is_cargo_owned("x86_64-unknown-linux-gnu"));
        assert!(!is_cargo_owned("research"));
        assert!(!is_cargo_owned("omp-src"));
        assert!(!is_cargo_owned("ci-80.log"));
    }

    #[test]
    fn byte_formatting() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2 KiB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }
}

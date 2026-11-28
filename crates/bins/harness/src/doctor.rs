//! `hrn doctor`: validates configuration, provider credentials, and optional Antigravity CLI
//! (`agy`) binary and version (`>= 1.5.0`).

use crate::commands;
use crate::term::out;
use hrn_edge_llm::agy_acp::{
    MIN_AGY_VERSION, discover_agy_binary, is_supported_version, probe_agy_version,
};
use hrn_kernel::{HrnError, Result};
use std::path::PathBuf;

/// Execute `hrn doctor`.
pub(crate) async fn run(overlays: &[PathBuf]) -> Result {
    let mut problems = Vec::new();

    match crate::wiring::load_config_with_discovery(overlays).await {
        Ok((cfg, _, _, global, _)) => {
            let (report, cfg_problems) = commands::render_check(&global, &cfg);
            out(&report);
            problems.extend(cfg_problems);
        }
        Err(err) => {
            out(&format!("config: {err}\n"));
        }
    }

    out("\nagy CLI:\n");
    if let Some(bin) = discover_agy_binary(None) {
        out(&format!("  binary: {}\n", bin.display()));
        match probe_agy_version(&bin).await {
            Ok(version) => {
                let status = if is_supported_version(&version) {
                    "supported"
                } else {
                    "unsupported"
                };
                out(&format!(
                    "  version: {version} ({status}, min {}.{}.{})\n",
                    MIN_AGY_VERSION.0, MIN_AGY_VERSION.1, MIN_AGY_VERSION.2
                ));
            }
            Err(err) => out(&format!("  version: unavailable ({err})\n")),
        }
    } else {
        out("  binary: not found (optional)\n");
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(HrnError::Config(problems.join("; ")))
    }
}

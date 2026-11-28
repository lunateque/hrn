//! Clean Antigravity CLI (`agy`) binary discovery and zero-token `/usage` reader.
//!
//! 100% compliant with Google Antigravity Terms of Service: never extracts OAuth tokens or calls
//! private endpoints directly. Exposes only official `agy` binary discovery, version probing, and
//! `agy --print /usage --output-format json` quota reading.

pub mod binary;
pub mod usage;

pub use binary::{
    MIN_AGY_VERSION, discover_agy_binary, is_supported_version, merged_no_proxy_env, parse_semver,
    probe_agy_version,
};
pub use usage::{DEFAULT_USAGE_TIMEOUT, fetch_agy_usage, parse_agy_usage_json};

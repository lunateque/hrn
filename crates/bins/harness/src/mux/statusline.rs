//! Fast synchronous native CLI statusline renderer (`hrn statusline --driver <auto|claude|agy>`).
//!
//! Invoked directly by `claude` and `agy` via their native `statusLine` command hook when launched
//! inside `hrn-mux` (whenever the user has not configured a custom statusline). Reads bounded
//! JSON telemetry from stdin, detects the current git branch without spawning subprocesses, and
//! emits a single Tokyo Night 256-color line showing:
//!
//! `Model │ ctx XX% (used/max) │ branch │ 5h XX% (XhYm) 7d XX% (XdYh)`
//!
//! Width-adaptive tiers automatically drop token ratios, reset timers, and finally the git branch
//! before falling back to ANSI-safe truncation so the line never wraps.

use serde::Deserialize;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Upper bound on stdin payload size to guard against pathological callers.
const MAX_STDIN_BYTES: u64 = 256 * 1024;
/// Fallback terminal width when neither payload nor `COLUMNS` supplies one.
const DEFAULT_WIDTH: usize = 100;
/// Minimum visual budget preserved even in extremely narrow panes.
const MIN_WIDTH: usize = 20;

// Tokyo Night 256-color ANSI palette (matching `agy-kit`).
const C_RESET: &str = "\x1b[0m";
const C_BOLD: &str = "\x1b[1m";
const C_DIM: &str = "\x1b[38;5;242m";
const C_CYAN: &str = "\x1b[38;5;111m";
const C_PURPLE: &str = "\x1b[38;5;141m";
const C_GREEN: &str = "\x1b[38;5;114m";
const C_YELLOW: &str = "\x1b[38;5;221m";
const C_RED: &str = "\x1b[38;5;203m";

#[derive(Debug, Default, Deserialize)]
struct StatuslineInput {
    #[serde(default)]
    model: Option<ModelField>,
    #[serde(default)]
    context_window: Option<ContextWindowInfo>,
    #[serde(default)]
    workspace: Option<WorkspaceInfo>,
    #[serde(default)]
    workspace_paths: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    rate_limits: Option<RateLimitsInfo>,
    #[serde(default)]
    quota: HashMap<String, QuotaBucket>,
    #[serde(default)]
    terminal_width: Option<usize>,
    #[serde(default)]
    width: Option<usize>,
    #[serde(default)]
    columns: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ModelField {
    Object(ModelInfo),
    Name(String),
}

#[derive(Debug, Default, Deserialize)]
struct ModelInfo {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ContextWindowInfo {
    #[serde(default)]
    used_percentage: Option<f64>,
    #[serde(default)]
    remaining_percentage: Option<f64>,
    #[serde(default)]
    context_window_size: Option<u64>,
    #[serde(default)]
    total_input_tokens: Option<u64>,
    #[serde(default)]
    total_output_tokens: Option<u64>,
    #[serde(default)]
    current_usage: Option<CurrentUsage>,
}

#[derive(Debug, Default, Deserialize)]
struct CurrentUsage {
    #[serde(default, rename = "input_tokens")]
    input: u64,
    #[serde(default, rename = "cache_creation_input_tokens")]
    cache_creation: u64,
    #[serde(default, rename = "cache_read_input_tokens")]
    cache_read: u64,
    #[serde(default, rename = "output_tokens")]
    output: u64,
}

#[derive(Debug, Default, Deserialize)]
struct WorkspaceInfo {
    #[serde(default)]
    current_dir: Option<String>,
    #[serde(default)]
    project_dir: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RateLimitsInfo {
    #[serde(default)]
    five_hour: Option<RateWindowInfo>,
    #[serde(default)]
    seven_day: Option<RateWindowInfo>,
}

#[derive(Debug, Default, Deserialize)]
struct RateWindowInfo {
    #[serde(default)]
    used_percentage: Option<f64>,
    #[serde(default)]
    remaining_percentage: Option<f64>,
    #[serde(default)]
    resets_at: Option<TimestampField>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum TimestampField {
    Int(i64),
    Float(f64),
    Text(String),
}

#[derive(Debug, Default, Deserialize)]
struct QuotaBucket {
    #[serde(default)]
    remaining_fraction: Option<f64>,
    #[serde(default)]
    reset_in_seconds: Option<i64>,
    #[serde(default)]
    disabled: Option<bool>,
}

#[derive(Debug, Clone)]
struct ContextMetrics {
    used_pct: f64,
    used_tokens: Option<u64>,
    window_size: Option<u64>,
}

#[derive(Debug, Clone)]
struct LimitEntry {
    label: String,
    remaining_pct: f64,
    reset_secs: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetailTier {
    /// Model, `ctx XX% (used/size)`, full git branch, `5h/7d XX% (reset)`.
    Full,
    /// Model, `ctx XX%`, short git branch, `5h/7d XX%`.
    Compact,
    /// Model, `ctx XX%`, `5h/7d XX%` (no git branch).
    NoBranch,
    /// Model and `ctx XX%` only.
    Minimal,
}

/// Read stdin JSON (when piped) and write the formatted statusline to stdout.
pub(crate) fn run_statusline_command(driver: &str) {
    let raw = read_bounded_stdin();
    let now_unix = current_unix_secs();
    let env_cols = std::env::var("COLUMNS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok());
    let fallback_cwd = std::env::current_dir().ok();
    let rendered = render_statusline(&raw, driver, now_unix, env_cols, fallback_cwd.as_deref());
    if !rendered.is_empty() {
        crate::term::out(&rendered);
        crate::term::out("\n");
    }
}

fn read_bounded_stdin() -> String {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return String::new();
    }
    let mut buf = Vec::with_capacity(4096);
    let _ = stdin.lock().take(MAX_STDIN_BYTES).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn render_statusline(
    raw_json: &str,
    driver: &str,
    now_unix: i64,
    env_cols: Option<usize>,
    fallback_cwd: Option<&Path>,
) -> String {
    let input: StatuslineInput = if raw_json.trim().is_empty() {
        StatuslineInput::default()
    } else {
        serde_json::from_str(raw_json).unwrap_or_default()
    };

    let model = extract_model_label(input.model.as_ref());
    let ctx = extract_context_metrics(input.context_window.as_ref());
    let branch = resolve_workspace_dir(&input, fallback_cwd).and_then(|dir| read_git_branch(&dir));
    let limits = extract_limits(&input, driver, now_unix);

    if model.is_none() && ctx.is_none() && branch.is_none() && limits.is_empty() {
        return String::new();
    }

    let max_width = resolve_max_width(&input, env_cols);
    let tiers = [
        DetailTier::Full,
        DetailTier::Compact,
        DetailTier::NoBranch,
        DetailTier::Minimal,
    ];
    let mut last = String::new();
    for tier in tiers {
        let candidate = compose_line(
            model.as_deref(),
            ctx.as_ref(),
            branch.as_deref(),
            &limits,
            tier,
        );
        if visible_width(&candidate) <= max_width {
            return candidate;
        }
        last = candidate;
    }
    truncate_ansi(&last, max_width)
}

fn resolve_max_width(input: &StatuslineInput, env_cols: Option<usize>) -> usize {
    let raw = input
        .terminal_width
        .or(input.width)
        .or(input.columns)
        .or(env_cols)
        .filter(|&w| w > 0)
        .unwrap_or(DEFAULT_WIDTH);
    raw.saturating_sub(2).max(MIN_WIDTH)
}

fn resolve_workspace_dir(input: &StatuslineInput, fallback_cwd: Option<&Path>) -> Option<PathBuf> {
    if let Some(ws) = &input.workspace {
        if let Some(dir) = ws
            .current_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(PathBuf::from(dir));
        }
        if let Some(dir) = ws
            .project_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(PathBuf::from(dir));
        }
    }
    if let Some(dir) = input
        .workspace_paths
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .find(|s| !s.is_empty())
    {
        return Some(PathBuf::from(dir));
    }
    if let Some(dir) = input
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(PathBuf::from(dir));
    }
    fallback_cwd.map(Path::to_path_buf)
}

fn compose_line(
    model: Option<&str>,
    ctx: Option<&ContextMetrics>,
    branch: Option<&str>,
    limits: &[LimitEntry],
    tier: DetailTier,
) -> String {
    let mut segments: Vec<String> = Vec::with_capacity(4);
    if let Some(m) = model {
        segments.push(format!("{C_BOLD}{C_CYAN}{m}{C_RESET}"));
    }
    if let Some(c) = ctx {
        segments.push(format_context(c, tier == DetailTier::Full));
    }
    if matches!(tier, DetailTier::Full | DetailTier::Compact)
        && let Some(b) = branch
    {
        let cap = if tier == DetailTier::Full { 32 } else { 20 };
        let clipped = clip_plain(b, cap);
        segments.push(format!("{C_PURPLE}{clipped}{C_RESET}"));
    }
    if tier != DetailTier::Minimal && !limits.is_empty() {
        segments.push(format_limits(limits, tier == DetailTier::Full));
    }
    let sep = format!("{C_DIM} │ {C_RESET}");
    segments.join(&sep)
}

fn format_context(ctx: &ContextMetrics, include_tokens: bool) -> String {
    let pct = round_pct(ctx.used_pct);
    let color = ctx_color(ctx.used_pct);
    let mut out = format!("{C_DIM}ctx{C_RESET} {color}{pct}%{C_RESET}");
    if include_tokens
        && let (Some(used), Some(size)) = (ctx.used_tokens, ctx.window_size)
        && size > 0
    {
        let _ = write!(
            out,
            " {C_DIM}({}/{}){C_RESET}",
            format_tokens(used),
            format_tokens(size)
        );
    }
    out
}

fn format_limits(limits: &[LimitEntry], include_resets: bool) -> String {
    let mut parts = Vec::with_capacity(limits.len());
    for entry in limits {
        let pct = round_pct(entry.remaining_pct);
        let color = limit_color(entry.remaining_pct);
        let mut s = format!("{C_DIM}{}{C_RESET} {color}{pct}%{C_RESET}", entry.label);
        if include_resets
            && let Some(secs) = entry.reset_secs
            && secs > 0
        {
            let _ = write!(s, " {C_DIM}({}){C_RESET}", format_duration(secs));
        }
        parts.push(s);
    }
    parts.join(" ")
}

fn ctx_color(used_pct: f64) -> &'static str {
    if used_pct >= 80.0 {
        C_RED
    } else if used_pct >= 50.0 {
        C_YELLOW
    } else {
        C_GREEN
    }
}

fn limit_color(remaining_pct: f64) -> &'static str {
    if remaining_pct <= 15.0 {
        C_RED
    } else if remaining_pct <= 40.0 {
        C_YELLOW
    } else {
        C_GREEN
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "percentage is clamped into 0.0..=100.0 before rounding"
)]
fn round_pct(pct: f64) -> u8 {
    pct.clamp(0.0, 100.0).round() as u8
}

#[expect(
    clippy::cast_precision_loss,
    reason = "human-readable token counts only need 1 decimal digit"
)]
fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let m = tokens as f64 / 1_000_000.0;
        if (m - m.round()).abs() < 0.05 {
            format!("{:.0}M", m.round())
        } else {
            format!("{m:.1}M")
        }
    } else if tokens >= 1_000 {
        let k = tokens as f64 / 1_000.0;
        if k >= 100.0 || (k - k.round()).abs() < 0.05 {
            format!("{:.0}k", k.round())
        } else {
            format!("{k:.1}k")
        }
    } else {
        tokens.to_string()
    }
}

fn format_duration(total_secs: i64) -> String {
    if total_secs <= 0 {
        return String::new();
    }
    let days = total_secs / 86_400;
    let hours = (total_secs % 86_400) / 3_600;
    let mins = (total_secs % 3_600) / 60;
    if days > 0 {
        if hours > 0 {
            format!("{days}d{hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        if mins > 0 {
            format!("{hours}h{mins}m")
        } else {
            format!("{hours}h")
        }
    } else if mins > 0 {
        format!("{mins}m")
    } else {
        "<1m".to_owned()
    }
}

fn extract_model_label(model: Option<&ModelField>) -> Option<String> {
    let raw = match model? {
        ModelField::Name(name) => name.as_str(),
        ModelField::Object(info) => info
            .display_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| info.id.as_deref().filter(|s| !s.trim().is_empty()))?,
    };
    let clean = crate::term::sanitize_cli_inline(raw);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(shorten_model_name(trimmed))
}

fn shorten_model_name(raw: &str) -> String {
    // Strip leading provider prefix ("Claude Opus 4.6" -> "Opus 4.6") and compact context suffix.
    let without_context = raw.replace(" context)", ")");
    if let Some(rest) = strip_prefix_ascii_ci(&without_context, "claude ") {
        let rest = rest.trim();
        if !rest.is_empty() {
            return rest.to_owned();
        }
    }
    // Raw Anthropic model IDs: "claude-opus-4-6-20260205" -> "Opus 4.6"
    if let Some(rest) = strip_prefix_ascii_ci(&without_context, "claude-")
        && let Some(formatted) = format_claude_model_id(rest)
    {
        return formatted;
    }
    // Raw Gemini IDs: "gemini-3.1-pro-preview" -> "Gemini 3.1 Pro"
    if let Some(rest) = strip_prefix_ascii_ci(&without_context, "gemini-") {
        let parts: Vec<&str> = rest
            .split('-')
            .filter(|p| {
                !p.is_empty()
                    && !p.eq_ignore_ascii_case("preview")
                    && !p.eq_ignore_ascii_case("exp")
            })
            .collect();
        if !parts.is_empty() {
            let titled: Vec<String> = parts.into_iter().map(title_token).collect();
            return format!("Gemini {}", titled.join(" "));
        }
    }
    without_context
}

fn format_claude_model_id(rest: &str) -> Option<String> {
    let mut parts: Vec<&str> = rest.split('-').filter(|p| !p.is_empty()).collect();
    if parts
        .last()
        .is_some_and(|p| p.len() == 8 && p.bytes().all(|b| b.is_ascii_digit()))
    {
        let _ = parts.pop();
    }
    let family = parts.first().copied()?;
    let family_title = title_token(family);
    let version_parts = parts.get(1..).unwrap_or_default();
    if version_parts.is_empty() {
        return Some(family_title);
    }
    if version_parts
        .iter()
        .all(|p| p.bytes().all(|b| b.is_ascii_digit()))
    {
        return Some(format!("{family_title} {}", version_parts.join(".")));
    }
    Some(format!("{family_title} {}", version_parts.join(" ")))
}

fn title_token(tok: &str) -> String {
    let mut chars = tok.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::with_capacity(tok.len());
    for ch in first.to_uppercase() {
        out.push(ch);
    }
    out.push_str(chars.as_str());
    out
}

fn strip_prefix_ascii_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| s.get(prefix.len()..))?
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "context token counts fit cleanly in f64 display precision"
)]
fn extract_context_metrics(info: Option<&ContextWindowInfo>) -> Option<ContextMetrics> {
    let info = info?;
    let window_size = info.context_window_size.filter(|&s| s > 0);
    let current_tokens = info.current_usage.as_ref().map(|u| {
        u.input
            .saturating_add(u.cache_creation)
            .saturating_add(u.cache_read)
            .saturating_add(u.output)
    });
    let total_tokens = match (info.total_input_tokens, info.total_output_tokens) {
        (Some(i), Some(o)) => Some(i.saturating_add(o)),
        (Some(i), None) => Some(i),
        (None, Some(o)) => Some(o),
        (None, None) => None,
    };
    let explicit_pct = info.used_percentage.filter(|v| v.is_finite()).or_else(|| {
        info.remaining_percentage
            .filter(|v| v.is_finite())
            .map(|rem| (100.0 - rem).clamp(0.0, 100.0))
    });

    let used_tokens = current_tokens
        .filter(|&t| t > 0)
        .or_else(|| {
            let pct = explicit_pct?;
            let size = window_size?;
            Some(((pct.clamp(0.0, 100.0) / 100.0) * size as f64).round() as u64)
        })
        .or_else(|| total_tokens.filter(|&t| t > 0));

    let used_pct = explicit_pct.or_else(|| {
        let used = used_tokens?;
        let size = window_size?;
        Some((used as f64 / size as f64 * 100.0).clamp(0.0, 100.0))
    })?;

    Some(ContextMetrics {
        used_pct: used_pct.clamp(0.0, 100.0),
        used_tokens,
        window_size,
    })
}

fn extract_limits(input: &StatuslineInput, driver: &str, now_unix: i64) -> Vec<LimitEntry> {
    let mut entries = Vec::new();
    if driver != "agy"
        && let Some(rl) = &input.rate_limits
    {
        if let Some(win) = &rl.five_hour
            && let Some(entry) = rate_window_to_entry("5h", win, now_unix)
        {
            entries.push(entry);
        }
        if let Some(win) = &rl.seven_day
            && let Some(entry) = rate_window_to_entry("7d", win, now_unix)
        {
            entries.push(entry);
        }
    }
    if entries.is_empty() && !input.quota.is_empty() {
        let mut keys: Vec<&String> = input.quota.keys().collect();
        keys.sort_by_key(|k| (quota_sort_rank(k), k.as_str()));
        for key in keys {
            let Some(bucket) = input.quota.get(key) else {
                continue;
            };
            if bucket.disabled == Some(true) {
                continue;
            }
            let Some(frac) = bucket.remaining_fraction.filter(|v| v.is_finite()) else {
                continue;
            };
            entries.push(LimitEntry {
                label: short_quota_label(key),
                remaining_pct: (frac * 100.0).clamp(0.0, 100.0),
                reset_secs: bucket.reset_in_seconds.filter(|&s| s > 0),
            });
        }
    }
    entries
}

fn rate_window_to_entry(label: &str, win: &RateWindowInfo, now_unix: i64) -> Option<LimitEntry> {
    let remaining_pct = win
        .remaining_percentage
        .filter(|v| v.is_finite())
        .or_else(|| {
            win.used_percentage
                .filter(|v| v.is_finite())
                .map(|u| 100.0 - u)
        })?
        .clamp(0.0, 100.0);
    let reset_secs = win
        .resets_at
        .as_ref()
        .and_then(parse_timestamp_unix)
        .map(|ts| ts.saturating_sub(now_unix))
        .filter(|&s| s > 0);
    Some(LimitEntry {
        label: label.to_owned(),
        remaining_pct,
        reset_secs,
    })
}

fn quota_sort_rank(key: &str) -> u8 {
    let lower = key.to_ascii_lowercase();
    if lower.contains("gemini") {
        0
    } else if lower.contains("claude") {
        1
    } else if lower.contains("gpt") || lower.contains("openai") {
        2
    } else {
        3
    }
}

fn short_quota_label(key: &str) -> String {
    let lower = key.to_ascii_lowercase();
    if lower.contains("gemini") {
        "gem".to_owned()
    } else if lower.contains("claude") {
        "cld".to_owned()
    } else if lower.contains("gpt") || lower.contains("openai") {
        "gpt".to_owned()
    } else {
        crate::term::sanitize_cli_inline(key)
            .chars()
            .take(4)
            .collect()
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "Unix timestamps in seconds/milliseconds fit comfortably in i64"
)]
fn parse_timestamp_unix(field: &TimestampField) -> Option<i64> {
    match field {
        TimestampField::Int(v) => Some(normalize_epoch(*v)),
        TimestampField::Float(v) => v.is_finite().then(|| normalize_epoch(v.round() as i64)),
        TimestampField::Text(s) => {
            let trimmed = s.trim();
            if let Ok(num) = trimmed.parse::<i64>() {
                return Some(normalize_epoch(num));
            }
            parse_rfc3339_unix(trimmed)
        }
    }
}

fn normalize_epoch(raw: i64) -> i64 {
    // Timestamps above 10_000_000_000 (year 2286 in seconds) are milliseconds.
    if raw > 10_000_000_000 {
        raw / 1_000
    } else {
        raw
    }
}

/// Minimal zero-dependency RFC 3339 / ISO-8601 timestamp parser returning Unix seconds.
/// Accepts `YYYY-MM-DDTHH:MM:SS[.frac](Z|+HH:MM|-HH:MM)`.
fn parse_rfc3339_unix(s: &str) -> Option<i64> {
    if s.len() < 20 {
        return None;
    }
    let bytes = s.as_bytes();
    if *bytes.get(4)? != b'-'
        || *bytes.get(7)? != b'-'
        || !matches!(*bytes.get(10)?, b'T' | b't' | b' ')
        || *bytes.get(13)? != b':'
        || *bytes.get(16)? != b':'
    {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let minute: i64 = s.get(14..16)?.parse().ok()?;
    let second: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    let mut rest = s.get(19..)?;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        rest = after_dot.get(frac_len..)?;
    }

    let offset_secs: i64 = if rest.eq_ignore_ascii_case("Z") {
        0
    } else if rest.len() == 6 && (rest.starts_with('+') || rest.starts_with('-')) {
        let sign: i64 = if rest.starts_with('-') { -1 } else { 1 };
        if rest.as_bytes().get(3) != Some(&b':') {
            return None;
        }
        let oh: i64 = rest.get(1..3)?.parse().ok()?;
        let om: i64 = rest.get(4..6)?.parse().ok()?;
        sign * (oh * 3600 + om * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset_secs)
}

/// Howard Hinnant's civil-date-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Read the active git branch (or detached short SHA) by walking upward for `.git` without
/// spawning a `git` subprocess.
pub(crate) fn read_git_branch(start: &Path) -> Option<String> {
    let mut cur = if start.is_file() {
        start.parent()?
    } else {
        start
    };
    loop {
        let dot_git = cur.join(".git");
        if dot_git.is_dir() {
            return parse_git_head_file(&dot_git.join("HEAD"));
        }
        if dot_git.is_file()
            && let Some(gitdir) = resolve_gitdir_pointer(&dot_git, cur)
        {
            return parse_git_head_file(&gitdir.join("HEAD"));
        }
        cur = cur.parent()?;
    }
}

fn resolve_gitdir_pointer(dot_git: &Path, repo_root: &Path) -> Option<PathBuf> {
    let content = std::fs::read_to_string(dot_git).ok()?;
    let line = content.lines().next()?.trim();
    let raw = line.strip_prefix("gitdir:")?.trim();
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        Some(path)
    } else {
        Some(repo_root.join(path))
    }
}

fn parse_git_head_file(head_path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(head_path).ok()?;
    let line = raw.lines().next()?.trim();
    let branch = if let Some(ref_path) = line.strip_prefix("ref:") {
        let r = ref_path.trim();
        r.strip_prefix("refs/heads/")
            .or_else(|| r.rsplit('/').next())
            .unwrap_or(r)
            .to_owned()
    } else if line.len() >= 7
        && line.bytes().all(|b| b.is_ascii_hexdigit())
        && let Some(short_sha) = line.get(..7)
    {
        format!("@{short_sha}")
    } else {
        return None;
    };
    let clean = crate::term::sanitize_cli_inline(&branch);
    let trimmed = clean.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn clip_plain(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Visual character count ignoring CSI (`\x1b[...m`) escape sequences.
fn visible_width(s: &str) -> usize {
    let mut width = 0usize;
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for seq_ch in chars.by_ref() {
                if (0x40..=0x7E).contains(&(seq_ch as u32)) {
                    break;
                }
            }
            continue;
        }
        width = width.saturating_add(1);
    }
    width
}

/// Truncate an ANSI-colored string to `max_cols` visible cells, appending `…` and a reset code.
fn truncate_ansi(s: &str, max_cols: usize) -> String {
    if visible_width(s) <= max_cols {
        return s.to_owned();
    }
    let budget = max_cols.saturating_sub(1);
    let mut out = String::with_capacity(s.len());
    let mut shown = 0usize;
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            out.push(ch);
            if let Some(bracket) = chars.next() {
                out.push(bracket);
            }
            for seq_ch in chars.by_ref() {
                out.push(seq_ch);
                if (0x40..=0x7E).contains(&(seq_ch as u32)) {
                    break;
                }
            }
            continue;
        }
        if shown >= budget {
            break;
        }
        out.push(ch);
        shown = shown.saturating_add(1);
    }
    out.push_str(C_RESET);
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn strip_ansi(s: &str) -> String {
        crate::term::sanitize_cli_inline(s)
    }

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hrn-statusline-{prefix}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn renders_claude_payload_with_model_ctx_git_and_limits() {
        let repo = make_temp_dir("claude-git");
        let dot_git = repo.join(".git");
        std::fs::create_dir_all(&dot_git).ok();
        std::fs::write(dot_git.join("HEAD"), "ref: refs/heads/feat/statuslines\n").ok();

        let now = 1_764_500_000_i64;
        let payload = serde_json::json!({
            "model": {
                "id": "claude-opus-4-6",
                "display_name": "Claude Opus 4.6 (1M context)"
            },
            "context_window": {
                "used_percentage": 22.4,
                "context_window_size": 200_000,
                "current_usage": {
                    "input_tokens": 30_000,
                    "cache_read_input_tokens": 14_000,
                    "output_tokens": 800
                }
            },
            "workspace": {
                "current_dir": repo.to_string_lossy()
            },
            "rate_limits": {
                "five_hour": {
                    "used_percentage": 18.0,
                    "resets_at": now + 8_100
                },
                "seven_day": {
                    "used_percentage": 35.0,
                    "resets_at": now + 273_600
                }
            },
            "terminal_width": 120
        })
        .to_string();

        let rendered = render_statusline(&payload, "claude", now, None, None);
        let plain = strip_ansi(&rendered);
        assert_eq!(
            plain,
            "Opus 4.6 (1M) │ ctx 22% (44.8k/200k) │ feat/statuslines │ 5h 82% (2h15m) 7d 65% (3d4h)"
        );
        assert!(rendered.contains(C_CYAN));
        assert!(rendered.contains(C_GREEN));
        assert!(rendered.contains(C_PURPLE));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn parses_iso8601_and_millisecond_resets_at() {
        // 2026-11-30T10:00:00Z
        let now = parse_rfc3339_unix("2026-11-30T10:00:00Z").unwrap_or(0);
        assert!(now > 1_700_000_000);
        let plus_90m = parse_rfc3339_unix("2026-11-30T11:30:00Z").unwrap_or(0);
        assert_eq!(plus_90m - now, 5400);

        let plus_offset = parse_rfc3339_unix("2026-11-30T16:30:00+05:00").unwrap_or(0);
        assert_eq!(plus_offset - now, 5400);

        let payload = serde_json::json!({
            "model": "claude-sonnet-4-6-20260205",
            "context_window": { "used_percentage": 84.6 },
            "rate_limits": {
                "five_hour": {
                    "used_percentage": 90.0,
                    "resets_at": "2026-11-30T11:30:00Z"
                },
                "seven_day": {
                    "used_percentage": 62.0,
                    "resets_at": (now + 7200) * 1000
                }
            }
        })
        .to_string();

        let rendered = render_statusline(&payload, "claude", now, Some(120), None);
        let plain = strip_ansi(&rendered);
        assert!(plain.starts_with("Sonnet 4.6 │ ctx 85%"), "{plain}");
        assert!(plain.contains("5h 10% (1h30m)"), "{plain}");
        assert!(plain.contains("7d 38% (2h)"), "{plain}");
        assert!(rendered.contains(C_RED));
        assert!(rendered.contains(C_YELLOW));
    }

    #[test]
    fn renders_agy_quota_buckets_deterministically() {
        let payload = serde_json::json!({
            "model": { "id": "gemini-3.1-pro-preview" },
            "context_window": {
                "used_percentage": 55.0,
                "context_window_size": 1_000_000
            },
            "quota": {
                "claude": { "remaining_fraction": 0.85, "reset_in_seconds": 3600 },
                "gemini": { "remaining_fraction": 0.98, "reset_in_seconds": 15_360 },
                "disabled_bucket": { "remaining_fraction": 0.1, "disabled": true }
            }
        })
        .to_string();

        let rendered = render_statusline(&payload, "agy", 0, Some(120), None);
        let plain = strip_ansi(&rendered);
        assert_eq!(
            plain,
            "Gemini 3.1 Pro │ ctx 55% (550k/1M) │ gem 98% (4h16m) cld 85% (1h)"
        );
    }

    #[test]
    fn degrades_gracefully_for_narrow_widths_and_truncates_ansi_safely() {
        let repo = make_temp_dir("narrow");
        let dot_git = repo.join(".git");
        std::fs::create_dir_all(&dot_git).ok();
        std::fs::write(
            dot_git.join("HEAD"),
            "ref: refs/heads/feature/very-long-branch-name-for-narrow-pane\n",
        )
        .ok();

        let payload = serde_json::json!({
            "model": { "display_name": "Claude Opus 4.6 (1M context)" },
            "context_window": {
                "used_percentage": 30.0,
                "context_window_size": 200_000
            },
            "workspace": { "current_dir": repo.to_string_lossy() },
            "rate_limits": {
                "five_hour": { "used_percentage": 20.0, "resets_at": 10_000 },
                "seven_day": { "used_percentage": 40.0, "resets_at": 90_000 }
            }
        })
        .to_string();

        let mid = render_statusline(&payload, "claude", 1000, Some(62), None);
        assert!(
            visible_width(&mid) <= 60,
            "mid too wide: {}",
            strip_ansi(&mid)
        );

        let tight = render_statusline(&payload, "claude", 1000, Some(30), None);
        assert!(
            visible_width(&tight) <= 28,
            "tight too wide: {}",
            strip_ansi(&tight)
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn handles_detached_head_and_worktree_gitdir_pointer() {
        let root = make_temp_dir("worktree");
        let git_store = root.join("actual-gitdir");
        let wt_dir = root.join("wt-sub");
        let nested = wt_dir.join("src").join("nested");
        std::fs::create_dir_all(&git_store).ok();
        std::fs::create_dir_all(&nested).ok();
        std::fs::write(
            wt_dir.join(".git"),
            format!("gitdir: {}\n", git_store.display()),
        )
        .ok();
        std::fs::write(
            git_store.join("HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .ok();

        assert_eq!(read_git_branch(&nested).as_deref(), Some("@0123456"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_or_malformed_stdin_never_fails() {
        let dir = make_temp_dir("empty");
        assert_eq!(
            render_statusline("", "claude", 0, Some(100), Some(&dir)),
            ""
        );
        assert_eq!(
            render_statusline("{not json", "claude", 0, Some(100), Some(&dir)),
            ""
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

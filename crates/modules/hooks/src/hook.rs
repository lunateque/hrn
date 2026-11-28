//! The user-hook runner: a [`HarnessHook`] that discovers the user's hook sources (cached per
//! workspace with lightweight mtime fingerprinting), runs subprocess subscriptions plus the
//! optional native `hrn-mux` HTTP sink, and translates JSON decisions into verdicts, argument
//! revisions, and injected context.

use crate::config::Config;
pub(crate) use crate::decision::Decision;
use crate::decision::interpret;
use crate::discover::{self, DiscoveryFingerprint, HookExecutable, SettingsCommand};
use crate::mux::{MuxSink, MuxSinkConfig};
use crate::run;
use hrn_kernel::serde_json::{Value, json};
use hrn_kernel::{
    BoxFuture, CancelFlag, HarnessHook, HookEvent, HookVerdict, HrnError, Result, ToolContext,
    ToolOutput,
};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// One live subscription: a source (file or command) answering one event.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// A discovered executable: run directly with JSON on stdin.
    File(PathBuf),
    /// A configured command: run resolved like a shell would (or through the shell itself).
    Command(String),
}

pub(crate) struct Sub {
    pub label: String,
    pub source: Source,
    pub matcher: Option<String>,
    pub timeout: Option<u64>,
}

/// Cached directory/settings discovery result for one workspace `cwd`.
struct CachedDiscovery {
    fingerprint: DiscoveryFingerprint,
    executables: Vec<HookExecutable>,
    claude_settings: Vec<SettingsCommand>,
}

/// The last argument revision each tool name received (so the model replaying the rewritten call
/// is not blocked again by a hook that always rewrites).
type Revisions = Mutex<Vec<(String, Value)>>;

/// A [`HarnessHook`] over the user's hook sources and optional native HTTP mux sink.
#[derive(Clone)]
pub(crate) struct UserHookRunner {
    config: Arc<Config>,
    home: Option<PathBuf>,
    revisions: Arc<Revisions>,
    cache: Arc<Mutex<HashMap<PathBuf, CachedDiscovery>>>,
    mux: Option<Arc<MuxSink>>,
    #[cfg(test)]
    discovery_scans: Arc<AtomicUsize>,
}

impl UserHookRunner {
    pub(crate) fn new(config: Arc<Config>, home: Option<PathBuf>) -> Self {
        let mux = MuxSinkConfig::from_env()
            .and_then(|cfg| MuxSink::new(cfg, config.max_output_bytes))
            .map(Arc::new);
        Self::with_mux(config, home, mux)
    }

    #[cfg(test)]
    pub(crate) fn with_mux_config(
        config: Arc<Config>,
        home: Option<PathBuf>,
        mux_cfg: Option<MuxSinkConfig>,
    ) -> Self {
        let mux = mux_cfg
            .and_then(|cfg| MuxSink::new(cfg, config.max_output_bytes))
            .map(Arc::new);
        Self::with_mux(config, home, mux)
    }

    fn with_mux(config: Arc<Config>, home: Option<PathBuf>, mux: Option<Arc<MuxSink>>) -> Self {
        Self {
            config,
            home,
            revisions: Arc::new(Mutex::new(Vec::new())),
            cache: Arc::new(Mutex::new(HashMap::new())),
            mux,
            #[cfg(test)]
            discovery_scans: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Clear all cached directory discoveries so the next event forces a fresh scan.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "invalidation helper exposed for cache management")
    )]
    pub(crate) fn invalidate_cache(&self) {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Label of the active native `hrn-mux` HTTP sink, when configured.
    pub(crate) fn mux_label(&self) -> Option<String> {
        self.mux.as_ref().map(|sink| sink.label())
    }

    fn discovered_for(&self, cwd: &Path) -> (Vec<HookExecutable>, Vec<SettingsCommand>) {
        let fingerprint = discover::discovery_fingerprint(
            self.home.as_deref(),
            cwd,
            self.config.discover_claude_settings,
        );
        {
            let guard = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = guard.get(cwd)
                && entry.fingerprint == fingerprint
            {
                return (entry.executables.clone(), entry.claude_settings.clone());
            }
        }
        let executables = discover::discover_hook_executables(self.home.as_deref(), cwd);
        let claude_settings = if self.config.discover_claude_settings {
            discover::discover_claude_settings(self.home.as_deref(), cwd)
        } else {
            Vec::new()
        };
        #[cfg(test)]
        self.discovery_scans.fetch_add(1, Ordering::SeqCst);
        let mut guard = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(
            cwd.to_path_buf(),
            CachedDiscovery {
                fingerprint,
                executables: executables.clone(),
                claude_settings: claude_settings.clone(),
            },
        );
        (executables, claude_settings)
    }

    /// Everything subscribed to `event`, in execution order: layer files, config commands,
    /// `--hook` paths/commands, settings files. Cached per `cwd` using directory/settings mtime
    /// fingerprinting so hot tool loops avoid rescanning disk on every call.
    pub(crate) fn subs(&self, cwd: &Path, event: &str) -> Vec<Sub> {
        let (executables, claude_settings) = self.discovered_for(cwd);
        let mut subs: Vec<Sub> = Vec::new();
        for found in executables {
            subs.push(Sub {
                label: format!("{} ({})", found.path.display(), found.layer),
                source: Source::File(found.path),
                matcher: None,
                timeout: None,
            });
        }
        for command in self.config.events.get(event).into_iter().flatten() {
            subs.push(Sub {
                label: command.clone(),
                source: Source::Command(command.clone()),
                matcher: None,
                timeout: None,
            });
        }
        for raw in &self.config.extra {
            subs.push(Sub {
                label: raw.clone(),
                source: extra_source(raw, cwd),
                matcher: None,
                timeout: None,
            });
        }
        for entry in claude_settings {
            let SettingsCommand {
                event: name,
                matcher,
                command,
                timeout_secs,
            } = entry;
            if name != event {
                continue;
            }
            subs.push(Sub {
                label: command.clone(),
                source: Source::Command(command),
                matcher,
                timeout: timeout_secs,
            });
        }
        subs
    }

    /// `(event, subscriber count)` for every event this runner serves (`hooks://`).
    pub(crate) fn inventory(&self, cwd: &Path) -> Vec<(String, usize)> {
        let mux_count = usize::from(self.mux.is_some());
        crate::config::EVENTS
            .iter()
            .map(|event| (event.to_string(), self.subs(cwd, event).len() + mux_count))
            .collect()
    }

    /// Run one subscription with `payload`; its stdout decision (or exit code) becomes a
    /// [`Decision`]. A spawn failure is an `Err` the caller renders per event.
    async fn one(
        &self,
        sub: &Sub,
        cwd: &Path,
        payload: &Value,
        cancel: &CancelFlag,
    ) -> Result<Decision> {
        let timeout = Duration::from_secs(sub.timeout.unwrap_or(self.config.timeout_secs).max(1));
        let stdin = payload.to_string();
        let result = match &sub.source {
            Source::File(path) => {
                run::run_json(path, &[], cwd, &stdin, timeout, Some(cancel)).await?
            }
            Source::Command(command) => {
                let (program, args) = split_command(command, cwd);
                run::run_json(&program, &args, cwd, &stdin, timeout, Some(cancel)).await?
            }
        };
        if result.timed_out {
            return Ok(Decision::Block(format!(
                "timed out after {}s",
                timeout.as_secs()
            )));
        }
        let stdout = if result.stdout.len() > self.config.max_output_bytes {
            let cut = result
                .stdout
                .floor_char_boundary(self.config.max_output_bytes);
            result.stdout[..cut].to_owned()
        } else {
            result.stdout
        };
        Ok(interpret(result.code, &stdout, &result.stderr))
    }

    /// The `event` subscriptions whose matcher accepts `tool_name`.
    fn tool_subs(&self, cwd: &Path, event: &str, tool_name: &str) -> Vec<Sub> {
        self.subs(cwd, event)
            .into_iter()
            .filter(|sub| matcher_allows(sub, tool_name))
            .collect()
    }

    /// Whether `tool_name`'s arguments are a revision a hook already accepted.
    fn is_revised(&self, tool_name: &str, args: &Value) -> bool {
        let guard = self
            .revisions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .iter()
            .any(|(name, value)| name == tool_name && value == args)
    }

    fn remember_revision(&self, tool_name: &str, args: &Value) {
        let mut guard = self
            .revisions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|(name, _)| name != tool_name);
        guard.push((tool_name.to_owned(), args.clone()));
    }
}

/// Resolve a `--hook` / `[hooks] extra` entry: if the full string names an existing file
/// (absolute or relative to `cwd`), execute that file directly so bare paths with spaces keep
/// working; otherwise treat it as a command string with optional arguments.
pub(crate) fn extra_source(raw: &str, cwd: &Path) -> Source {
    let direct = Path::new(raw);
    if direct.is_file() {
        return Source::File(direct.to_path_buf());
    }
    if !direct.is_absolute() {
        let joined = cwd.join(direct);
        if joined.is_file() {
            return Source::File(joined);
        }
    }
    Source::Command(raw.to_owned())
}

/// Does a subscription's matcher (Claude-style tool-name pattern, `|`-separated) allow
/// `tool_name`?
fn matcher_allows(sub: &Sub, tool_name: &str) -> bool {
    let Some(pattern) = sub.matcher.as_deref() else {
        return true;
    };
    if pattern.is_empty() || pattern == "*" || pattern == ".*" {
        return true;
    }
    // The kernel has no regex crate; Claude matchers are tool-name lists in practice.
    pattern
        .split('|')
        .any(|part| part.eq_ignore_ascii_case(tool_name) || tool_name.contains(part))
}

/// Split a command string into argv tokens respecting single and double quotes. Returns `None`
/// on an unclosed quote so the caller delegates to the shell.
fn split_quoted_words(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for ch in command.chars() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
                in_word = true;
            }
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                in_word = true;
            }
            None if ch.is_ascii_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            Some(_) | None => {
                current.push(ch);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_word {
        words.push(current);
    }
    Some(words)
}

/// Split a command into program + arguments, resolving the program the way the `bash` tool does
/// (`PATHEXT` on Windows). A command with shell syntax, or whose program does not resolve, runs
/// through the same POSIX shell instead.
fn split_command(command: &str, cwd: &Path) -> (PathBuf, Vec<String>) {
    let through_shell = || match hrn_edge_proc::resolve_shell() {
        Ok(shell) => (PathBuf::from(&shell.program), shell.command_args(command)),
        Err(_) => (
            PathBuf::from("sh"),
            vec!["-c".to_owned(), command.to_owned()],
        ),
    };
    if command.contains(['|', '&', ';', '$', '`', '>', '<']) {
        return through_shell();
    }
    let Some(words) = split_quoted_words(command) else {
        return through_shell();
    };
    let mut parts = words.into_iter();
    let Some(program) = parts.next() else {
        return through_shell();
    };
    let resolved = hrn_edge_proc::resolve_program(&program, cwd);
    if !resolved.exists() {
        return through_shell();
    }
    (resolved, parts.collect())
}

/// The shared stdin envelope: event, session and workspace.
fn envelope(event: &str, session_id: &str, cwd: &Path) -> Value {
    json!({
        "hook_event_name": event,
        "session_id": session_id,
        "cwd": cwd.to_string_lossy(),
    })
}

fn with(mut payload: Value, key: &str, value: Value) -> Value {
    if let Some(map) = payload.as_object_mut() {
        map.insert(key.to_owned(), value);
    }
    payload
}

impl HarnessHook for UserHookRunner {
    fn inherit_in_subagent(&self) -> bool {
        self.config.subagents
    }

    fn before_tool(
        &self,
        ctx: &ToolContext,
        tool_name: &str,
        arguments: &Value,
    ) -> BoxFuture<Result<HookVerdict>> {
        let runner = self.clone();
        let cwd = ctx.cwd.clone();
        let session_id = ctx.session_id.clone();
        let cancel = ctx.cancel.clone();
        let tool_name = tool_name.to_owned();
        let arguments = arguments.clone();
        Box::pin(async move {
            let subs = runner.tool_subs(&cwd, "pre_tool", &tool_name);
            if subs.is_empty() && runner.mux.is_none() {
                return Ok(HookVerdict::Continue);
            }
            // A call carrying the arguments a hook just produced runs without re-asking.
            let revised = runner.is_revised(&tool_name, &arguments);
            let mut args = arguments.clone();
            let mut contexts: Vec<String> = Vec::new();
            for sub in subs {
                let payload = with(
                    with(
                        envelope("pre_tool", &session_id, &cwd),
                        "tool_name",
                        Value::String(tool_name.clone()),
                    ),
                    "tool_input",
                    args.clone(),
                );
                let decision = match runner.one(&sub, &cwd, &payload, &cancel).await {
                    Ok(decision) => decision,
                    Err(HrnError::Cancelled) => return Err(HrnError::Cancelled),
                    Err(err) => {
                        contexts.push(format!("hook `{}` failed: {err}", sub.label));
                        continue;
                    }
                };
                if let Some(short_circuit) = apply_pre_decision(
                    &runner,
                    &sub.label,
                    &tool_name,
                    revised,
                    decision,
                    &mut args,
                    &mut contexts,
                ) {
                    return Ok(short_circuit);
                }
            }
            if let Some(mux) = &runner.mux {
                let decision = mux
                    .post_event(
                        "pre_tool",
                        &session_id,
                        Some(&tool_name),
                        &cwd,
                        json!({"tool_input": args}),
                        Some(&cancel),
                    )
                    .await;
                if let Some(short_circuit) = apply_pre_decision(
                    &runner,
                    &mux.label(),
                    &tool_name,
                    revised,
                    decision,
                    &mut args,
                    &mut contexts,
                ) {
                    return Ok(short_circuit);
                }
            }
            let context = (!contexts.is_empty()).then(|| contexts.join("\n\n"));
            if args != arguments {
                Ok(HookVerdict::Revise {
                    arguments: Some(args),
                    context,
                })
            } else if let Some(context) = context {
                Ok(HookVerdict::Revise {
                    arguments: None,
                    context: Some(context),
                })
            } else {
                Ok(HookVerdict::Continue)
            }
        })
    }

    fn after_tool(
        &self,
        ctx: &ToolContext,
        tool_name: &str,
        arguments: &Value,
        output: ToolOutput,
    ) -> BoxFuture<Result<ToolOutput>> {
        let runner = self.clone();
        let subs = runner.tool_subs(&ctx.cwd, "post_tool", tool_name);
        let session_id = ctx.session_id.clone();
        let cwd = ctx.cwd.clone();
        let cancel = ctx.cancel.clone();
        let tool_name = tool_name.to_owned();
        let arguments = arguments.clone();
        Box::pin(async move {
            if subs.is_empty() && runner.mux.is_none() {
                return Ok(output);
            }
            let mut output = output;
            for sub in subs {
                let payload = with(
                    with(
                        with(
                            envelope("post_tool", &session_id, &cwd),
                            "tool_name",
                            Value::String(tool_name.clone()),
                        ),
                        "tool_input",
                        arguments.clone(),
                    ),
                    "tool_output",
                    json!({"content": output.content, "is_error": output.is_error}),
                );
                match runner.one(&sub, &cwd, &payload, &cancel).await {
                    Ok(decision) => apply_post_decision(&sub.label, decision, &mut output),
                    Err(HrnError::Cancelled) => return Err(HrnError::Cancelled),
                    Err(err) => {
                        let _ = write!(
                            output.content,
                            "\n\n[user hook `{}` failed: {err}]",
                            sub.label
                        );
                    }
                }
            }
            if let Some(mux) = &runner.mux {
                let decision = mux
                    .post_event(
                        "post_tool",
                        &session_id,
                        Some(&tool_name),
                        &cwd,
                        json!({
                            "tool_input": arguments,
                            "tool_output": {"content": output.content, "is_error": output.is_error},
                        }),
                        Some(&cancel),
                    )
                    .await;
                apply_post_decision(&mux.label(), decision, &mut output);
            }
            Ok(output)
        })
    }

    fn on_event(&self, event: &HookEvent) -> BoxFuture<Result<Option<String>>> {
        let (name, session_id, cwd, extra) = match event {
            HookEvent::SessionStart { session_id, cwd } => (
                "session_start",
                session_id.clone(),
                cwd.clone(),
                json!({"source": "startup"}),
            ),
            HookEvent::UserPrompt {
                session_id,
                cwd,
                prompt,
            } => (
                "user_prompt",
                session_id.clone(),
                cwd.clone(),
                json!({"prompt": prompt}),
            ),
            HookEvent::TurnEnd {
                session_id,
                cwd,
                final_text,
                error,
            } => (
                "turn_end",
                session_id.clone(),
                cwd.clone(),
                json!({"final_text": final_text, "error": error}),
            ),
        };
        let runner = self.clone();
        Box::pin(async move {
            let mut contexts: Vec<String> = Vec::new();
            for sub in runner.subs(&cwd, name) {
                let payload = with(envelope(name, &session_id, &cwd), "event", extra.clone());
                match runner.one(&sub, &cwd, &payload, &CancelFlag::new()).await {
                    Ok(Decision::Block(reason)) => {
                        // omp's default for these events is to stop the turn.
                        return Err(HrnError::Tool(format!(
                            "user hook `{}` stopped the turn: {reason}",
                            sub.label
                        )));
                    }
                    Ok(Decision::Proceed { context, .. }) => {
                        if let Some(text) = context {
                            contexts.push(text);
                        }
                    }
                    Err(HrnError::Cancelled) => return Err(HrnError::Cancelled),
                    Err(err) => contexts.push(format!("hook `{}` failed: {err}", sub.label)),
                }
            }
            if let Some(mux) = &runner.mux {
                let decision = mux
                    .post_event(name, &session_id, None, &cwd, extra, None)
                    .await;
                match decision {
                    Decision::Block(reason) => {
                        return Err(HrnError::Tool(format!(
                            "user hook `{}` stopped the turn: {reason}",
                            mux.label()
                        )));
                    }
                    Decision::Proceed { context, .. } => {
                        if let Some(text) = context {
                            contexts.push(text);
                        }
                    }
                }
            }
            Ok(if contexts.is_empty() {
                None
            } else {
                Some(contexts.join("\n\n"))
            })
        })
    }
}

fn apply_pre_decision(
    runner: &UserHookRunner,
    label: &str,
    tool_name: &str,
    revised: bool,
    decision: Decision,
    args: &mut Value,
    contexts: &mut Vec<String>,
) -> Option<HookVerdict> {
    match decision {
        Decision::Block(reason) if !revised => Some(HookVerdict::ShortCircuit(ToolOutput::err(
            format!("blocked by user hook `{label}`: {reason}"),
        ))),
        Decision::Block(reason) => {
            contexts.push(format!(
                "user hook `{label}` also blocked the rewritten call: {reason}"
            ));
            None
        }
        Decision::Proceed {
            arguments: Some(next),
            context,
        } => {
            if next != *args {
                runner.remember_revision(tool_name, &next);
                *args = next;
            }
            if let Some(text) = context {
                contexts.push(text);
            }
            None
        }
        Decision::Proceed { context, .. } => {
            if let Some(text) = context {
                contexts.push(text);
            }
            None
        }
    }
}

fn apply_post_decision(label: &str, decision: Decision, output: &mut ToolOutput) {
    match decision {
        Decision::Block(reason) => {
            output.content = format!("post-tool hook `{label}` rejected the result: {reason}");
            output.is_error = true;
        }
        Decision::Proceed { context, .. } => {
            if let Some(text) = context.filter(|t| !t.trim().is_empty()) {
                output.content.push_str("\n\n<hook-context>\n");
                output.content.push_str(text.trim());
                output.content.push_str("\n</hook-context>");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omp_and_claude_shapes_become_the_same_decisions() {
        // omp: blocked + reason.
        match interpret(Some(0), r#"{"blocked":"true","reason":"no rm -rf"}"#, "") {
            Decision::Block(reason) => assert_eq!(reason, "no rm -rf"),
            Decision::Proceed { .. } => panic!("expected a block"),
        }
        // Claude: permissionDecision allow + updatedInput rewrite.
        let decision = interpret(
            Some(0),
            r#"{"hookSpecificOutput":{"permissionDecision":"allow","updatedInput":{"command":"ls"},"additionalContext":"prefer ls"}}"#,
            "",
        );
        match decision {
            Decision::Block(_) => panic!("updatedInput accompanies a decision, not a block"),
            Decision::Proceed { arguments, context } => {
                assert_eq!(arguments, Some(json!({"command": "ls"})));
                assert_eq!(context.as_deref(), Some("prefer ls"));
            }
        }
        // Claude's deny blocks the call.
        assert!(matches!(
            interpret(
                Some(0),
                r#"{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"nope"}}"#,
                "",
            ),
            Decision::Block(reason) if reason == "nope"
        ));
        // stdout `decision: "block"` blocks with stderr as the reason.
        assert!(matches!(
            interpret(Some(0), r#"{"decision":"block"}"#, "stderr says why"),
            Decision::Block(reason) if reason == "stderr says why"
        ));
        // Exit code 2 is Claude's block signal.
        assert!(matches!(
            interpret(Some(2), "", "refused"),
            Decision::Block(reason) if reason == "refused"
        ));
        // Plain text / empty stdout proceeds: a chatty hook must not stall the session.
        assert!(matches!(
            interpret(Some(0), "hello", ""),
            Decision::Proceed {
                arguments: None,
                context: None
            }
        ));
        // Claude's exit-1: a failed non-blocking hook's stderr still reaches the model.
        match interpret(Some(1), "", "traceback here") {
            Decision::Proceed {
                context: Some(text),
                ..
            } => assert!(text.contains("traceback here"), "{text}"),
            Decision::Proceed { .. } => panic!("exit-1 stderr must not be swallowed"),
            Decision::Block(_) => panic!("exit 1 is not a block"),
        }
        // `args` (the hrn shape) rewrites too.
        assert!(matches!(
            interpret(Some(0), r#"{"args":{"command":"echo ok"}}"#, ""),
            Decision::Proceed { arguments: Some(next), .. } if next == json!({"command":"echo ok"})
        ));
    }

    #[test]
    fn matchers_filter_by_tool_name() {
        let sub = |matcher: Option<&str>| Sub {
            label: "x".into(),
            source: Source::Command("x".into()),
            matcher: matcher.map(str::to_owned),
            timeout: None,
        };
        assert!(matcher_allows(&sub(None), "bash"));
        assert!(matcher_allows(&sub(Some("*")), "bash"));
        assert!(matcher_allows(&sub(Some("Bash|write")), "bash"));
        assert!(!matcher_allows(&sub(Some("write")), "bash"));
    }

    #[test]
    fn split_quoted_words_unquotes_windows_hook_paths() {
        let cmd =
            r#"powershell -NoProfile -File "C:\Users\alice\.claude\hooks\my script.ps1" session"#;
        let words = split_quoted_words(cmd).expect("balanced quotes");
        assert_eq!(
            words,
            vec![
                "powershell",
                "-NoProfile",
                "-File",
                r"C:\Users\alice\.claude\hooks\my script.ps1",
                "session",
            ]
        );
        assert!(split_quoted_words(r#"powershell -File "unclosed"#).is_none());
    }

    fn test_config() -> Config {
        Config {
            enabled: true,
            timeout_secs: 5,
            max_output_bytes: 65536,
            discover_tools: false,
            discover_claude_settings: false,
            subagents: false,
            events: std::collections::BTreeMap::new(),
            extra: Vec::new(),
        }
    }

    #[test]
    fn extra_hook_supports_bare_paths_with_spaces_and_commands_with_args() {
        let root = std::env::temp_dir().join(format!("hrn-hook-extra-{}", std::process::id()));
        let spaced_dir = root.join("dir with spaces");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&spaced_dir).expect("mkdir");
        let abs_script = spaced_dir.join("my hook.sh");
        std::fs::write(&abs_script, "#!/bin/sh\n").expect("write");

        let abs_str = abs_script.to_string_lossy().into_owned();
        assert_eq!(
            extra_source(&abs_str, &root),
            Source::File(abs_script.clone())
        );
        assert_eq!(
            extra_source("dir with spaces/my hook.sh", &root),
            Source::File(abs_script)
        );

        let cmd = r#"python script.py --flag "two words""#;
        assert_eq!(extra_source(cmd, &root), Source::Command(cmd.to_owned()));
        let words = split_quoted_words(cmd).expect("split");
        assert_eq!(words, vec!["python", "script.py", "--flag", "two words"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn discovery_is_cached_per_cwd_and_refreshes_on_invalidation_or_fs_change() {
        let root = std::env::temp_dir().join(format!("hrn-hook-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("mkdir");
        let home = root.join("empty-home");

        let mut cfg = test_config();
        cfg.discover_claude_settings = true;
        let runner = UserHookRunner::with_mux_config(Arc::new(cfg), Some(home), None);

        // Hot-loop repeated lookups hit the cache and scan disk only once.
        assert!(runner.subs(&root, "pre_tool").is_empty());
        assert!(runner.subs(&root, "post_tool").is_empty());
        assert!(runner.subs(&root, "pre_tool").is_empty());
        assert_eq!(runner.discovery_scans.load(Ordering::SeqCst), 1);

        // Explicit invalidation forces a rescan.
        runner.invalidate_cache();
        assert!(runner.subs(&root, "pre_tool").is_empty());
        assert_eq!(runner.discovery_scans.load(Ordering::SeqCst), 2);

        // Creating `.harness/hooks` and a runnable hook changes the dir fingerprint and refreshes
        // automatically without manual invalidation.
        let hooks_dir = root.join(".harness").join("hooks");
        std::fs::create_dir_all(&hooks_dir).expect("hooks dir");
        #[cfg(unix)]
        let script = hooks_dir.join("check.sh");
        #[cfg(not(unix))]
        let script = hooks_dir.join("check.cmd");
        std::fs::write(&script, "echo ok\n").expect("write hook");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }

        let found = runner.subs(&root, "pre_tool");
        assert_eq!(found.len(), 1);
        assert_eq!(runner.discovery_scans.load(Ordering::SeqCst), 3);
        // Subsequent call hits the refreshed cache.
        assert_eq!(runner.subs(&root, "pre_tool").len(), 1);
        assert_eq!(runner.discovery_scans.load(Ordering::SeqCst), 3);

        // Writing `settings.json` changes the settings fingerprint and refreshes automatically.
        std::fs::write(
            root.join(".harness").join("settings.json"),
            r#"{"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":"echo hi"}]}]}}"#,
        )
        .expect("settings");
        let with_settings = runner.subs(&root, "pre_tool");
        assert_eq!(with_settings.len(), 2);
        assert_eq!(runner.discovery_scans.load(Ordering::SeqCst), 4);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn user_hook_runner_excludes_subagents_by_default_and_respects_opt_in() {
        let default_runner = UserHookRunner::with_mux_config(Arc::new(test_config()), None, None);
        assert!(!default_runner.inherit_in_subagent());

        let mut opt_in = test_config();
        opt_in.subagents = true;
        let opt_in_runner = UserHookRunner::with_mux_config(Arc::new(opt_in), None, None);
        assert!(opt_in_runner.inherit_in_subagent());
    }
}

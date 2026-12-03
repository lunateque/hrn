//! Native zero-subprocess HTTP hook sink for `hrn-mux`.
//!
//! Automatically activates only for top-level `hrn` driver panes inside `hrn-mux`, when
//! `HRN_MUX_NATIVE_HOOKS=1` (and `HRN_MUX_DRIVER=hrn` if set) alongside `HRN_MUX_URL`,
//! `HRN_TAB_ID`, and `HRN_TAB_TOKEN` are set and non-empty. Child tools/subprocesses spawned by
//! agents never inherit `HRN_MUX_NATIVE_HOOKS`, preventing nested `hrn exec` / MCP invocations from
//! polluting the owning tab's `cli_session_id` or status. Posts compact JSON lifecycle payloads
//! directly over `hrn-edge-http` to `{HRN_MUX_URL}/v1/tabs/{HRN_TAB_ID}/hooks` with a short timeout
//! and strict fail-open semantics so an unreachable or slow mux daemon never blocks agent execution.

use crate::decision::{Decision, interpret};
use hrn_edge_http::HttpClient;
use hrn_edge_rt::tokio;
use hrn_kernel::CancelFlag;
use hrn_kernel::serde_json::{self, Value, json};
use std::path::Path;
use std::time::Duration;

/// Environment variable naming the local `hrn-mux` HTTP base URL (e.g. `http://127.0.0.1:4321`).
pub(crate) const ENV_MUX_URL: &str = "HRN_MUX_URL";
/// Environment variable naming the tab identifier inside `hrn-mux`.
pub(crate) const ENV_TAB_ID: &str = "HRN_TAB_ID";
/// Environment variable carrying the bearer authentication token for this tab.
pub(crate) const ENV_TAB_TOKEN: &str = "HRN_TAB_TOKEN";
/// Explicit opt-in set ONLY on top-level `driver = hrn` panes (never on `agy`/`claude`/`codex`/
/// `shell` panes, and stripped from child shell/tool subprocesses).
pub(crate) const ENV_NATIVE_HOOKS: &str = "HRN_MUX_NATIVE_HOOKS";
/// Driver name exported by `hrn-mux` for the owning pane (`hrn`, `claude`, `codex`, `agy`, `shell`).
pub(crate) const ENV_MUX_DRIVER: &str = "HRN_MUX_DRIVER";
/// Short wall-clock ceiling so a stalled mux daemon never delays tool execution noticeably.
pub(crate) const DEFAULT_MUX_TIMEOUT: Duration = Duration::from_millis(1500);

/// Configuration for [`MuxSink`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MuxSinkConfig {
    pub(crate) base_url: String,
    pub(crate) tab_id: String,
    pub(crate) token: String,
    pub(crate) timeout: Duration,
}

impl MuxSinkConfig {
    /// Load mux sink configuration from the current process environment.
    ///
    /// Returns `None` unless `HRN_MUX_NATIVE_HOOKS=1` (with `HRN_MUX_DRIVER=hrn` when present)
    /// and `HRN_MUX_URL`, `HRN_TAB_ID`, and `HRN_TAB_TOKEN` are all present and non-empty.
    pub(crate) fn from_env() -> Option<Self> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    pub(crate) fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let non_empty = |key: &str| {
            lookup(key)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        if non_empty(ENV_NATIVE_HOOKS).as_deref() != Some("1") {
            return None;
        }
        if let Some(driver) = non_empty(ENV_MUX_DRIVER)
            && !driver.eq_ignore_ascii_case("hrn")
        {
            return None;
        }
        Some(Self {
            base_url: non_empty(ENV_MUX_URL)?,
            tab_id: non_empty(ENV_TAB_ID)?,
            token: non_empty(ENV_TAB_TOKEN)?,
            timeout: DEFAULT_MUX_TIMEOUT,
        })
    }

    pub(crate) fn endpoint(&self) -> String {
        format!(
            "{}/v1/tabs/{}/hooks",
            self.base_url.trim_end_matches('/'),
            self.tab_id
        )
    }
}

/// In-process HTTP hook sink posting lifecycle events to `hrn-mux`.
pub(crate) struct MuxSink {
    endpoint: String,
    tab_id: String,
    auth_header: String,
    timeout: Duration,
    max_output_bytes: usize,
    client: HttpClient,
}

impl MuxSink {
    /// Build a sink backed by a reusable loopback-capable [`HttpClient`].
    ///
    /// Returns `None` if client initialization fails (fail-open).
    pub(crate) fn new(config: MuxSinkConfig, max_output_bytes: usize) -> Option<Self> {
        let client = HttpClient::new().ok()?;
        let endpoint = config.endpoint();
        Some(Self {
            endpoint,
            tab_id: config.tab_id,
            auth_header: format!("Bearer {}", config.token),
            timeout: config.timeout,
            max_output_bytes,
            client,
        })
    }

    /// Human-readable label shown in `hooks://` and decision messages.
    pub(crate) fn label(&self) -> String {
        format!("mux ({})", self.endpoint)
    }

    /// POST one hook event to the configured mux endpoint.
    ///
    /// Strictly fail-open: transport errors, timeouts, non-200 responses, empty bodies, and
    /// non-JSON bodies all collapse to `Decision::Proceed { arguments: None, context: None }`.
    /// When HTTP 200 returns a valid JSON decision payload, it is decoded with the shared hook
    /// decision interpreter.
    pub(crate) async fn post_event(
        &self,
        event: &str,
        session_id: &str,
        tool: Option<&str>,
        cwd: &Path,
        data: Value,
        cancel: Option<&CancelFlag>,
    ) -> Decision {
        let proceed = || Decision::Proceed {
            arguments: None,
            context: None,
        };
        let payload = json!({
            "tab_id": self.tab_id,
            "event": event,
            "session_id": session_id,
            "tool": tool,
            "cwd": cwd.to_string_lossy(),
            "data": data,
        });
        let Ok(body) = serde_json::to_vec(&payload) else {
            return proceed();
        };
        let headers = [
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("Authorization".to_owned(), self.auth_header.clone()),
            ("X-Hrn-Tab-Id".to_owned(), self.tab_id.clone()),
        ];
        let request = self
            .client
            .post_bytes(&self.endpoint, &headers, body, self.timeout);
        let response = if let Some(cancel) = cancel {
            tokio::select! {
                res = request => res,
                () = cancel.cancelled() => return proceed(),
            }
        } else {
            request.await
        };
        let Ok(resp) = response else {
            return proceed();
        };
        if resp.status_code() != 200 {
            return proceed();
        }
        let text = resp.text();
        let trimmed = if text.len() > self.max_output_bytes {
            let cut = text.floor_char_boundary(self.max_output_bytes);
            text.get(..cut).unwrap_or_default().trim()
        } else {
            text.trim()
        };
        if trimmed.is_empty() {
            return proceed();
        }
        // Only interpret valid JSON objects; plain text or malformed JSON fails open cleanly.
        let Ok(Value::Object(_)) = serde_json::from_str::<Value>(trimmed) else {
            return proceed();
        };
        interpret(Some(0), trimmed, "")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::hook::UserHookRunner;
    use hrn_kernel::{HarnessHook, HookEvent, HookVerdict, ToolOutput};
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Debug, Default)]
    struct CapturedRequest {
        request_line: String,
        headers: BTreeMap<String, String>,
        body: String,
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> CapturedRequest {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            let n = stream.read(&mut tmp).await.expect("read");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let end = pos + 4;
                header_end = Some(end);
                let head = String::from_utf8_lossy(&buf[..pos]);
                for line in head.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            if let Some(end) = header_end
                && buf.len() >= end + content_len
            {
                break;
            }
        }
        let end = header_end.expect("http headers");
        let head = String::from_utf8_lossy(&buf[..end - 4]);
        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or_default().to_owned();
        let mut headers = BTreeMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        let body = String::from_utf8_lossy(&buf[end..end + content_len]).into_owned();
        CapturedRequest {
            request_line,
            headers,
            body,
        }
    }

    fn base_config() -> Arc<Config> {
        Arc::new(Config {
            enabled: true,
            timeout_secs: 5,
            max_output_bytes: 65536,
            discover_tools: false,
            discover_claude_settings: false,
            subagents: false,
            events: BTreeMap::new(),
            extra: Vec::new(),
        })
    }

    #[test]
    fn mux_config_requires_native_opt_in_hrn_driver_and_credentials() {
        let lookup = |entries: &[(&str, &str)]| {
            let map: BTreeMap<String, String> = entries
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            MuxSinkConfig::from_lookup(move |k| map.get(k).cloned())
        };
        assert!(lookup(&[]).is_none());
        assert!(lookup(&[(ENV_MUX_URL, "http://127.0.0.1:9999")]).is_none());
        // Missing HRN_MUX_NATIVE_HOOKS=1 must stay disabled (e.g. child `hrn exec` inside AGY tab).
        assert!(
            lookup(&[
                (ENV_MUX_URL, "http://127.0.0.1:9999"),
                (ENV_TAB_ID, "tab-1"),
                (ENV_TAB_TOKEN, "tok-xyz"),
                (ENV_MUX_DRIVER, "agy"),
            ])
            .is_none()
        );
        // Non-hrn driver must be rejected even if HRN_MUX_NATIVE_HOOKS=1 somehow leaked.
        assert!(
            lookup(&[
                (ENV_MUX_URL, "http://127.0.0.1:9999"),
                (ENV_TAB_ID, "tab-1"),
                (ENV_TAB_TOKEN, "tok-xyz"),
                (ENV_NATIVE_HOOKS, "1"),
                (ENV_MUX_DRIVER, "agy"),
            ])
            .is_none()
        );
        assert!(
            lookup(&[
                (ENV_MUX_URL, "http://127.0.0.1:9999"),
                (ENV_TAB_ID, "tab-1"),
                (ENV_TAB_TOKEN, "   "),
                (ENV_NATIVE_HOOKS, "1"),
                (ENV_MUX_DRIVER, "hrn"),
            ])
            .is_none()
        );
        let cfg = lookup(&[
            (ENV_MUX_URL, " http://127.0.0.1:9999/ "),
            (ENV_TAB_ID, "tab-1"),
            (ENV_TAB_TOKEN, "tok-xyz"),
            (ENV_NATIVE_HOOKS, "1"),
            (ENV_MUX_DRIVER, "hrn"),
        ])
        .expect("complete config");
        assert_eq!(cfg.endpoint(), "http://127.0.0.1:9999/v1/tabs/tab-1/hooks");
    }

    #[tokio::test]
    async fn mux_sink_posts_json_with_exact_headers_and_handles_decisions() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let captured: Arc<Mutex<Vec<CapturedRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_srv = Arc::clone(&captured);

        let server = tokio::spawn(async move {
            let replies = [
                r#"{"hookSpecificOutput":{"additionalContext":"mux-note"}}"#,
                r#"{"ok":true}"#,
                r#"{"decision":"block","reason":"mux-policy"}"#,
            ];
            for body in replies {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let req = read_http_request(&mut stream).await;
                captured_srv.lock().expect("lock").push(req);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).await.expect("write");
            }
        });

        let mux_cfg = MuxSinkConfig {
            base_url: format!("http://{addr}"),
            tab_id: "tab-42".to_owned(),
            token: "secret-tok".to_owned(),
            timeout: Duration::from_secs(2),
        };
        let home = std::env::temp_dir().join(format!("hrn-mux-empty-home-{}", std::process::id()));
        let ws = std::env::temp_dir().join(format!("hrn-mux-ws-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&ws);
        let runner = UserHookRunner::with_mux_config(base_config(), Some(home), Some(mux_cfg));

        let ctx = hrn_kernel::testing::tool_context(ws.clone());
        // 1. pre_tool with zero subprocess hooks still fires mux sink and applies JSON decision.
        let verdict = runner
            .before_tool(&ctx, "bash", &json!({"command": "ls"}))
            .await
            .expect("before_tool");
        match verdict {
            HookVerdict::Revise {
                arguments: None,
                context: Some(note),
            } => assert_eq!(note, "mux-note"),
            other => panic!("expected Revise with mux-note, got {other:?}"),
        }

        // 2. post_tool fires mux sink cleanly and preserves tool output on `{"ok":true}`.
        let out = runner
            .after_tool(
                &ctx,
                "bash",
                &json!({"command": "ls"}),
                ToolOutput::ok("file.rs"),
            )
            .await
            .expect("after_tool");
        assert!(!out.is_error);
        assert_eq!(out.content, "file.rs");

        // 3. on_event (`turn_end`) fires mux sink and respects an optional block decision.
        let err = runner
            .on_event(&HookEvent::TurnEnd {
                session_id: ctx.session_id.clone(),
                cwd: ws.clone(),
                final_text: Some("done".to_owned()),
                error: None,
            })
            .await
            .expect_err("expected block from mux");
        assert!(err.to_string().contains("mux-policy"), "{err}");

        server.await.expect("server join");
        let reqs = captured.lock().expect("lock");
        assert_eq!(reqs.len(), 3);
        let first = &reqs[0];
        assert_eq!(first.request_line, "POST /v1/tabs/tab-42/hooks HTTP/1.1");
        assert_eq!(
            first.headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(
            first.headers.get("authorization").map(String::as_str),
            Some("Bearer secret-tok")
        );
        assert_eq!(
            first.headers.get("x-hrn-tab-id").map(String::as_str),
            Some("tab-42")
        );
        let body: Value = serde_json::from_str(&first.body).expect("json body");
        assert_eq!(body["tab_id"], "tab-42");
        assert_eq!(body["event"], "pre_tool");
        assert_eq!(body["session_id"], ctx.session_id);
        assert_eq!(body["tool"], "bash");
        assert_eq!(body["data"]["tool_input"]["command"], "ls");

        let third_body: Value = serde_json::from_str(&reqs[2].body).expect("turn_end json");
        assert_eq!(third_body["event"], "turn_end");
        assert!(third_body["tool"].is_null());
        assert_eq!(third_body["data"]["final_text"], "done");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn mux_sink_fails_open_on_connection_refused_and_timeout() {
        // Bind and immediately drop a listener to get an unused localhost port (connection refused).
        let dead_addr = {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind dead");
            listener.local_addr().expect("addr")
        };
        let ws = PathBuf::from(".");
        let home = std::env::temp_dir().join(format!("hrn-mux-failopen-{}", std::process::id()));
        let ctx = hrn_kernel::testing::tool_context(ws);

        let refused_runner = UserHookRunner::with_mux_config(
            base_config(),
            Some(home.clone()),
            Some(MuxSinkConfig {
                base_url: format!("http://{dead_addr}"),
                tab_id: "tab-dead".to_owned(),
                token: "tok".to_owned(),
                timeout: Duration::from_millis(500),
            }),
        );
        let verdict = refused_runner
            .before_tool(&ctx, "read", &json!({"path": "a.rs"}))
            .await
            .expect("connection refused must fail open");
        assert!(matches!(verdict, HookVerdict::Continue));

        // Stall server: accepts TCP connection and never replies -> timeout must fail open quickly.
        let stall_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind stall");
        let stall_addr = stall_listener.local_addr().expect("addr");
        let stall_task = tokio::spawn(async move {
            let (_stream, _) = stall_listener.accept().await.expect("accept");
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let timeout_runner = UserHookRunner::with_mux_config(
            base_config(),
            Some(home),
            Some(MuxSinkConfig {
                base_url: format!("http://{stall_addr}"),
                tab_id: "tab-slow".to_owned(),
                token: "tok".to_owned(),
                timeout: Duration::from_millis(150),
            }),
        );
        let started = std::time::Instant::now();
        let verdict = timeout_runner
            .before_tool(&ctx, "read", &json!({"path": "a.rs"}))
            .await
            .expect("timeout must fail open");
        assert!(matches!(verdict, HookVerdict::Continue));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout must bound the stall: {:?}",
            started.elapsed()
        );
        stall_task.abort();
    }
}

//! Loopback HTTP/1.1 credential-translating proxy for `hrn acp` workers.
//!
//! Keeps long-lived ACP worker processes (`agy.exe acp --stdio` or `hrn acp-worker`) insulated
//! from `hrn daemon` restarts, ephemeral loopback ports, and rotated per-tab bearer tokens:
//!
//! - Every ACP session receives stable, session-scoped worker credentials:
//!   `HRN_MUX_URL=http://127.0.0.1:<proxy_port>`, `HRN_TAB_ID=<local_sid>`,
//!   `HRN_TAB_TOKEN=<local_secret>`.
//! - When `hrn sub` (or `hrn` native hooks) hits the proxy, it verifies `<local_secret>` in
//!   constant time, restricts routes strictly to `/v1/tabs/{local_sid}/sub*` and
//!   `/v1/tabs/{local_sid}/hooks`, rewrites the path + `Authorization` + `Host` to the live
//!   daemon's current `(addr, tab_id, tab_token)`, strips `Origin`, and forwards without imposing
//!   short timeouts (supporting long-poll `hrn sub wait` / `batch --wait`).
//! - Daemon admin tokens never enter worker environments and are never accepted or emitted by
//!   the proxy.

use crate::auth::ct_eq;
use crate::http_util::{HeaderProfile, RespBody, extract_bearer, json_error};
use bytes::Bytes;
use hrn_kernel::{HrnError, Result};
use http::{Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const PROFILE: HeaderProfile = HeaderProfile::Loopback;
/// Maximum forwarded JSON request body size (8 MiB — generous for `hrn sub batch`).
const MAX_PROXY_BODY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug)]
struct SessionRoute {
    local_secret: String,
    daemon_target: Option<DaemonTabTarget>,
}

#[derive(Clone, Debug)]
struct DaemonTabTarget {
    addr: SocketAddr,
    tab_id: String,
    tab_token: String,
}

#[derive(Default)]
struct ProxyTable {
    sessions: HashMap<String, SessionRoute>,
}

/// Running loopback credential-translating proxy owned by `hrn acp`.
pub struct AcpCredProxy {
    addr: SocketAddr,
    table: Arc<RwLock<ProxyTable>>,
    shutdown_tx: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl AcpCredProxy {
    /// Bind an ephemeral loopback (`127.0.0.1:0`) credential proxy and start serving requests.
    pub async fn bind() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let table = Arc::new(RwLock::new(ProxyTable::default()));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let state = Arc::clone(&table);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _peer)) = accepted else {
                            break;
                        };
                        let _ = stream.set_nodelay(true);
                        let state = Arc::clone(&state);
                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);
                            let svc = service_fn(move |req| {
                                let state = Arc::clone(&state);
                                async move { Ok::<_, Infallible>(handle_proxy_req(state, req).await) }
                            });
                            let _ = http1::Builder::new().serve_connection(io, svc).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            addr,
            table,
            shutdown_tx,
            task: Some(task),
        })
    }

    /// Bound loopback socket address (`127.0.0.1:<port>`).
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Loopback HTTP base URL suitable for `HRN_MUX_URL`.
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Register a new ACP worker session with its stable `(local_sid, local_secret)` pair.
    pub fn register_session(&self, local_sid: String, local_secret: String) {
        let mut guard = self
            .table
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.sessions.insert(
            local_sid,
            SessionRoute {
                local_secret,
                daemon_target: None,
            },
        );
    }

    /// Point `local_sid` to a live daemon tab endpoint (`addr`, `tab_id`, `tab_token`).
    pub fn set_session_target(
        &self,
        local_sid: &str,
        daemon_addr: SocketAddr,
        daemon_tab_id: String,
        daemon_tab_token: String,
    ) {
        let mut guard = self
            .table
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.sessions.get_mut(local_sid) {
            entry.daemon_target = Some(DaemonTabTarget {
                addr: daemon_addr,
                tab_id: daemon_tab_id,
                tab_token: daemon_tab_token,
            });
        }
    }

    /// Clear `local_sid`'s live daemon target (for example when the daemon restarts or drops).
    pub fn clear_session_target(&self, local_sid: &str) {
        let mut guard = self
            .table
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.sessions.get_mut(local_sid) {
            entry.daemon_target = None;
        }
    }

    /// Remove `local_sid` completely when the ACP session closes.
    pub fn remove_session(&self, local_sid: &str) {
        let mut guard = self
            .table
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.sessions.remove(local_sid);
    }

    /// Stop the loopback proxy listener.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for AcpCredProxy {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Validate that `path` strictly matches `/v1/tabs/{local_sid}/sub*` or `/v1/tabs/{local_sid}/hooks`,
/// returning `(local_sid, suffix)` where `suffix` starts with `/sub` or `/hooks`.
fn parse_whitelisted_route(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/v1/tabs/")?;
    let (local_sid, suffix) = rest.split_once('/')?;
    if local_sid.is_empty() || local_sid.contains("..") {
        return None;
    }
    let allowed = suffix == "hooks"
        || suffix == "sub"
        || suffix.starts_with("sub/") && !suffix.contains("..");
    allowed.then_some((local_sid, suffix))
}

async fn handle_proxy_req(
    table: Arc<RwLock<ProxyTable>>,
    req: Request<Incoming>,
) -> Response<RespBody> {
    if req.headers().contains_key(header::ORIGIN) {
        return json_error(PROFILE, StatusCode::FORBIDDEN, "Origin header is forbidden");
    }
    let path = req.uri().path().to_owned();
    let query = req.uri().query().map(str::to_owned);
    let Some((local_sid, suffix)) = parse_whitelisted_route(&path) else {
        return json_error(
            PROFILE,
            StatusCode::FORBIDDEN,
            "ACP credential proxy allows only tab-scoped `/v1/tabs/{id}/sub*` and `/hooks` routes",
        );
    };
    let Some(token) = extract_bearer(req.headers().get(header::AUTHORIZATION)) else {
        return json_error(
            PROFILE,
            StatusCode::UNAUTHORIZED,
            "missing tab bearer token",
        );
    };

    let target = {
        let guard = table
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(route) = guard.sessions.get(local_sid) else {
            return json_error(
                PROFILE,
                StatusCode::FORBIDDEN,
                "unknown ACP session in credential proxy",
            );
        };
        if !ct_eq(token.as_bytes(), route.local_secret.as_bytes()) {
            return json_error(
                PROFILE,
                StatusCode::FORBIDDEN,
                "invalid ACP session bearer token",
            );
        }
        route.daemon_target.clone()
    };

    let Some(target) = target else {
        return json_error(
            PROFILE,
            StatusCode::SERVICE_UNAVAILABLE,
            "hrn daemon is currently disconnected or reconnecting; subagents unavailable until reconnected",
        );
    };

    let method = req.method().clone();
    let content_type = req.headers().get(header::CONTENT_TYPE).cloned();
    let body_bytes = match read_bounded_body(req.into_body()).await {
        Ok(b) => b,
        Err(msg) => return json_error(PROFILE, StatusCode::PAYLOAD_TOO_LARGE, &msg),
    };

    let upstream_path = match query {
        Some(q) => format!("/v1/tabs/{}/{suffix}?{q}", target.tab_id),
        None => format!("/v1/tabs/{}/{suffix}", target.tab_id),
    };

    match forward_to_daemon(
        target.addr,
        &target.tab_token,
        method,
        &upstream_path,
        content_type,
        body_bytes,
    )
    .await
    {
        Ok(resp) => resp,
        Err(err) => json_error(
            PROFILE,
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("hrn daemon unreachable (epoch reset or restarting): {err}"),
        ),
    }
}

async fn read_bounded_body(mut body: Incoming) -> std::result::Result<Bytes, String> {
    let mut buf = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| format!("read request body: {e}"))?;
        if let Some(chunk) = frame.data_ref() {
            if buf.len().saturating_add(chunk.len()) > MAX_PROXY_BODY_BYTES {
                return Err(format!("request body exceeds {MAX_PROXY_BODY_BYTES} bytes"));
            }
            buf.extend_from_slice(chunk);
        }
    }
    Ok(Bytes::from(buf))
}

async fn forward_to_daemon(
    addr: SocketAddr,
    daemon_token: &str,
    method: http::Method,
    path_and_query: &str,
    content_type: Option<header::HeaderValue>,
    body: Bytes,
) -> Result<Response<RespBody>> {
    if !addr.ip().is_loopback() {
        return Err(HrnError::Auth(format!(
            "refusing non-loopback upstream daemon `{addr}`"
        )));
    }
    let stream = TcpStream::connect(addr)
        .await
        .map_err(|e| HrnError::Io(format!("connect daemon `{addr}`: {e}")))?;
    let _ = stream.set_nodelay(true);
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| HrnError::Io(format!("daemon http handshake: {e}")))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut builder = Request::builder()
        .method(method)
        .uri(path_and_query)
        .header(header::HOST, addr.to_string())
        .header(header::AUTHORIZATION, format!("Bearer {daemon_token}"));
    if let Some(ct) = content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    let upstream_req = builder
        .body(Full::new(body))
        .map_err(|e| HrnError::Internal(format!("build upstream request: {e}")))?;

    let upstream_resp = sender
        .send_request(upstream_req)
        .await
        .map_err(|e| HrnError::Io(format!("daemon request failed: {e}")))?;

    let status = upstream_resp.status();
    let resp_ct = upstream_resp.headers().get(header::CONTENT_TYPE).cloned();
    let collected = upstream_resp
        .into_body()
        .collect()
        .await
        .map_err(|e| HrnError::Io(format!("read daemon response body: {e}")))?
        .to_bytes();

    let mut out = Response::builder().status(status);
    if let Some(ct) = resp_ct {
        out = out.header(header::CONTENT_TYPE, ct);
    }
    out.body(RespBody::bytes(collected))
        .map_err(|e| HrnError::Internal(format!("build proxy response: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_whitelist_allows_only_tab_sub_and_hooks() {
        assert_eq!(
            parse_whitelisted_route("/v1/tabs/acp_1/sub"),
            Some(("acp_1", "sub"))
        );
        assert_eq!(
            parse_whitelisted_route("/v1/tabs/acp_1/sub/spawn"),
            Some(("acp_1", "sub/spawn"))
        );
        assert_eq!(
            parse_whitelisted_route("/v1/tabs/acp_1/sub/sub_01"),
            Some(("acp_1", "sub/sub_01"))
        );
        assert_eq!(
            parse_whitelisted_route("/v1/tabs/acp_1/hooks"),
            Some(("acp_1", "hooks"))
        );
        assert_eq!(parse_whitelisted_route("/v1/mux/tabs"), None);
        assert_eq!(parse_whitelisted_route("/v1/tabs/acp_1/close"), None);
        assert_eq!(parse_whitelisted_route("/v1/tabs/acp_1/sub/../close"), None);
        assert_eq!(parse_whitelisted_route("/v1/shutdown"), None);
    }

    async fn send_proxy_req(
        addr: SocketAddr,
        path: &str,
        token: Option<&str>,
        origin: Option<&str>,
    ) -> (StatusCode, String) {
        let stream = TcpStream::connect(addr).await.expect("connect proxy");
        let io = TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .expect("http1 handshake");
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let mut req = Request::builder()
            .method(http::Method::GET)
            .uri(path)
            .header(header::HOST, addr.to_string());
        if let Some(tok) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        if let Some(orig) = origin {
            req = req.header(header::ORIGIN, orig);
        }
        let resp = sender
            .send_request(req.body(Full::new(Bytes::new())).expect("build req"))
            .await
            .expect("send req");
        let status = resp.status();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .expect("read body")
            .to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn spawn_echo_daemon() -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind echo");
        let addr = listener.local_addr().expect("echo addr");
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(|req: Request<Incoming>| async move {
                        let uri = req.uri().to_string();
                        let auth = req
                            .headers()
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        let payload = format!("{uri}|{auth}");
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .body(RespBody::bytes(Bytes::from(payload)))
                                .expect("echo resp"),
                        )
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn cred_proxy_rewrites_creds_isolates_sessions_and_handles_daemon_restart() {
        let (daemon1, h1) = spawn_echo_daemon().await;
        let (daemon2, h2) = spawn_echo_daemon().await;
        let proxy = AcpCredProxy::bind().await.expect("bind proxy");
        let addr = proxy.addr();

        proxy.register_session("acp_s1".to_owned(), "sec_1".to_owned());
        proxy.register_session("acp_s2".to_owned(), "sec_2".to_owned());

        // Before target bound -> 503 Service Unavailable.
        let (st, _) = send_proxy_req(addr, "/v1/tabs/acp_s1/sub", Some("sec_1"), None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);

        // Bind to daemon1 -> rewrites path + Bearer token cleanly.
        proxy.set_session_target("acp_s1", daemon1, "tab_7".to_owned(), "dtok_7".to_owned());
        let (st, body) = send_proxy_req(addr, "/v1/tabs/acp_s1/sub", Some("sec_1"), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "/v1/tabs/tab_7/sub|Bearer dtok_7");

        // Missing bearer token -> 401; cross-session token isolation -> 403.
        let (st, _) = send_proxy_req(addr, "/v1/tabs/acp_s1/sub", None, None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        let (st, _) = send_proxy_req(addr, "/v1/tabs/acp_s1/sub", Some("sec_2"), None).await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Non-whitelisted admin route -> 403.
        let (st, _) = send_proxy_req(addr, "/v1/mux/tabs", Some("sec_1"), None).await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Browser Origin header rejected -> 403.
        let (st, _) = send_proxy_req(
            addr,
            "/v1/tabs/acp_s1/sub",
            Some("sec_1"),
            Some("http://evil.example"),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Simulate daemon restart: clear -> 503, then rebind to daemon2 -> works seamlessly.
        proxy.clear_session_target("acp_s1");
        let (st, _) = send_proxy_req(addr, "/v1/tabs/acp_s1/sub", Some("sec_1"), None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);

        proxy.set_session_target("acp_s1", daemon2, "tab_99".to_owned(), "dtok_99".to_owned());
        let (st, body) =
            send_proxy_req(addr, "/v1/tabs/acp_s1/sub/sub_01", Some("sec_1"), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "/v1/tabs/tab_99/sub/sub_01|Bearer dtok_99");

        proxy.shutdown().await;
        h1.abort();
        h2.abort();
    }
}

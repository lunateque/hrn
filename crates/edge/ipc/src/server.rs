//! Loopback HTTP/1.1 + SSE daemon server (`127.0.0.1`).
//!
//! Security invariants enforced on every connection:
//! - Binds ONLY loopback interfaces (`127.0.0.1` / `::1`).
//! - Rejects ANY request carrying an `Origin` header (`403 Forbidden`).
//! - Enforces a loopback `Host` header (`127.0.0.1`, `localhost`, `[::1]`).
//! - Requires a valid `Authorization: Bearer <token>` verified in constant time (`401`).

use crate::http_util::{
    HeaderProfile, RespBody, SseOptions, err_to_response, is_loopback_host, json_error, json_ok,
    read_json, sse_response, verify_bearer,
};
use crate::protocol::{
    ApproveRequest, CreateSessionRequest, DaemonEvent, HealthResponse, OkResponse,
    RestoreSessionRequest, RestoreSessionResponse, SessionSummaryDto, StartTurnRequest,
    SteerRequest,
};
use hrn_kernel::{BoxFuture, HrnError, Result};
use http::{Method, Request, Response, StatusCode, header};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};

const PROFILE: HeaderProfile = HeaderProfile::Loopback;

/// Backend port implemented by the `hrn` binary to connect [`DaemonServer`] to `AgentRuntime`.
pub trait DaemonBackend: Send + Sync + 'static {
    /// List known sessions (most recently updated first).
    fn list_sessions(&self) -> BoxFuture<Result<Vec<SessionSummaryDto>>>;
    /// Create a new session on the daemon host.
    fn create_session(&self, req: CreateSessionRequest) -> BoxFuture<Result<SessionSummaryDto>>;
    /// Start an async agent turn for `session_id`.
    fn start_turn(&self, session_id: String, req: StartTurnRequest) -> BoxFuture<Result<()>>;
    /// Queue a steering message on an active session turn.
    fn steer(&self, session_id: String, text: String) -> BoxFuture<Result<()>>;
    /// Interrupt an active session turn.
    fn interrupt(&self, session_id: String) -> BoxFuture<Result<()>>;
    /// Answer a pending approval request for `session_id`.
    fn approve(&self, session_id: String, req: ApproveRequest) -> BoxFuture<Result<()>>;
    /// Continue an interrupted session turn (`POST /v1/sessions/{id}/restore`).
    fn restore_session(
        &self,
        _session_id: String,
        _req: RestoreSessionRequest,
    ) -> BoxFuture<Result<bool>> {
        Box::pin(async { Ok(false) })
    }
    /// Subscribe to live [`DaemonEvent`] updates for `session_id`.
    fn subscribe(&self, session_id: String) -> BoxFuture<Result<broadcast::Receiver<DaemonEvent>>>;
}

struct ServerState {
    backend: Arc<dyn DaemonBackend>,
    token: String,
    host_key: String,
}

/// Handle returned by [`DaemonServer::bind`] allowing graceful shutdown and address inspection.
pub struct DaemonHandle {
    addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl DaemonHandle {
    /// Bound loopback socket address.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Trigger graceful shutdown and wait for the accept loop to exit.
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.task.await;
    }
}

/// Loopback HTTP + SSE IPC server.
pub struct DaemonServer;

impl DaemonServer {
    /// Bind and start serving on `listen_addr` (must be loopback, e.g. `127.0.0.1:0`).
    pub async fn bind(
        listen_addr: SocketAddr,
        token: String,
        host_key: String,
        backend: Arc<dyn DaemonBackend>,
    ) -> Result<DaemonHandle> {
        if !listen_addr.ip().is_loopback() {
            return Err(HrnError::Auth(format!(
                "refusing to bind daemon to non-loopback address `{listen_addr}` (use SSH tunneling for remote access)"
            )));
        }
        let listener = TcpListener::bind(listen_addr).await?;
        let addr = listener.local_addr()?;
        let state = Arc::new(ServerState {
            backend,
            token,
            host_key,
        });
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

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
                        let state = Arc::clone(&state);
                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);
                            let svc = service_fn(move |req| {
                                let state = Arc::clone(&state);
                                async move { Ok::<_, Infallible>(handle_request(state, req).await) }
                            });
                            let _ = http1::Builder::new().serve_connection(io, svc).await;
                        });
                    }
                }
            }
        });

        Ok(DaemonHandle {
            addr,
            shutdown_tx,
            task,
        })
    }
}

async fn handle_request(state: Arc<ServerState>, req: Request<Incoming>) -> Response<RespBody> {
    if req.headers().contains_key(header::ORIGIN) {
        return json_error(PROFILE, StatusCode::FORBIDDEN, "Origin header is forbidden");
    }
    if !is_loopback_host(req.headers().get(header::HOST)) {
        return json_error(
            PROFILE,
            StatusCode::FORBIDDEN,
            "non-loopback Host header rejected",
        );
    }
    if !verify_bearer(req.headers().get(header::AUTHORIZATION), &state.token) {
        return json_error(
            PROFILE,
            StatusCode::UNAUTHORIZED,
            "missing or invalid bearer token",
        );
    }

    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    match (&method, segs.as_slice()) {
        (&Method::GET, ["v1", "health"]) => match state.backend.list_sessions().await {
            Ok(sessions) => json_ok(
                PROFILE,
                StatusCode::OK,
                &HealthResponse {
                    status: "ok".to_owned(),
                    pid: std::process::id(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    host_key: state.host_key.clone(),
                    sessions: sessions.len(),
                },
            ),
            Err(err) => err_to_response(PROFILE, &err),
        },
        (&Method::GET, ["v1", "sessions"]) => match state.backend.list_sessions().await {
            Ok(list) => json_ok(PROFILE, StatusCode::OK, &list),
            Err(err) => err_to_response(PROFILE, &err),
        },
        (&Method::GET, ["v1", "sessions", id, "events"]) => {
            match state.backend.subscribe((*id).to_owned()).await {
                Ok(rx) => sse_response(
                    rx,
                    SseOptions {
                        event_name: "agent",
                        keepalive: None,
                        shutdown_rx: None,
                        profile: PROFILE,
                    },
                ),
                Err(err) => err_to_response(PROFILE, &err),
            }
        }
        (&Method::POST, _) => route_post(&state, segs.as_slice(), req).await,
        _ => json_error(PROFILE, StatusCode::NOT_FOUND, "unknown daemon route"),
    }
}

async fn route_post(
    state: &ServerState,
    segs: &[&str],
    req: Request<Incoming>,
) -> Response<RespBody> {
    match segs {
        ["v1", "sessions"] => match read_json::<CreateSessionRequest>(req, PROFILE).await {
            Ok(body) => match state.backend.create_session(body).await {
                Ok(created) => json_ok(PROFILE, StatusCode::CREATED, &created),
                Err(err) => err_to_response(PROFILE, &err),
            },
            Err(resp) => *resp,
        },
        ["v1", "sessions", id, "turns"] => {
            match read_json::<StartTurnRequest>(req, PROFILE).await {
                Ok(body) => match state.backend.start_turn((*id).to_owned(), body).await {
                    Ok(()) => json_ok(PROFILE, StatusCode::ACCEPTED, &OkResponse { ok: true }),
                    Err(err) => err_to_response(PROFILE, &err),
                },
                Err(resp) => *resp,
            }
        }
        ["v1", "sessions", id, "steer"] => match read_json::<SteerRequest>(req, PROFILE).await {
            Ok(body) => match state.backend.steer((*id).to_owned(), body.text).await {
                Ok(()) => json_ok(PROFILE, StatusCode::OK, &OkResponse { ok: true }),
                Err(err) => err_to_response(PROFILE, &err),
            },
            Err(resp) => *resp,
        },
        ["v1", "sessions", id, "interrupt"] => {
            match state.backend.interrupt((*id).to_owned()).await {
                Ok(()) => json_ok(PROFILE, StatusCode::OK, &OkResponse { ok: true }),
                Err(err) => err_to_response(PROFILE, &err),
            }
        }
        ["v1", "sessions", id, "approve"] => {
            match read_json::<ApproveRequest>(req, PROFILE).await {
                Ok(body) => match state.backend.approve((*id).to_owned(), body).await {
                    Ok(()) => json_ok(PROFILE, StatusCode::OK, &OkResponse { ok: true }),
                    Err(err) => err_to_response(PROFILE, &err),
                },
                Err(resp) => *resp,
            }
        }
        ["v1", "sessions", id, "restore"] => {
            match read_json::<RestoreSessionRequest>(req, PROFILE).await {
                Ok(body) => match state.backend.restore_session((*id).to_owned(), body).await {
                    Ok(restored) => json_ok(
                        PROFILE,
                        StatusCode::ACCEPTED,
                        &RestoreSessionResponse { restored },
                    ),
                    Err(err) => err_to_response(PROFILE, &err),
                },
                Err(resp) => *resp,
            }
        }
        _ => json_error(PROFILE, StatusCode::NOT_FOUND, "unknown daemon route"),
    }
}

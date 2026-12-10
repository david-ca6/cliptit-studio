use crate::{CoreError, Engine, ErrorCode};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    future::IntoFuture,
    net::TcpListener,
    sync::OnceLock,
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::sync::oneshot;

pub const API_VERSION: u32 = 1;
pub const MAX_REQUEST_BYTES: usize = 1_048_576;
static PROCESS_TOKEN: OnceLock<String> = OnceLock::new();

#[derive(Clone, Deserialize, Serialize)]
pub struct ApiDiscovery {
    pub api_version: u32,
    pub url: String,
    pub port: u16,
    /// A process secret. Print only in the explicitly requested discovery record.
    pub token: String,
}

impl std::fmt::Debug for ApiDiscovery {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ApiDiscovery")
            .field("api_version", &self.api_version)
            .field("url", &self.url)
            .field("port", &self.port)
            .field("token", &"<redacted>")
            .finish()
    }
}

#[derive(Clone)]
struct ApiState {
    engine: Engine,
    token: String,
    expected_host: String,
}

/// An opt-in, loopback-only server with a runtime independent of the UI thread.
pub struct ApiServer {
    discovery: ApiDiscovery,
    shutdown: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl ApiServer {
    /// Start on 127.0.0.1. Use port 0 to let the operating system choose a port.
    pub fn start(engine: Engine, port: u16) -> Result<Self, CoreError> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let token = process_token()?;
        let discovery = ApiDiscovery {
            api_version: API_VERSION,
            url: format!("http://127.0.0.1:{port}"),
            port,
            token: token.clone(),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (shutdown, receiver) = oneshot::channel();
        let worker = thread::Builder::new().name("cliptit-api".into()).spawn(move || {
            runtime.block_on(async move {
                let Ok(listener) = tokio::net::TcpListener::from_std(listener) else { return; };
                let app = Router::new().fallback(handle_request).with_state(ApiState { engine, token, expected_host:format!("127.0.0.1:{port}") });
                let (graceful, graceful_receiver) = oneshot::channel();
                let serve = axum::serve(listener, app).with_graceful_shutdown(async { let _ = graceful_receiver.await; }).into_future();
                tokio::pin!(serve);
                tokio::select! {
                    _ = &mut serve => (),
                    _ = receiver => {
                        let _ = graceful.send(());
                        let _ = tokio::time::timeout(Duration::from_millis(500), &mut serve).await;
                    }
                }
            });
            runtime.shutdown_timeout(Duration::from_millis(500));
        })?;
        Ok(Self {
            discovery,
            shutdown: Some(shutdown),
            worker: Some(worker),
        })
    }

    pub fn discovery(&self) -> &ApiDiscovery {
        &self.discovery
    }

    pub fn shutdown(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for ApiServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn process_token() -> Result<String, CoreError> {
    if let Some(token) = PROCESS_TOKEN.get() {
        return Ok(token.clone());
    }
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| {
        CoreError::new(ErrorCode::Io, format!("Cannot generate API token: {error}"))
    })?;
    let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let _ = PROCESS_TOKEN.set(token);
    Ok(PROCESS_TOKEN
        .get()
        .expect("The process token was initialized")
        .clone())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0_u8, |difference, (left, right)| {
            difference | (left ^ right)
        })
        == 0
}

async fn handle_request(State(state): State<ApiState>, request: Request) -> Response {
    let mut hosts = request.headers().get_all(header::HOST).iter();
    if !hosts
        .next()
        .is_some_and(|host| host.as_bytes() == state.expected_host.as_bytes())
        || hosts.next().is_some()
    {
        return respond(Err(CoreError::new(
            ErrorCode::ForbiddenHost,
            "Host must match the loopback discovery address",
        )));
    }
    if request.headers().contains_key(header::ORIGIN) {
        return respond(Err(CoreError::new(
            ErrorCode::ForbiddenOrigin,
            "Browser Origin headers are not accepted",
        )));
    }
    let mut authorizations = request.headers().get_all(header::AUTHORIZATION).iter();
    let authorized = authorizations
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|value| constant_time_eq(value.as_bytes(), state.token.as_bytes()))
        && authorizations.next().is_none();
    if !authorized {
        return respond(Err(CoreError::new(
            ErrorCode::Unauthorized,
            "A valid bearer token is required",
        )));
    }
    if request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|size| size > MAX_REQUEST_BYTES as u64)
    {
        return respond(Err(CoreError::new(
            ErrorCode::RequestTooLarge,
            "Request exceeds 1048576 bytes",
        )));
    }
    let route = (request.method().clone(), request.uri().path().to_owned());
    let result = match (&route.0, route.1.as_str()) {
        (&Method::GET, "/health") => Ok(json!({"api_version":API_VERSION,"status":"ok"})),
        (&Method::GET, "/state") => run_command(state.engine, json!({"command":"get_state"})).await,
        (&Method::GET, "/status") => {
            run_command(state.engine, json!({"command":"get_status"})).await
        }
        (&Method::GET, "/commands") => Ok(Engine::command_discovery()),
        (&Method::POST, "/command" | "/commands") => {
            match tokio::time::timeout(
                Duration::from_secs(2),
                to_bytes(request.into_body(), MAX_REQUEST_BYTES),
            )
            .await
            {
                Err(_) => Err(CoreError::new(
                    ErrorCode::InvalidCommand,
                    "Request body timed out",
                )),
                Ok(Err(_)) => Err(CoreError::new(
                    ErrorCode::RequestTooLarge,
                    "Request exceeds 1048576 bytes or cannot be read",
                )),
                Ok(Ok(bytes)) => match serde_json::from_slice::<Value>(&bytes) {
                    Err(error) => Err(error.into()),
                    Ok(command) => {
                        // Project files can be large. Keep file IO off the HTTP runtime.
                        run_command(state.engine, command).await
                    }
                },
            }
        }
        _ => Err(CoreError::new(
            ErrorCode::NotFound,
            "Unknown API route or HTTP method",
        )),
    };
    // Large state responses must not block listener shutdown during encoding.
    tokio::task::spawn_blocking(move || respond(result))
        .await
        .unwrap_or_else(|error| {
            respond(Err(CoreError::new(
                ErrorCode::Io,
                format!("Response worker failed: {error}"),
            )))
        })
}

async fn run_command(engine: Engine, command: Value) -> Result<Value, CoreError> {
    tokio::task::spawn_blocking(move || engine.execute_json(command))
        .await
        .unwrap_or_else(|error| {
            Err(CoreError::new(
                ErrorCode::Io,
                format!("Command worker failed: {error}"),
            ))
        })
}

fn respond(result: Result<Value, CoreError>) -> Response {
    let (status, body) = match result {
        Ok(value) => (StatusCode::OK, json!({"ok":true,"result":value})),
        Err(error) => {
            let status = match error.code {
                ErrorCode::Unauthorized => StatusCode::UNAUTHORIZED,
                ErrorCode::ForbiddenOrigin => StatusCode::FORBIDDEN,
                ErrorCode::ForbiddenHost => StatusCode::FORBIDDEN,
                ErrorCode::NotFound => StatusCode::NOT_FOUND,
                ErrorCode::RequestTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
                ErrorCode::Conflict => StatusCode::CONFLICT,
                ErrorCode::Io | ErrorCode::JobFailed => StatusCode::INTERNAL_SERVER_ERROR,
                _ => StatusCode::BAD_REQUEST,
            };
            (status, json!({"ok":false,"error":error}))
        }
    };
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        Json(body),
    )
        .into_response()
}

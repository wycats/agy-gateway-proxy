mod auth;
mod catalog;
mod gemini;
mod passthrough;
mod sse;

use auth::KeyResolver;
use axum::{
    Json, Router,
    extract::{Query, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, get},
};
use catalog::CatalogStore;
use gemini::{StreamConfig, json_error_response};
use serde::{Deserialize, Serialize};
use std::{env, net::SocketAddr, path::PathBuf, time::Duration};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

const DEFAULT_BIND: &str = "127.0.0.1:18432";
const DEFAULT_UPSTREAM: &str = "https://ai-gateway.vercel.sh/coding-agent";
const DEFAULT_CACHE_TTL_SECS: u64 = 900;
// Inference requests (including thinking + long streaming turns) can run for minutes.
const PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
// Hold response headers up to 45s so fast upstream errors keep real HTTP status
// codes while still clearing Go's 60s HTTP/2 ResponseHeaderTimeout with 15s margin.
const DEFAULT_EARLY_SSE_DELAY_SECS: u64 = 45;
const DEFAULT_EARLY_SSE_HEARTBEAT_SECS: u64 = 15;
// Post-header silence cutoff for translated Gemini SSE streams: Gateway emits
// its own `: heartbeat` comment every 15s once headers arrive, so 120s of zero
// upstream bytes unambiguously indicates a stalled connection.
const DEFAULT_UPSTREAM_IDLE_TIMEOUT_SECS: u64 = 120;

pub(crate) struct PreparedUpstream {
    pub builder: reqwest::RequestBuilder,
    pub used_cached_key: bool,
}

#[derive(Clone)]
pub(crate) struct AppState {
    pub client: reqwest::Client,
    pub upstream_url: String,
    pub keys: KeyResolver,
    pub catalog: CatalogStore,
    pub stream: StreamConfig,
    pub max_body_bytes: usize,
}

impl AppState {
    pub async fn upstream_request(
        &self,
        method: Method,
        upstream_uri: &str,
        incoming_headers: &HeaderMap,
        skip: impl Fn(&HeaderName) -> bool,
    ) -> PreparedUpstream {
        let mut builder = self.client.request(method, upstream_uri);
        let mut has_auth = false;
        for (name, value) in incoming_headers {
            if is_hop_by_hop(name) || name == http::header::ACCEPT_ENCODING || skip(name) {
                continue;
            }
            if name == http::header::AUTHORIZATION {
                if value.to_str().is_ok_and(auth::is_sentinel_token) {
                    continue;
                }
                has_auth = true;
            } else if name.as_str() == "x-goog-api-key"
                && value.to_str().is_ok_and(auth::is_sentinel_token)
            {
                continue;
            }
            builder = builder.header(name, value);
        }
        let mut used_cached_key = false;
        if !has_auth && let Some(api_key) = self.keys.resolve().await {
            builder = builder.header(http::header::AUTHORIZATION, format!("Bearer {api_key}"));
            used_cached_key = true;
        }
        PreparedUpstream {
            builder,
            used_cached_key,
        }
    }
}

pub(crate) fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
    )
}

#[derive(Deserialize)]
struct CatalogQuery {
    refresh: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthResponse {
    ok: bool,
    upstream: String,
    early_sse_delay_secs: Option<u64>,
    upstream_idle_timeout_secs: Option<u64>,
    catalog_source: &'static str,
    model_count: usize,
    fetched_at_unix_secs: Option<u64>,
    last_error: Option<String>,
    unmatched_seats: Vec<String>,
    dropped_seats: Vec<String>,
}

async fn handle_health(State(state): State<AppState>) -> Json<HealthResponse> {
    let current = state.catalog.snapshot().await;
    Json(HealthResponse {
        ok: true,
        upstream: state.upstream_url.clone(),
        early_sse_delay_secs: state.stream.early_sse_delay.map(|d| d.as_secs()),
        upstream_idle_timeout_secs: state.stream.upstream_idle_timeout.map(|d| d.as_secs()),
        catalog_source: current.source,
        model_count: current.catalog.list.len(),
        fetched_at_unix_secs: current.fetched_at_unix_secs,
        last_error: current.last_error,
        unmatched_seats: current.unmatched_seats,
        dropped_seats: current.dropped_seats,
    })
}

async fn handle_catalog(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CatalogQuery>,
) -> Response {
    let force = matches!(query.refresh.as_deref(), Some("1" | "true" | "yes"));
    let req_auth = headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let snap = state.catalog.get(force, req_auth).await;
    let mut resp = Json(snap.catalog).into_response();
    resp.headers_mut().insert(
        http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    resp.headers_mut().insert(
        HeaderName::from_static("x-catalog-source"),
        HeaderValue::from_static(snap.source),
    );
    resp
}

async fn handle_proxy(State(state): State<AppState>, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    match gemini::parse_gemini_route(&method, &path) {
        Ok(Some(route)) => {
            let (parts, body) = req.into_parts();
            gemini::handle(&state, method, &path, &parts.headers, body, route).await
        }
        Err(message) => {
            warn!(path = %path, error = %message, "Gemini route error");
            json_error_response(StatusCode::BAD_REQUEST, message)
        }
        Ok(None) => passthrough::handle(&state, req).await,
    }
}

pub(crate) fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(handle_health))
        .route("/catalog.json", get(handle_catalog))
        .route("/", get(handle_catalog))
        .fallback(any(handle_proxy))
        .with_state(state)
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("agy_gateway_proxy=info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_target(true)
        .init();
}

fn env_u64(name: &str, default: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(default)
}

fn nonzero_secs(secs: u64) -> Option<Duration> {
    (secs > 0).then(|| Duration::from_secs(secs))
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[tokio::main]
async fn main() {
    init_tracing();

    let bind_addr: SocketAddr = env::var("AGY_PROXY_BIND")
        .unwrap_or_else(|_| DEFAULT_BIND.to_string())
        .parse()
        .expect("AGY_PROXY_BIND must be a valid host:port socket address");

    let upstream_url = env::var("AGY_GATEWAY_UPSTREAM_URL")
        .unwrap_or_else(|_| DEFAULT_UPSTREAM.to_string())
        .trim_end_matches('/')
        .to_string();

    let cache_ttl = Duration::from_secs(env_u64("AGY_PROXY_CACHE_TTL_SECS", DEFAULT_CACHE_TTL_SECS));
    let early_sse_delay = nonzero_secs(env_u64(
        "AGY_PROXY_EARLY_SSE_DELAY_SECS",
        DEFAULT_EARLY_SSE_DELAY_SECS,
    ));
    let upstream_idle_timeout = nonzero_secs(env_u64(
        "AGY_PROXY_UPSTREAM_IDLE_TIMEOUT_SECS",
        DEFAULT_UPSTREAM_IDLE_TIMEOUT_SECS,
    ));
    let max_body_bytes = env::var("AGY_PROXY_MAX_BODY_BYTES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_MAX_BODY_BYTES);

    let client = reqwest::Client::builder()
        .connect_timeout(PROXY_CONNECT_TIMEOUT)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        // Shorter than typical ~60s upstream edge idle timeouts to avoid reusing half-closed TLS sockets.
        .pool_idle_timeout(Some(Duration::from_secs(45)))
        .build()
        .expect("failed to build HTTP client");

    let models_file = env::var("AGY_PROXY_MODELS_FILE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".config/agy-gateway-proxy/models.txt"))
        });

    let keys = KeyResolver::new();
    let mut catalog =
        CatalogStore::new(client.clone(), upstream_url.clone(), cache_ttl, keys.clone());
    if let Some(path) = models_file {
        catalog = catalog.with_models_file(path);
    }
    catalog.spawn_initial_warm();

    let state = AppState {
        client,
        upstream_url: upstream_url.clone(),
        keys,
        catalog,
        stream: StreamConfig {
            early_sse_delay,
            heartbeat_interval: Duration::from_secs(DEFAULT_EARLY_SSE_HEARTBEAT_SECS),
            upstream_idle_timeout,
        },
        max_body_bytes,
    };

    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .expect("failed to bind AGY_PROXY_BIND");
    info!(bind = %bind_addr, upstream = %upstream_url, "listening");

    let app = build_router(state);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("server exited with error");
}

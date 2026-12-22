use super::{
    AgyCatalog, GatewayModel, GatewayModelsResponse, build_catalog_with_diagnostics,
    fallback_models,
    seats::{default_seats, read_seats_file},
};
use crate::{auth::KeyResolver, sse::format_error_chain};
use http::StatusCode;
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, RwLock};
use tracing::{info, warn};

const CATALOG_FETCH_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct CatalogSnapshot {
    pub catalog: AgyCatalog,
    pub source: &'static str,
    pub fetched_at_unix_secs: Option<u64>,
    pub last_error: Option<String>,
    pub unmatched_seats: Vec<String>,
    pub dropped_seats: Vec<String>,
}

#[derive(Clone)]
struct RawCatalogCache {
    models: Vec<GatewayModel>,
    source: &'static str,
    fetched_at_instant: Option<Instant>,
    fetched_at_unix_secs: Option<u64>,
    last_error: Option<String>,
}

#[derive(Clone)]
pub struct CatalogStore {
    client: reqwest::Client,
    upstream_url: String,
    cache_ttl: Duration,
    keys: KeyResolver,
    models_file: Option<PathBuf>,
    cache: Arc<RwLock<RawCatalogCache>>,
    refresh_lock: Arc<Mutex<()>>,
    last_seat_warning: Arc<std::sync::Mutex<(Vec<String>, Vec<String>)>>,
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl CatalogStore {
    pub fn new(
        client: reqwest::Client,
        upstream_url: String,
        cache_ttl: Duration,
        keys: KeyResolver,
    ) -> Self {
        Self {
            client,
            upstream_url,
            cache_ttl,
            keys,
            models_file: None,
            cache: Arc::new(RwLock::new(RawCatalogCache {
                models: fallback_models(),
                source: "fallback",
                fetched_at_instant: None,
                fetched_at_unix_secs: None,
                last_error: None,
            })),
            refresh_lock: Arc::new(Mutex::new(())),
            last_seat_warning: Arc::new(std::sync::Mutex::new((Vec::new(), Vec::new()))),
        }
    }

    pub fn with_models_file(mut self, path: PathBuf) -> Self {
        self.models_file = Some(path);
        self
    }

    fn materialize(&self, raw: &RawCatalogCache) -> CatalogSnapshot {
        let seats = self
            .models_file
            .as_deref()
            .and_then(read_seats_file)
            .unwrap_or_else(default_seats);
        let built = build_catalog_with_diagnostics(&raw.models, &seats);
        self.log_seat_warnings_if_changed(&built.unmatched_seats, &built.dropped_seats);
        CatalogSnapshot {
            catalog: built.catalog,
            source: raw.source,
            fetched_at_unix_secs: raw.fetched_at_unix_secs,
            last_error: raw.last_error.clone(),
            unmatched_seats: built.unmatched_seats,
            dropped_seats: built.dropped_seats,
        }
    }

    fn log_seat_warnings_if_changed(&self, unmatched: &[String], dropped: &[String]) {
        let Ok(mut prev) = self.last_seat_warning.lock() else {
            return;
        };
        if prev.0.as_slice() == unmatched && prev.1.as_slice() == dropped {
            return;
        }
        *prev = (unmatched.to_vec(), dropped.to_vec());
        if !unmatched.is_empty() {
            warn!(unmatched_seats = ?unmatched, "models seat list contains unmatched patterns");
        }
        if !dropped.is_empty() {
            warn!(dropped_seats = ?dropped, "models seat list exceeded 32-slot custom model limit");
        }
    }

    pub async fn snapshot(&self) -> CatalogSnapshot {
        let raw = self.cache.read().await.clone();
        self.materialize(&raw)
    }

    pub fn spawn_initial_warm(&self) {
        let store = self.clone();
        tokio::spawn(async move {
            let snap = store.get(true, None).await;
            info!(
                source = snap.source,
                models = snap.catalog.list.len(),
                error = snap.last_error.as_deref(),
                "initial catalog ready"
            );
        });
    }

    /// Return the Antigravity catalog using stale-while-revalidate semantics:
    /// - Fresh warm cache: returns immediately (re-reading the seat list file).
    /// - Expired warm cache (`!force`): returns cached catalog immediately and
    ///   triggers a singleflight background refresh.
    /// - Cold cache or `force` (`?refresh=1`): awaits singleflight refresh.
    pub async fn get(&self, force: bool, request_auth: Option<&str>) -> CatalogSnapshot {
        if !force {
            let current = self.cache.read().await.clone();
            if let Some(fetched) = current.fetched_at_instant {
                if fetched.elapsed() >= self.cache_ttl
                    && let Ok(guard) = self.refresh_lock.clone().try_lock_owned()
                {
                    let store = self.clone();
                    let auth = request_auth.map(str::to_owned);
                    tokio::spawn(async move {
                        let _guard = guard;
                        let _ = store.fetch_and_store(auth.as_deref(), false).await;
                    });
                }
                return self.materialize(&current);
            }
        }

        let _guard = self.refresh_lock.lock().await;
        if !force {
            let current = self.cache.read().await.clone();
            if current
                .fetched_at_instant
                .is_some_and(|fetched| fetched.elapsed() < self.cache_ttl)
            {
                return self.materialize(&current);
            }
        }
        let updated = self.fetch_and_store(request_auth, force).await;
        self.materialize(&updated)
    }

    async fn fetch_and_store(&self, request_auth: Option<&str>, force: bool) -> RawCatalogCache {
        if force
            && request_auth.is_none_or(|h| h.trim().is_empty() || crate::auth::is_sentinel_token(h))
        {
            self.keys.invalidate().await;
        }
        let Some((auth_header, used_cached_key)) = self.keys.bearer_header(request_auth).await
        else {
            let mut current = self.cache.write().await;
            current.last_error = Some("no gateway API key available".into());
            warn!("catalog refresh failed: no gateway API key available");
            return current.clone();
        };

        let url = format!("{}/v1/models", self.upstream_url);
        let result = self
            .client
            .get(&url)
            .header(http::header::AUTHORIZATION, auth_header)
            .header(http::header::ACCEPT, "application/json")
            .timeout(CATALOG_FETCH_TIMEOUT)
            .send()
            .await;

        let mut invalidate_key = false;
        let updated = {
            let mut current = self.cache.write().await;
            match result {
                Ok(resp) if resp.status().is_success() => {
                    match resp.json::<GatewayModelsResponse>().await {
                        Ok(parsed) => {
                            current.models = parsed.data;
                            current.source = "gateway";
                            current.fetched_at_instant = Some(Instant::now());
                            current.fetched_at_unix_secs = Some(unix_now_secs());
                            current.last_error = None;
                        }
                        Err(err) => {
                            let msg = format!(
                                "failed to parse upstream /v1/models: {}",
                                format_error_chain(&err)
                            );
                            warn!(url = %url, error = %msg, "catalog parse error");
                            current.last_error = Some(msg);
                        }
                    }
                }
                Ok(resp) => {
                    let status = resp.status();
                    if status == StatusCode::UNAUTHORIZED && used_cached_key {
                        invalidate_key = true;
                    }
                    let msg = format!("upstream /v1/models returned HTTP {}", status.as_u16());
                    warn!(url = %url, status = status.as_u16(), "catalog HTTP error");
                    current.last_error = Some(msg);
                }
                Err(err) => {
                    let msg = format!(
                        "upstream /v1/models request failed: {}",
                        format_error_chain(&err)
                    );
                    warn!(url = %url, error = %msg, "catalog request error");
                    current.last_error = Some(msg);
                }
            }
            current.clone()
        };

        if invalidate_key {
            warn!("upstream /v1/models returned 401; invalidating cached API key");
            self.keys.invalidate().await;
        }
        updated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::HeaderMap, routing::get};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn hot_reloads_models_file_without_refetching_upstream() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let upstream = Router::new().route(
            "/v1/models",
            get(move || {
                let hits = hits_clone.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "data": [
                            {
                                "id": "google/gemini-4-neon",
                                "name": "Gemini 4 Neon",
                                "type": "language",
                                "released": 100,
                                "tags": ["reasoning", "vision"],
                                "reasoning_options": [{"type": "effort", "values": ["low", "medium", "high", "xhigh"]}],
                                "context_window": 1_000_000,
                                "max_tokens": 65_536
                            },
                            {
                                "id": "google/gemini-helium",
                                "name": "Gemini Helium",
                                "type": "language",
                                "released": 200,
                                "tags": ["reasoning", "vision"],
                                "reasoning_options": [{"type": "effort", "values": ["minimal", "low", "medium", "high", "xhigh"]}],
                                "context_window": 1_048_576,
                                "max_tokens": 65_536
                            }
                        ]
                    }))
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let models_file = std::env::temp_dir().join(format!(
            "agy-proxy-models-test-{}.txt",
            std::process::id()
        ));
        std::fs::write(&models_file, "google/gemini-4-neon\n").unwrap();

        let store = CatalogStore::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            format!("http://{addr}"),
            Duration::from_secs(60),
            KeyResolver::with_static("test-key"),
        )
        .with_models_file(models_file.clone());

        let first = store.get(false, None).await;
        assert_eq!(first.catalog.list.len(), 4);
        assert_eq!(first.catalog.default_model_id, "google/gemini-4-neon-high");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Edit the models file and fetch again inside TTL: must reflect Helium immediately
        // without hitting upstream again.
        std::fs::write(&models_file, "google/gemini-helium\n").unwrap();
        let second = store.get(false, None).await;
        assert_eq!(second.catalog.default_model_id, "google/gemini-helium-high");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_file(&models_file);
    }

    #[tokio::test]
    async fn stale_while_revalidate_returns_warm_cache_immediately_and_refreshes_in_background() {
        let hits = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Notify::new());
        let release = gate.clone();
        let hits_clone = hits.clone();

        let upstream = Router::new().route(
            "/v1/models",
            get(move || {
                let hits = hits_clone.clone();
                let gate = gate.clone();
                async move {
                    let n = hits.fetch_add(1, Ordering::SeqCst);
                    if n >= 1 {
                        gate.notified().await;
                    }
                    let id = if n == 0 {
                        "google/gemini-4-neon"
                    } else {
                        "google/gemini-5-neon"
                    };
                    Json(json!({
                        "data": [{
                            "id": id,
                            "name": id,
                            "type": "language",
                            "released": n as u64 + 1,
                            "tags": ["reasoning", "vision"],
                            "reasoning_options": [{"type": "effort", "values": ["low", "medium", "high", "xhigh"]}],
                            "context_window": 1_000_000,
                            "max_tokens": 65_536
                        }]
                    }))
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let store = CatalogStore::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            format!("http://{addr}"),
            Duration::from_millis(20),
            KeyResolver::with_static("test-key"),
        );

        let first = store.get(false, None).await;
        assert_eq!(first.source, "gateway");
        assert_eq!(first.catalog.default_model_id, "google/gemini-4-neon-high");

        tokio::time::sleep(Duration::from_millis(30)).await;
        let stale = tokio::time::timeout(Duration::from_millis(50), store.get(false, None))
            .await
            .expect("stale-while-revalidate must not block on upstream");
        assert_eq!(stale.catalog.default_model_id, "google/gemini-4-neon-high");

        release.notify_one();
        for _ in 0..20 {
            if store.snapshot().await.catalog.default_model_id == "google/gemini-5-neon-high" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            store.snapshot().await.catalog.default_model_id,
            "google/gemini-5-neon-high"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn unauthorized_catalog_fetch_invalidates_cached_key() {
        let upstream = Router::new().route(
            "/v1/models",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get(http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth == "Bearer key-v1" {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "data": [{
                                "id": "google/gemini-4-neon",
                                "name": "Gemini 4 Neon",
                                "type": "language",
                                "tags": ["reasoning"],
                                "reasoning_options": [{"type": "effort", "values": ["high"]}],
                                "context_window": 1_000_000,
                                "max_tokens": 65_536
                            }]
                        })),
                    )
                } else {
                    (StatusCode::UNAUTHORIZED, Json(json!({"error": "expired"})))
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let version = Arc::new(AtomicUsize::new(0));
        let version_clone = version.clone();
        let keys = KeyResolver::with_loader(move || {
            let v = version_clone.fetch_add(1, Ordering::SeqCst);
            Some(format!("key-v{v}"))
        });

        let store = CatalogStore::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            format!("http://{addr}"),
            Duration::from_secs(60),
            keys,
        );

        // First call gets key-v0 -> 401 -> invalidates cache.
        let first = store.get(false, None).await;
        assert_eq!(first.source, "fallback");
        assert!(first.last_error.as_deref().unwrap_or("").contains("401"));

        // Second call (still cold) loads key-v1 -> 200.
        let second = store.get(false, None).await;
        assert_eq!(second.source, "gateway");
        assert!(second.last_error.is_none());
    }
}

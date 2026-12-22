use super::stream::{MpscByteStream, StreamConfig};
use crate::{
    AppState, DEFAULT_MAX_BODY_BYTES, auth::KeyResolver, build_router,
    catalog::{AgyCatalog, CatalogStore},
    sse::SSE_HEARTBEAT_FRAME,
};
use axum::{
    Json, Router,
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderName, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bytes::Bytes;
use futures_util::TryStreamExt;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{Mutex, mpsc},
    time::timeout,
};
use tower::ServiceExt;

const STREAM: &str = "/v1beta/models/google/gemini-4-neon-high:streamGenerateContent?alt=sse";
const UNARY: &str = "/v1beta/models/google%2Fgemini-4-hydrogen-low:generateContent";
const SSE: [(HeaderName, &str); 1] = [(http::header::CONTENT_TYPE, "text/event-stream")];
const LIMIT: Duration = Duration::from_secs(3);

async fn proxy(upstream: Router, delay: Duration, idle: Duration, max: usize) -> Router {
    proxy_with_upstream_idle(upstream, delay, idle, Some(Duration::from_secs(120)), max).await
}

async fn proxy_with_upstream_idle(
    upstream: Router,
    delay: Duration,
    idle: Duration,
    upstream_idle_timeout: Option<Duration>,
    max: usize,
) -> Router {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_url = format!("http://{}/coding-agent", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let keys = KeyResolver::with_static("mock");
    let catalog = CatalogStore::new(
        client.clone(),
        upstream_url.clone(),
        Duration::from_secs(60),
        keys.clone(),
    );
    build_router(AppState {
        client,
        upstream_url,
        keys,
        catalog,
        stream: StreamConfig {
            early_sse_delay: (!delay.is_zero()).then_some(delay),
            heartbeat_interval: idle,
            upstream_idle_timeout,
        },
        max_body_bytes: max,
    })
}

async fn request(app: &Router, path: &str, body: Value) -> Response {
    let req = Request::post(path)
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(http::header::AUTHORIZATION, "Bearer mock-client")
        .body(Body::from(body.to_string()))
        .unwrap();
    timeout(LIMIT, app.clone().oneshot(req))
        .await
        .unwrap()
        .unwrap()
}

async fn body(resp: Response) -> String {
    let bytes = timeout(
        LIMIT,
        axum::body::to_bytes(resp.into_body(), DEFAULT_MAX_BODY_BYTES),
    )
    .await
    .unwrap()
    .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn captured_media_replay_and_unary_search_target_only_responses() {
    let upstream = Router::new().route("/coding-agent/v1/responses",post(|uri: http::Uri, headers: HeaderMap, Json(req):Json<Value>| async move {
        assert!(uri.query().is_none());
        assert_eq!(headers[http::header::AUTHORIZATION],"Bearer mock-client");
        assert_eq!(req["include"],json!(["reasoning.encrypted_content"]));
        assert_eq!(req["store"],false);
        assert_eq!(req["caching"],"auto");
        assert_eq!(req["input"][0],json!({"type":"message","role":"developer","content":[{"type":"input_text","text":"system"}]}));
        assert!(req.get("instructions").is_none());
        if req["stream"] == true {
            assert_eq!(req["model"],"google/gemini-4-neon");
            assert_eq!(req["reasoning"]["effort"],"high");
            assert_eq!(req["max_output_tokens"],65536);
            let input = &req["input"];
            assert_eq!(input[2]["content"][0]["text"],"inspect");
            for (i,ext) in [(0,"png"),(1,"pdf")] {
                assert_eq!(input[3+i]["call_id"],format!("call_agy_{i}"));
                assert_eq!(input[3+i]["call_id"],input[5+i]["call_id"]);
                assert!(input[3+i].get("encrypted_content").is_none());
                assert_eq!(input[5+i]["output"][0]["text"],ext);
            }
            assert_eq!(input[5]["output"][1]["image_url"],"data:image/png;base64,AA+/==");
            assert_eq!(input[6]["output"][1]["file_data"],"data:application/pdf;base64,JVBERg==");
            let message = json!({"type":"message","content":[{"type":"output_text","text":"visible"}]});
            let terminal = json!({"type":"response.completed","response":{"output":[message]}});
            return (SSE,format!("data: {{\"type\":\"response.output_text.delta\",\"delta\":\"visible\",\"output_index\":0}}\n\ndata: {terminal}\n\n")).into_response();
        }
        assert_eq!(req["stream"],false);
        assert_eq!(req["model"],"google/gemini-4-hydrogen");
        assert_eq!(req["reasoning"]["effort"],"low");
        assert!(req.get("max_output_tokens").is_none());
        assert_eq!(req["tools"],json!([{"type":"web_search"}]));
        Json(json!({"status":"completed","output":[{"type":"web_search_call"},{"type":"message","content":[{"type":"output_text","text":"answer"}]}],
            "provider_metadata":{"google":{"groundingMetadata":{"groundingChunks":[{"web":{"uri":"https://example.org"}}]}}},
            "usage":{"input_tokens":10,"output_tokens":8,"output_tokens_details":{"reasoning_tokens":3}}})).into_response()
    }));
    let app = proxy(upstream, LIMIT, LIMIT, DEFAULT_MAX_BODY_BYTES).await;
    let system = json!({"parts":[{"text":"system"}]});
    let resp = request(&app, STREAM,json!({"systemInstruction":system,"generationConfig":{"maxOutputTokens":65536,"thinkingConfig":{"thinkingBudget":16384}},"contents":[
        {"role":"user","parts":[{"text":"read"}]},
        {"role":"model","parts":[{"thought":true,"text":"inspect"},{"functionCall":{"name":"read_file","args":{"path":"a.png"}},"thoughtSignature":"Zm9yZWlnbg=="},{"functionCall":{"name":"read_file","args":{"path":"a.pdf"}}}]},
        {"role":"user","parts":[{"functionResponse":{"name":"read_file","response":{"output":"png"},"parts":[{"inlineData":{"mimeType":"image/png; charset=utf-8","data":"AA+/=="}}]}},{"functionResponse":{"name":"read_file","response":{"output":"pdf"},"parts":[{"inlineData":{"mimeType":"application/pdf","data":"JVBERg=="}}]}}]}
    ]})).await;
    assert_eq!(resp.status(), 200);
    let wire = body(resp).await;
    assert_eq!(wire.matches("visible").count(), 1);
    assert_eq!(wire.matches("STOP").count(), 1);
    let resp = request(&app,UNARY,json!({"systemInstruction":system,"contents":[{"role":"user","parts":[{"text":"query"}]}],"tools":[{"googleSearch":{"enhancedContent":{"imageSearch":{}}}}],"generationConfig":{"candidateCount":1}})).await;
    assert_eq!(resp.status(), 200);
    let result: Value = serde_json::from_str(&body(resp).await).unwrap();
    assert_eq!(
        result["candidates"][0]["groundingMetadata"]["groundingChunks"][0]["web"]["uri"],
        "https://example.org"
    );
    assert_eq!(result["usageMetadata"]["candidatesTokenCount"], 5);
}

#[tokio::test]
async fn claude_stream_to_replayed_tool_and_png() {
    let upstream = Router::new().route("/coding-agent/v1/responses",post(|Json(req):Json<Value>| async move {
        assert_eq!(req["model"],"anthropic/claude-opus-5.5");
        assert_eq!(req["max_output_tokens"],128000);
        let input = &req["input"];
        if input.as_array().unwrap().len() == 1 {
            let terminal = json!({"type":"response.completed","response":{"output":[{"type":"reasoning","encrypted_content":"sig_claude","content":[{"type":"reasoning_text","text":"check  "}]},{"type":"function_call","name":"read_file","arguments":"{}"}]}});
            return (SSE,format!("data: {{\"type\":\"response.reasoning.delta\",\"delta\":\"check  \"}}\n\ndata: {terminal}\n\n"));
        }
        assert_eq!(input[1],json!({"type":"reasoning","content":[{"type":"reasoning_text","text":"check  "}],"encrypted_content":"sig_claude"}));
        assert!(input[2].get("encrypted_content").is_none());
        assert_eq!(input[2]["call_id"],input[3]["call_id"]);
        assert_eq!(input[3]["output"][1]["image_url"],"data:image/png;base64,AQID");
        (SSE,"data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n".to_string())
    }));
    let app = proxy(upstream, LIMIT, LIMIT, DEFAULT_MAX_BODY_BYTES).await;
    let path = "/v1beta/models/anthropic/claude-opus-5.5-high:streamGenerateContent?alt=sse";
    let mut req = json!({"contents":[{"role":"user","parts":[{"text":"inspect"}]}],"generationConfig":{"maxOutputTokens":128000,"thinkingConfig":{"thinkingBudget":16384}}});
    let wire = body(request(&app, path, req.clone()).await).await;
    let mut parts = Vec::new();
    for frame in wire.split_terminator("\n\n") {
        let chunk: Value = serde_json::from_str(frame.strip_prefix("data: ").unwrap()).unwrap();
        parts.extend_from_slice(
            chunk["candidates"][0]["content"]["parts"]
                .as_array()
                .unwrap(),
        );
    }
    assert!(parts[1]["thoughtSignature"].is_string());
    req["contents"].as_array_mut().unwrap().extend([
        json!({"role":"model","parts":parts}),
        json!({"role":"user","parts":[{"functionResponse":{"name":"read_file","response":{"output":"image"},"parts":[{"inlineData":{"mimeType":"image/png","data":"AQID"}}]}}]})
    ]);
    assert!(body(request(&app, path, req).await).await.contains("STOP"));
}

#[tokio::test]
async fn passthrough_streams_non_gemini_routes_untouched_and_serves_catalog_and_health() {
    let upstream = Router::new()
        .route(
            "/coding-agent/v1/models",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers[http::header::AUTHORIZATION], "Bearer mock");
                Json(json!({
                    "data": [{
                        "id": "google/gemini-4-neon",
                        "name": "Gemini 4 Neon",
                        "type": "language",
                        "tags": ["reasoning", "vision"],
                        "reasoning_options": [{"type": "effort", "values": ["low", "medium", "high", "xhigh"]}],
                        "context_window": 1_000_000,
                        "max_tokens": 1_000_000
                    }]
                }))
            }),
        )
        .route(
            "/coding-agent/v1/responses",
            post(|uri: http::Uri, raw: Bytes| async move {
                assert_eq!(uri.query(), Some("original=true"));
                let req: Value = serde_json::from_slice(&raw).unwrap();
                // Pure transparent passthrough: body must arrive untouched.
                assert_eq!(req["model"], "google/gemini-4-neon-high");
                assert!(req.get("reasoning_effort").is_none());
                Json(json!({"output":[],"status":"completed"}))
            }),
        );
    let app = proxy(upstream, LIMIT, LIMIT, 4096).await;

    // 1. /catalog.json fetches from /v1/models using fallback KeyResolver auth.
    let cat_resp = timeout(
        LIMIT,
        app.clone()
            .oneshot(Request::get("/catalog.json").body(Body::empty()).unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(cat_resp.status(), 200);
    assert_eq!(cat_resp.headers()["x-catalog-source"], "gateway");
    let cat: AgyCatalog = serde_json::from_str(&body(cat_resp).await).unwrap();
    assert_eq!(cat.default_model_id, "google/gemini-4-neon-high");
    assert_eq!(cat.list.len(), 4);

    // 2. /health reflects clean genai config without obsolete webSearchTool.
    let health_resp = timeout(
        LIMIT,
        app.clone()
            .oneshot(Request::get("/health").body(Body::empty()).unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    let health: Value = serde_json::from_str(&body(health_resp).await).unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["catalogSource"], "gateway");
    assert_eq!(health["modelCount"], 4);
    assert_eq!(health["upstreamIdleTimeoutSecs"], 120);
    assert!(health["unmatchedSeats"].is_array());
    assert_eq!(health["droppedSeats"], json!([]));
    assert!(health.get("webSearchTool").is_none());

    // 3. Non-Gemini POST /v1/responses passes query and body untouched.
    let resp = request(
        &app,
        "/v1/responses?original=true",
        json!({"model":"google/gemini-4-neon-high","input":"test"}),
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&body(resp).await).unwrap(),
        json!({"output":[],"status":"completed"})
    );
}

#[tokio::test]
async fn local_actions_errors_and_concurrent_body_limit() {
    let app = proxy(Router::new(), LIMIT, LIMIT, 1024).await;
    let ack = request(&app, "/v1beta:fetchDefaultConfig", json!({})).await;
    assert_eq!(body(ack).await, "{}");
    for (path, req) in [
        ("/v1beta/models/m:unknown", json!({})),
        (
            UNARY,
            json!({"contents":[{"parts":[{"fileData":{"fileUri":"gs://bucket/file"}}]}]}),
        ),
    ] {
        let resp = request(&app, path, req).await;
        assert_eq!(resp.status(), 400);
        let text = body(resp).await;
        assert!(text.contains("INVALID_ARGUMENT"));
        assert!(!text.ends_with("\n\n"));
    }
    let large = json!({"contents":[{"parts":[{"inlineData":{"mimeType":"image/png","data":"A".repeat(1024*1024)}}]}]});
    let (one, two) = tokio::join!(
        request(&app, UNARY, large.clone()),
        request(&app, STREAM, large)
    );
    for resp in [one, two] {
        assert_eq!(resp.status(), 413);
        assert!(body(resp).await.contains("AGY_PROXY_MAX_BODY_BYTES=1024"));
    }
}

#[tokio::test]
async fn fast_http_error_is_json_and_late_error_follows_heartbeat() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let release = gate.clone();
    let upstream = Router::new().route(
        "/coding-agent/v1/responses",
        post(move |Json(req): Json<Value>| {
            let gate = gate.clone();
            async move {
                if req["input"][0]["content"][0]["text"] == "slow" {
                    gate.notified().await;
                }
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"message":"busy","code":"500"}})),
                )
            }
        }),
    );
    let app = proxy(
        upstream,
        Duration::from_millis(100),
        Duration::from_millis(20),
        4096,
    )
    .await;
    let expected = json!({"error":{"message":"busy","code":429,"status":"RESOURCE_EXHAUSTED"}});
    for path in [UNARY, STREAM] {
        let resp = request(&app, path, json!({"contents":[]})).await;
        assert_eq!(resp.status(), 429);
        let raw = body(resp).await;
        assert!(!raw.ends_with("\n\n"));
        assert_eq!(serde_json::from_str::<Value>(&raw).unwrap(), expected);
    }
    let resp = request(
        &app,
        STREAM,
        json!({"contents":[{"parts":[{"text":"slow"}]}]}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["x-agy-proxy-early-sse"], "true");
    let mut stream = resp.into_body().into_data_stream();
    for _ in 0..2 {
        assert_eq!(
            timeout(LIMIT, stream.try_next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            SSE_HEARTBEAT_FRAME
        );
    }
    release.notify_one();
    let rest = timeout(LIMIT, async {
        let mut frames = Vec::new();
        while let Some(frame) = stream.try_next().await.unwrap() {
            if frame != SSE_HEARTBEAT_FRAME {
                frames.push(frame);
            }
        }
        frames
    })
    .await
    .unwrap();
    assert_eq!(rest.len(), 1);
    assert!(rest[0].ends_with(b"\n\n"));
    assert_eq!(serde_json::from_slice::<Value>(&rest[0]).unwrap(), expected);
}

async fn controlled_stream(idle: Duration) -> (mpsc::Sender<Result<Bytes, std::io::Error>>, Body) {
    let (tx, rx) = mpsc::channel(16);
    let receiver = Arc::new(Mutex::new(Some(rx)));
    let upstream = Router::new().route(
        "/coding-agent/v1/responses",
        post(move || {
            let receiver = receiver.clone();
            async move {
                (
                    SSE,
                    Body::from_stream(MpscByteStream(receiver.lock().await.take().unwrap())),
                )
            }
        }),
    );
    let app = proxy(upstream, LIMIT, idle, 4096).await;
    let resp = request(&app, STREAM, json!({"contents":[]})).await;
    assert_eq!(resp.status(), 200);
    (tx, resp.into_body())
}

#[tokio::test]
async fn idle_heartbeat_ignores_upstream_comments_and_busy_argument_deltas() {
    let (tx, body) = controlled_stream(Duration::from_millis(80)).await;
    let mut downstream = body.into_data_stream();
    let ignored = Bytes::from_static(
        b": heartbeat\n\ndata: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"a\"}\n\n",
    );
    tx.send(Ok(ignored.clone())).await.unwrap();
    assert!(
        timeout(Duration::from_millis(20), downstream.try_next())
            .await
            .is_err()
    );
    let writer = tokio::spawn(async move {
        while tx.send(Ok(ignored.clone())).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let frame = timeout(LIMIT, downstream.try_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(frame, SSE_HEARTBEAT_FRAME);
    drop(downstream);
    timeout(LIMIT, writer).await.unwrap().unwrap();
}

#[tokio::test]
async fn disconnect_cancels_silent_upstream_without_waiting_for_heartbeat() {
    let (tx, body) = controlled_stream(Duration::from_secs(60)).await;
    assert!(!tx.is_closed());
    drop(body);
    timeout(LIMIT, tx.closed()).await.unwrap();
}

#[tokio::test]
async fn eof_and_body_read_error_never_synthesize_completion() {
    for read_error in [false, true] {
        let (tx, body) = controlled_stream(LIMIT).await;
        let mut downstream = body.into_data_stream();
        tx.send(Ok(Bytes::from_static(
            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
        )))
        .await
        .unwrap();
        assert!(
            downstream
                .try_next()
                .await
                .unwrap()
                .unwrap()
                .starts_with(b"data: ")
        );
        if read_error {
            tx.send(Err(std::io::Error::other("broken stream")))
                .await
                .unwrap();
        }
        drop(tx);
        let frame = timeout(LIMIT, downstream.try_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&frame).unwrap()["error"]["code"],
            502
        );
        assert!(downstream.try_next().await.unwrap().is_none());
    }
}

#[tokio::test]
async fn upstream_silence_emits_504_instead_of_heartbeating_forever() {
    let (_tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let receiver = Arc::new(Mutex::new(Some(rx)));
    let upstream = Router::new().route(
        "/coding-agent/v1/responses",
        post(move || {
            let receiver = receiver.clone();
            async move {
                (
                    SSE,
                    Body::from_stream(MpscByteStream(receiver.lock().await.take().unwrap())),
                )
            }
        }),
    );
    let app = proxy_with_upstream_idle(
        upstream,
        LIMIT,
        Duration::from_millis(25),
        Some(Duration::from_millis(90)),
        4096,
    )
    .await;
    let resp = request(&app, STREAM, json!({"contents":[]})).await;
    assert_eq!(resp.status(), 200);
    let mut downstream = resp.into_body().into_data_stream();
    let mut heartbeats = 0usize;
    let mut err_frame = None;
    while let Some(frame) = timeout(LIMIT, downstream.try_next()).await.unwrap().unwrap() {
        if frame == SSE_HEARTBEAT_FRAME {
            heartbeats += 1;
        } else {
            err_frame = Some(frame);
            break;
        }
    }
    assert!(heartbeats >= 1, "expected at least one heartbeat before 504");
    let parsed: Value = serde_json::from_slice(&err_frame.expect("missing 504 frame")).unwrap();
    assert_eq!(parsed["error"]["code"], 504);
    assert_eq!(parsed["error"]["status"], "DEADLINE_EXCEEDED");
}

#[tokio::test]
async fn sentinel_api_key_headers_resolve_from_key_resolver_across_routes() {
    let upstream = Router::new()
        .route(
            "/coding-agent/v1/models",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers[http::header::AUTHORIZATION], "Bearer mock");
                Json(json!({
                    "data": [{
                        "id": "google/gemini-4-neon",
                        "name": "Gemini 4 Neon",
                        "type": "language",
                        "tags": ["reasoning"],
                        "reasoning_options": [{"type": "effort", "values": ["high"]}],
                        "context_window": 1_000_000,
                        "max_tokens": 1_000_000
                    }]
                }))
            }),
        )
        .route(
            "/coding-agent/v1/responses",
            post(|headers: HeaderMap| async move {
                assert_eq!(headers[http::header::AUTHORIZATION], "Bearer mock");
                assert!(headers.get("x-goog-api-key").is_none());
                Json(json!({
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "content": [{"type": "output_text", "text": "ok"}]
                    }]
                }))
            }),
        );
    let app = proxy(upstream, LIMIT, LIMIT, 4096).await;

    let cat_resp = timeout(
        LIMIT,
        app.clone().oneshot(
            Request::get("/catalog.json?refresh=1")
                .header(http::header::AUTHORIZATION, "Bearer local-keychain-proxy")
                .body(Body::empty())
                .unwrap(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(cat_resp.status(), 200);
    assert_eq!(cat_resp.headers()["x-catalog-source"], "gateway");

    let gemini_resp = timeout(
        LIMIT,
        app.clone().oneshot(
            Request::post("/v1beta/models/google/gemini-4-neon-high:generateContent")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, "Bearer local-keychain-proxy")
                .header("x-goog-api-key", "local-keychain-proxy")
                .body(Body::from(json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]}).to_string()))
                .unwrap(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(gemini_resp.status(), 200);
    assert!(body(gemini_resp).await.contains("ok"));
}

#[tokio::test]
async fn upstream_401_invalidates_cached_key_for_next_request() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let upstream = Router::new().route(
        "/coding-agent/v1/responses",
        post(|headers: HeaderMap| async move {
            let auth = headers
                .get(http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if auth == "Bearer rotated-v1" {
                (
                    StatusCode::OK,
                    Json(json!({
                        "status": "completed",
                        "output": [{"type": "message", "content": [{"type": "output_text", "text": "rotated"}]}]
                    })),
                )
            } else {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({"error": {"message": "key expired"}})),
                )
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_url = format!("http://{}/coding-agent", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = calls.clone();
    let keys = KeyResolver::with_loader(move || {
        let v = calls_clone.fetch_add(1, Ordering::SeqCst);
        Some(format!("rotated-v{v}"))
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let catalog = CatalogStore::new(
        client.clone(),
        upstream_url.clone(),
        Duration::from_secs(60),
        keys.clone(),
    );
    let app = build_router(AppState {
        client,
        upstream_url,
        keys,
        catalog,
        stream: StreamConfig {
            early_sse_delay: Some(LIMIT),
            heartbeat_interval: LIMIT,
            upstream_idle_timeout: Some(Duration::from_secs(120)),
        },
        max_body_bytes: DEFAULT_MAX_BODY_BYTES,
    });

    let send_sentinel = || async {
        timeout(
            LIMIT,
            app.clone().oneshot(
                Request::post(UNARY)
                    .header(http::header::CONTENT_TYPE, "application/json")
                    .header(http::header::AUTHORIZATION, "Bearer local-keychain-proxy")
                    .body(Body::from(
                        json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]}).to_string(),
                    ))
                    .unwrap(),
            ),
        )
        .await
        .unwrap()
        .unwrap()
    };

    let first = send_sentinel().await;
    assert_eq!(first.status(), 401);
    let second = send_sentinel().await;
    assert_eq!(second.status(), 200);
    assert!(body(second).await.contains("rotated"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

# agy-gateway-proxy

Cargo workspace bridging **Antigravity Enterprise Gateway** (`wireProtocol: "genai"`) to **Vercel AI Gateway** (`POST /v1/responses`), split into two crates:

- **`crates/agy-gateway-proxy`** — pure HTTP/translation proxy and dynamic `/catalog.json` server (platform-neutral, with macOS Keychain secret lookup isolated behind `#[cfg(target_os = "macos")]`).
- **`crates/agy-gateway-ctl`** — cross-platform lifecycle, session-env, and health CLI (`install`, `ensure-env`, `status`/`doctor`, `env`, `uninstall`) behind an explicit `Platform` backend (`platform/macos.rs` first, ready for Linux/Windows backends).

## Quickstart (macOS)

1. **Store your Vercel AI Gateway API key** in macOS Keychain (so client apps and shell environments never hold the real secret):

   ```sh
   security add-generic-password -U -a "$USER" -s "Vercel AI Gateway" -w "<your-ai-gateway-api-key>"
   ```

   *(On Linux or headless environments, pass `AGY_GATEWAY_UPSTREAM_API_KEY` to `agy-gateway-proxy` instead.)*

2. **Install the binaries and background services** (`~/.local/bin/agy-gateway-{proxy,ctl}`, shell shims `~/.local/lib/agy-{gateway,personal}-env.sh`, and LaunchAgents `dev.agy-gateway.{proxy,env}`):

   **Prebuilt binaries (recommended once a release is published):**

   ```sh
   curl --proto '=https' --tlsv1.2 -LsSf https://github.com/wycats/agy-gateway-proxy/releases/latest/download/agy-gateway-proxy-installer.sh | sh
   agy-gateway-ctl install
   ```

   *(Update prebuilt binaries later with `agy-gateway-proxy-update`, then re-run `agy-gateway-ctl install --no-relaunch` to restart the daemon. Signed Windows `.msi` installers are also attached to GitHub Releases.)*

   **Or build and install from source:**

   ```sh
   ./scripts/install.sh
   ```

   Make sure `~/.local/bin` is on your `PATH`.

3. **Point Antigravity's model catalog at the local proxy** in `~/.gemini/config/config.json`:

   ```json
   {
     "models": {
       "listSource": "http://127.0.0.1:18432/catalog.json"
     }
   }
   ```

   *(Optional)* Customize the ordered seat list in `~/.config/agy-gateway-proxy/models.txt` (hot-read on every `/catalog.json` request; falls back to built-in seats if omitted).

4. *(Optional)* **Load gateway env in interactive shells** by sourcing the installed shim from `~/.zshrc` (skipping when `AGY_PERSONAL_MODE=1`):

   ```sh
   if [ "${AGY_PERSONAL_MODE:-0}" != "1" ] && [ -r "$HOME/.local/lib/agy-gateway-env.sh" ]; then
     . "$HOME/.local/lib/agy-gateway-env.sh"
     agy_load_gateway_env
   fi
   ```

   To opt a single shell out into personal Google Antigravity mode:

   ```sh
   eval "$(agy-gateway-ctl env --personal)"
   ```

5. **Verify health**:

   ```sh
   agy-gateway-ctl status
   ```

## What `agy-gateway-proxy` does

1. **Dynamic model catalog (`/catalog.json`)**: Queries `$AGY_GATEWAY_UPSTREAM_URL/v1/models` with a 15-minute **stale-while-revalidate** cache (singleflight background refresh when warm and expired, synchronous on `?refresh=1` or cold start, built-in offline fallback) and hydrates an ordered seat list (`~/.config/agy-gateway-proxy/models.txt`, hot-read on every request) within Antigravity's 32 custom-model slot limit. Each seat can be an exact slug (`google/gemini-helium`) or a `*` family selector (`anthropic/claude-opus-*`, `openai/gpt-*-astra`) that resolves to the newest non-fast release by `released`, expanding efforts directly from `/v1/models`'s `reasoning_options` (with optional per-line overrides). Unmatched patterns and >32-slot overflows are surfaced in `/health` (`unmatchedSeats`, `droppedSeats`) and logged on change.
2. **Gemini (`genai`) ↔ Gateway `/v1/responses` translation**: Translates `POST /v1beta/models/{model}:generateContent` and `:streamGenerateContent?alt=sse` (plus `%2F`-encoded IDs, Vertex `/v1beta1/projects/{project}/locations/{location}/publishers/{publisher}/models/{model}` paths, and local `/v1beta:*` telemetry/config acks) to Gateway `POST /v1/responses`:
   - **Reasoning effort**: Catalog effort suffixes (`-low`, `-medium`, `-high`, `-xhigh`, `-max`) strip cleanly from `model` and take precedence over `thinkingLevel`. Without either, a zero `thinkingBudget` selects `none`.
   - **Multimodal user & tool media**: Preserves images (`input_image`), PDFs, and video (`input_file` with clean MIME data URLs or HTTP(S) URLs) across user messages and `functionResponse.parts`, with turn-scoped FIFO call-ID reconciliation for Antigravity's ID-less parallel tool calls (returning HTTP 400 on ambiguous partial batches).
   - **Thought signatures & interleaved reasoning**: Text and thoughts stream immediately (`item_id`-deduped); executable `functionCall` parts wait for terminal `response.completed`/`response.incomplete` output so late signatures replay together in versioned `agyv1:` base64 `thoughtSignature` framing (preserving redacted/interleaved thinking order via `before_non_thought`).
   - **Native Google Search grounding**: Maps `googleSearch`/`googleSearchRetrieval` to `web_search` and lifts `provider_metadata.{google,vertex}.groundingMetadata` onto Gemini candidates.
   - **Proto schema & structured output**: Normalizes Antigravity's proto-style uppercase schema types (`OBJECT`, `STRING`, etc.), `nullable`, and stringified int64 bounds on tool declarations and `responseSchema`.
3. **Delayed-commit SSE, heartbeats, and native Antigravity error framing**:
   - Holds response headers up to **45s** (`AGY_PROXY_EARLY_SSE_DELAY_SECS`) so fast upstream errors preserve real HTTP status codes while clearing 60s client response-header timeouts.
   - After SSE commitment, emits `: heartbeat\n\n` every **15s** of downstream silence (reset only on downstream writes) and cuts off post-header upstream silence at **120s** (`AGY_PROXY_UPSTREAM_IDLE_TIMEOUT_SECS`) with an in-band 504.
   - Translates post-commit errors, truncated streams, and upstream timeouts into Antigravity's native raw-JSON in-band error format (`{"error":{"code":...,"message":...,"status":...}}\n\n`, never `data: {"error":...}` or fabricated `STOP`), and suppresses lone leading whitespace-only turns so Antigravity's continuation/retry hooks work reliably.
4. **Transparent passthrough, Keychain rotation & structured `tracing` logs**:
   - Non-Gemini paths (`GET /v1/models`, `POST /v1/responses`, etc.) stream untouched to `$AGY_GATEWAY_UPSTREAM_URL` with hop-by-hop stripping and auth fallback.
   - Loopback clients can send the non-secret sentinel `local-keychain-proxy` (in `Authorization` or `x-goog-api-key`) so the proxy injects the real credential without exposing secrets in client or session environments. Upstream `401` responses and `/catalog.json?refresh=1` automatically invalidate the cached credential so key rotation takes effect without restarting the daemon.
   - Uses `tracing` + `tracing-subscriber` on `stderr` with UTC timestamps and full error source chains (`RUST_LOG=agy_gateway_proxy=info` by default; set `RUST_LOG=agy_gateway_proxy=debug` for per-request timing/status logs).

## Endpoints

- `GET /health` — JSON health, streaming timeout settings, catalog cache status, and `unmatchedSeats` / `droppedSeats` diagnostics.
- `GET /catalog.json` (and `GET /`) — Antigravity `models.listSource` catalog JSON (`?refresh=1` invalidates the cached key and forces a blocking refresh).
- `POST /v1beta/models/{model}:generateContent` & `:streamGenerateContent` (and Vertex `v1beta1` / `/v1beta:*` acks) — translated Gemini inference routes.
- Other paths — transparent streaming passthrough to `$AGY_GATEWAY_UPSTREAM_URL`.

## `agy-gateway-ctl` commands

- `agy-gateway-ctl install [--proxy-bin <PATH>] [--no-relaunch]` — installs POSIX env shims (`~/.local/lib/agy-{gateway,personal}-env.sh`) and `$HOME`-templated OS services (`dev.agy-gateway.{proxy,env}` on macOS), configures session env, and verifies `/health`. When run from an installed bin directory (such as `~/.local/bin` via `dist`), registers services against the sibling `agy-gateway-proxy` in place; when run from a build directory or with `--proxy-bin`, atomically copies both binaries into `~/.local/bin`.
- `agy-gateway-ctl ensure-env [--dry-run] [--no-relaunch]` — sets session gateway env vars and gracefully relaunches desktop apps that started without `AGY_LLM_GATEWAY_URL` (skipping `AGY_PERSONAL_MODE=1`).
- `agy-gateway-ctl status` (alias `doctor`) — checks session env, background services, live `/health`, and desktop apps without disturbing running windows.
- `agy-gateway-ctl env [--personal]` — prints POSIX `export`/`unset` lines for shell evaluation.
- `agy-gateway-ctl uninstall` — unloads/removes services and clears session env vars.

## Environment variables

| Variable | Default | Purpose |
| :--- | :--- | :--- |
| `AGY_PROXY_BIND` | `127.0.0.1:18432` | Loopback bind address |
| `AGY_GATEWAY_UPSTREAM_URL` | `https://ai-gateway.vercel.sh/coding-agent` | Upstream Vercel AI Gateway base URL |
| `AGY_PROXY_MODELS_FILE` | `~/.config/agy-gateway-proxy/models.txt` | Ordered seat list (`<slug-or-glob> [effort1,effort2,...]`, `#` comments allowed); hot-read on `/catalog.json` |
| `AGY_PROXY_CACHE_TTL_SECS` | `900` | Upstream `/v1/models` stale-while-revalidate TTL in seconds |
| `AGY_PROXY_MAX_BODY_BYTES` | `67108864` (64 MiB) | Maximum incoming JSON body for Gemini translation; larger requests return HTTP 413 |
| `AGY_PROXY_EARLY_SSE_DELAY_SECS` | `45` | Seconds before committing local early `200 text/event-stream` + `: heartbeat` (`0` disables) |
| `AGY_PROXY_UPSTREAM_IDLE_TIMEOUT_SECS` | `120` | Seconds of post-header upstream silence on Gemini streams before emitting an in-band HTTP 504 (`0` disables) |
| `AGY_GATEWAY_UPSTREAM_API_KEY` | *(unset)* | Optional explicit upstream key (falls back to macOS Keychain on macOS) |
| `AGY_GATEWAY_KEYCHAIN_SERVICE` | `Vercel AI Gateway` | Keychain service name used when no `Authorization` header is present |
| `RUST_LOG` | `agy_gateway_proxy=info` | Tracing filter (`agy_gateway_proxy=debug` enables per-request timing/status logs) |

## Known Antigravity behavior

- **256k auto-compaction ceiling on `wireProtocol: "genai"`**: In Enterprise Gateway `genai` mode, Antigravity currently triggers auto-compaction (`CHECKPOINT`) at `256,000` prompt tokens regardless of `maxTokens` in `/catalog.json` (even for 1M-context models). This is enforced client-side by Antigravity rather than by `agy-gateway-proxy`.

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
./scripts/install.sh
```

## License

[MIT](LICENSE)

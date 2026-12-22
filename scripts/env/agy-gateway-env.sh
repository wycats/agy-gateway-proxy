# POSIX shell helper for Antigravity Enterprise Gateway -> Vercel AI Gateway.
# Source from a shell profile (e.g. ~/.zshrc) or wrapper scripts, then call
# `agy_load_gateway_env`. Uses a non-secret loopback sentinel by default so
# agy-gateway-proxy resolves the real Vercel AI Gateway key without exposing
# secrets in client environments.

agy_is_loopback_url() {
  case "${1:-}" in
    http://127.0.0.1|http://127.0.0.1:*|http://127.0.0.1/*|\
    https://127.0.0.1|https://127.0.0.1:*|https://127.0.0.1/*|\
    http://localhost|http://localhost:*|http://localhost/*|\
    https://localhost|https://localhost:*|https://localhost/*|\
    http://\[::1\]|http://\[::1\]:*|http://\[::1\]/*|\
    https://\[::1\]|https://\[::1\]:*|https://\[::1\]/*)
      return 0
      ;;
    *)
      return 1
      ;;
  esac
}

agy_load_gateway_env() {
  _caller="${1:-agy-gateway}"
  _keychain_service="${AGY_GATEWAY_KEYCHAIN_SERVICE:-Vercel AI Gateway}"

  AGY_LLM_GATEWAY_URL="${AGY_LLM_GATEWAY_URL:-http://127.0.0.1:18432}"
  AGY_LLM_GATEWAY_WIRE_PROTOCOL="${AGY_LLM_GATEWAY_WIRE_PROTOCOL:-genai}"

  if [ -z "${AGY_LLM_GATEWAY_API_KEY:-}" ]; then
    if agy_is_loopback_url "$AGY_LLM_GATEWAY_URL"; then
      AGY_LLM_GATEWAY_API_KEY="local-keychain-proxy"
    elif command -v security >/dev/null 2>&1; then
      AGY_LLM_GATEWAY_API_KEY="$(security find-generic-password -s "$_keychain_service" -w 2>/dev/null || true)"
      if [ -z "$AGY_LLM_GATEWAY_API_KEY" ]; then
        printf '%s: could not read Keychain item "%s"\n' "$_caller" "$_keychain_service" >&2
        return 1
      fi
    else
      printf '%s: AGY_LLM_GATEWAY_API_KEY must be set for non-loopback URL "%s"\n' "$_caller" "$AGY_LLM_GATEWAY_URL" >&2
      return 1
    fi
  fi

  unset AGY_PERSONAL_MODE
  export AGY_LLM_GATEWAY_API_KEY
  export AGY_LLM_GATEWAY_URL
  export AGY_LLM_GATEWAY_WIRE_PROTOCOL

  # Let ~/.gemini/config/config.json own `models.listSource` (pointing to the proxy's
  # /catalog.json) unless the caller explicitly sets AGY_LLM_GATEWAY_MODELS.
  if [ "${AGY_LLM_GATEWAY_MODELS+set}" = "set" ]; then
    if [ -z "$AGY_LLM_GATEWAY_MODELS" ]; then
      unset AGY_LLM_GATEWAY_MODELS
    else
      export AGY_LLM_GATEWAY_MODELS
    fi
  fi
}

#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

image="jev-code:smoke"
token="smoke-secret"
auth="Authorization: Bearer $token"
cid=""
tmpdir="$(mktemp -d)"

cleanup() {
  if [ -n "$cid" ]; then
    docker rm -f "$cid" >/dev/null 2>&1 || true
  fi
  rm -rf "$tmpdir"
}
trap cleanup EXIT

docker build --build-arg JEV_VERSION=smoke -t "$image" .

label="$(docker image inspect "$image" --format '{{index .Config.Labels "org.opencontainers.image.version"}}')"
[ "$label" = "smoke" ] || { echo "image label is $label, want smoke" >&2; exit 1; }

ver="$(docker run --rm "$image" --version)"
case "$ver" in
  "jev-code "*) ;;
  *) echo "jev-code --version printed unexpected output: $ver" >&2; exit 1 ;;
esac

cid="$(docker run -d \
  --read-only \
  --tmpfs /tmp \
  --tmpfs /workspace:rw,uid=65532,gid=65532 \
  --cap-drop ALL \
  --security-opt no-new-privileges:true \
  -p 127.0.0.1:0:8787 \
  -e "JEV_GATEWAY_TOKEN=$token" \
  "$image")"

port_line="$(docker port "$cid" 8787/tcp | head -n 1)"
host_port="${port_line##*:}"
[ -n "$host_port" ] || { echo "could not determine published port" >&2; docker logs "$cid" >&2; exit 1; }
base="http://127.0.0.1:${host_port}"

ready=0
for _ in $(seq 1 30); do
  if docker exec "$cid" /usr/local/bin/jev-code probe >/dev/null 2>&1 \
    && [ "$(curl -s -o /dev/null -w '%{http_code}' "$base/readyz")" = "200" ]; then
    ready=1
    break
  fi
  sleep 1
done
[ "$ready" = 1 ] || { echo "probe or /readyz never returned 200" >&2; docker logs "$cid" >&2; exit 1; }

health_status="$(curl -s -o /dev/null -w '%{http_code}' "$base/healthz")"
[ "$health_status" = "200" ] || { echo "GET /healthz returned $health_status, want 200" >&2; exit 1; }

unauth_status="$(curl -s -o /dev/null -w '%{http_code}' "$base/v1/ast")"
[ "$unauth_status" = "401" ] || { echo "GET /v1/ast without token returned $unauth_status, want 401" >&2; exit 1; }

ast_body="$(curl -fsS -H "$auth" "$base/v1/ast")"
for lang in python typescript; do
  case "$ast_body" in
    *"\"$lang\""*) ;;
    *) echo "GET /v1/ast missing $lang: $ast_body" >&2; exit 1 ;;
  esac
done

providers_body="$(curl -fsS -H "$auth" "$base/v1/providers")"
for provider in typesafe openai gemini cloudflare openai-compat; do
  case "$providers_body" in
    *"\"$provider\""*) ;;
    *) echo "GET /v1/providers missing $provider: $providers_body" >&2; exit 1 ;;
  esac
done

mcp_headers="$tmpdir/mcp-init.headers"
mcp_body="$tmpdir/mcp.body"
mcp_init_status="$(curl -sS -D "$mcp_headers" -o "$mcp_body" -w '%{http_code}' \
  -X POST "$base/mcp" \
  -H "$auth" \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"image-smoke","version":"1"}}}')"
[ "$mcp_init_status" = "200" ] || { echo "POST /mcp initialize returned $mcp_init_status, want 200: $(cat "$mcp_body")" >&2; exit 1; }

session_id="$(tr -d '\r' < "$mcp_headers" | awk 'tolower($0) ~ /^mcp-session-id:/ { sub(/^[^:]*:[[:space:]]*/, ""); print; exit }')"
mcp_args=(
  -sS
  -o "$mcp_body"
  -w '%{http_code}'
  -X POST "$base/mcp"
  -H "$auth"
  -H 'Content-Type: application/json'
  -H 'Accept: application/json, text/event-stream'
)
if [ -n "$session_id" ]; then
  mcp_args+=(-H "Mcp-Session-Id: $session_id")
fi
mcp_tools_status="$(curl "${mcp_args[@]}" -d '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}')"
[ "$mcp_tools_status" = "200" ] || { echo "POST /mcp tools/list returned $mcp_tools_status, want 200: $(cat "$mcp_body")" >&2; exit 1; }

mcp_tools_body="$(cat "$mcp_body")"
for tool in jev_decide jev_synth jev_ast_list jev_providers_list; do
  case "$mcp_tools_body" in
    *"\"$tool\""*) ;;
    *) echo "POST /mcp tools/list missing $tool: $mcp_tools_body" >&2; exit 1 ;;
  esac
done

echo "image smoke passed"

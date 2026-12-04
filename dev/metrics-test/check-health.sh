#!/bin/sh
#
# Probe Focus readiness: send a `focus-healthcheck` beam task and wait for the
# Succeeded result. Exit status is docker-compose HEALTHCHECK compatible:
#   0  Focus is up and answering beam tasks
#   1  Focus did not answer in time
# (exit code 2 is reserved by Docker, do not use)
#
# Same protocol and credentials as test-metrics.sh, but lighter: it only checks
# that Focus accepts input from Beam. Used as the container's healthcheck.
#
# Usage:
#   check-health.sh [PROXY_URL] [FOCUS_APP_ID] [APP_KEY] [options]
#   (or set PROXY_URL, FOCUS_APP_ID, APP_KEY as environment variables)
#
#   PROXY_URL     beam proxy REST endpoint (Focus's BEAM_PROXY_URL)
#   FOCUS_APP_ID  Focus's BEAM_APP_ID_LONG
#   APP_KEY       app secret the proxy accepts (Focus's API_KEY)
#
# Options:
#   -s <sender>   sender/requester app id; default: FOCUS_APP_ID (self-task,
#                 so only Focus's own key is needed)
#   -k            allow insecure HTTPS (self-signed cert), adds -k to curl
#   --ttl <dur>   task ttl; default: 30s
#   --wait <sec>  results long-poll wait_time per retry; default: 10s
#   -h, --help    show this help
#
# Environment:
#   Fallbacks for positional args: PROXY_URL, FOCUS_APP_ID, APP_KEY.
#   Also honored: SENDER_ID, TTL, WAIT_TIME, CURL_OPTS, DEBUG.
#   Set DEBUG=1 to see DNS resolution and a verbose connectivity preflight.
set -eu

usage() {
    cat <<'EOF'
Probe Focus readiness via a `focus-healthcheck` beam task (0 = healthy,
1 = unhealthy).

Usage:
  check-health.sh [PROXY_URL] [FOCUS_APP_ID] [APP_KEY] [options]
  (or set PROXY_URL, FOCUS_APP_ID, APP_KEY as environment variables)

  PROXY_URL     beam proxy REST endpoint (Focus's BEAM_PROXY_URL)
  FOCUS_APP_ID  Focus's BEAM_APP_ID_LONG
  APP_KEY       app secret the proxy accepts (Focus's API_KEY)

Options:
  -s <sender>   sender/requester app id; default: FOCUS_APP_ID (self-task,
                so only Focus's own key is needed)
  -k            allow insecure HTTPS (self-signed cert), adds -k to curl
  --ttl <dur>   task ttl; default: 30s
  --wait <sec>  results long-poll wait_time per retry; default: 10s
  -h, --help    show this help

Environment fallbacks for the positional args: PROXY_URL, FOCUS_APP_ID,
APP_KEY. Also honored: SENDER_ID, TTL, WAIT_TIME, CURL_OPTS, DEBUG.
Set DEBUG=1 for DNS + connectivity preflight before each request.
EOF
    exit 1
}

for cmd in curl jq base64; do
    command -v "$cmd" >/dev/null 2>&1 || {
        echo "required command not found: $cmd" >&2
        exit 1
    }
done

TTL="${TTL:-30s}"
WAIT_TIME="${WAIT_TIME:-10s}"
SENDER_ID="${SENDER_ID:-}"
CURL_OPTS="${CURL_OPTS:--sS --connect-timeout 10 --max-time 125}"

while [ "$#" -gt 0 ]; do
    case "$1" in
        -s) SENDER_ID="$2"; shift 2 ;;
        -k) CURL_OPTS="$CURL_OPTS -k"; shift ;;
        --ttl) TTL="$2"; shift 2 ;;
        --wait) WAIT_TIME="$2"; shift 2 ;;
        --) shift; break ;;
        -h|--help) usage ;;
        -*) echo "unknown option: $1" >&2; usage ;;
        *) break ;;
    esac
done

PROXY_URL="${1:-${PROXY_URL:-}}"
FOCUS_APP_ID="${2:-${FOCUS_APP_ID:-}}"
APP_KEY="${3:-${APP_KEY:-}}"
if [ -z "$PROXY_URL" ] || [ -z "$FOCUS_APP_ID" ] || [ -z "$APP_KEY" ]; then
    usage
fi

[ -n "$SENDER_ID" ] || SENDER_ID="$FOCUS_APP_ID"
TASK_ID="$(cat /proc/sys/kernel/random/uuid 2>/dev/null || true)"
[ -n "$TASK_ID" ] || TASK_ID="$(date +%s)$$"

# --- diagnostics helpers ---

# Extract hostname from PROXY_URL for diagnostics.
_proxy_host() {
    printf '%s' "$PROXY_URL" | sed 's|^[a-z]*://||; s|[:/].*||'
}

# When DEBUG=1, show DNS resolution and a verbose connectivity test.
preflight() {
    [ "${DEBUG:-}" = "1" ] || return 0
    _host="$(_proxy_host)"
    echo "[debug] PROXY_URL=$PROXY_URL  host=$_host"
    echo "[debug] DNS resolution for $_host:"
    getent hosts "$_host" 2>&1 || echo "[debug]  (no DNS result)"
    echo "[debug] testing connectivity to $PROXY_URL/v1/health ..."
    curl --connect-timeout 5 -v -o /dev/null -w 'HTTP %{http_code}\n' \
        "$PROXY_URL/v1/health" 2>&1 || true
    echo "[debug] --- end preflight ---"
}

# On curl failure, print a short diagnostic hint to stderr.
diagnose_connect() {
    _host="$(_proxy_host)"
    case "$1" in
        6)  echo "Hint: DNS lookup failed for '$_host'." >&2 ;;
        7)  echo "Hint: connection refused to '$_host' -- is the proxy listening on 0.0.0.0 (not 127.0.0.1 only)?" >&2 ;;
        28) echo "Hint: connection timed out to '$_host' -- is the proxy reachable from this container's network?" >&2 ;;
        *)  echo "Hint: curl failed with exit code $1." >&2 ;;
    esac
    echo "Tip: if the proxy is on the host, use its service name on the compose" >&2
    echo "     network (e.g. http://proxy1:8081) or add" >&2
    echo "     extra_hosts: [host.docker.internal:host-gateway] in compose." >&2
}

# --- main ---

payload() {
    jq -n \
        --arg id "$TASK_ID" \
        --arg from "$SENDER_ID" \
        --arg to "$FOCUS_APP_ID" \
        --arg ttl "$TTL" \
        '{
            id: $id,
            from: $from,
            to: [$to],
            body: "",
            failure_strategy: {retry: {backoff_millisecs: 1000, max_tries: 5}},
            ttl: $ttl,
            metadata: {project: "focus-healthcheck"}
        }'
}

preflight
set +e
RESP=$(curl $CURL_OPTS -w '\n%{http_code}' -X POST \
    -H 'content-type: application/json' \
    -H "Authorization: ApiKey $SENDER_ID $APP_KEY" \
    -d "$(payload)" \
    "$PROXY_URL/v1/tasks")
CURL_EXIT=$?
set -e

if [ "$CURL_EXIT" -ne 0 ]; then
    echo "POST /v1/tasks failed (curl exit $CURL_EXIT)" >&2
    diagnose_connect "$CURL_EXIT"
    exit 1
fi
CODE=$(printf '%s' "$RESP" | tail -n 1)
BODY=$(printf '%s' "$RESP" | sed '$d')
[ "$CODE" = "201" ] || {
    echo "unhealthy: POST /v1/tasks -> HTTP $CODE: $BODY" >&2
    exit 1
}

POLLS=5
while [ "$POLLS" -gt 0 ]; do
    set +e
    RESP=$(curl $CURL_OPTS -w '\n%{http_code}' \
        -H 'content-type: application/json' \
        -H "Authorization: ApiKey $SENDER_ID $APP_KEY" \
        "$PROXY_URL/v1/tasks/$TASK_ID/results?wait_time=$WAIT_TIME")
    CURL_EXIT=$?
    set -e

    if [ "$CURL_EXIT" -ne 0 ]; then
        echo "GET /v1/tasks/$TASK_ID/results failed (curl exit $CURL_EXIT)" >&2
        diagnose_connect "$CURL_EXIT"
        exit 1
    fi
    CODE=$(printf '%s' "$RESP" | tail -n 1)
    BODY=$(printf '%s' "$RESP" | sed '$d')
    N=$(printf '%s' "$BODY" | jq 'length' 2>/dev/null || echo 0)
    [ "$CODE" = "200" ] && [ "$N" -gt 0 ] && break
    POLLS=$((POLLS - 1))
    [ "$POLLS" -gt 0 ] && sleep 1
done

if [ "$CODE" = "200" ] && [ "$N" -gt 0 ]; then
    STATUS=$(printf '%s' "$BODY" | jq -r '.[0].status')
    if [ "$STATUS" = "succeeded" ]; then
        echo "healthy: Focus responded to focus-healthcheck task $TASK_ID"
        exit 0
    fi
    echo "unhealthy: task $TASK_ID status is $STATUS" >&2
else
    echo "unhealthy: no result for task $TASK_ID within poll window (HTTP $CODE)" >&2
fi
exit 1
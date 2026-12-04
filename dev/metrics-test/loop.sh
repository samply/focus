#!/bin/sh
#
# Loop wrapper around test-metrics.sh, for the focus-metrics-test image.
#
# Modes (TRIGGER env):
#   interval (default)  run test-metrics.sh every INTERVAL seconds (default 300)
#   file                run test-metrics.sh whenever METRICS_FILE grows by at
#                       least one line (polled every POLL_SECS seconds, default 5)
#
# Output goes to stdout; meant to be consumed via `docker compose logs`.
set -eu

INTERVAL="${INTERVAL:-300}"
POLL_SECS="${POLL_SECS:-5}"
TRIGGER="${TRIGGER:-interval}"
TEST="/usr/local/bin/test-metrics.sh"

if [ -z "${PROXY_URL:-}" ] || [ -z "${FOCUS_APP_ID:-}" ] || [ -z "${APP_KEY:-}" ]; then
    echo "PROXY_URL, FOCUS_APP_ID and APP_KEY must be set" >&2
    exit 1
fi

run() {
    echo "[$(date +%Y-%m-%dT%H:%M:%S)] --- metrics report (trigger=${TRIGGER}) ---"
    "$TEST" || echo "[$(date +%Y-%m-%dT%H:%M:%S)] metrics run failed (exit $?)"
}

count_lines() {
    if [ -f "${METRICS_FILE:-}" ]; then
        wc -l < "$METRICS_FILE"
    else
        echo -1
    fi
}

case "$TRIGGER" in
    interval)
        while true; do
            run
            sleep "$INTERVAL"
        done
        ;;
    file)
        if [ -z "${METRICS_FILE:-}" ]; then
            echo "TRIGGER=file requires METRICS_FILE to be set" >&2
            exit 1
        fi
        PREV=$(count_lines)
        while true; do
            sleep "$POLL_SECS"
            NOW=$(count_lines)
            if [ "$NOW" -gt "$PREV" ]; then
                PREV=$NOW
                run
            fi
        done
        ;;
    *)
        echo "unknown TRIGGER: $TRIGGER (expected interval|file)" >&2
        exit 1
        ;;
esac
# Metrics test helper: sends `focus-metrics` / `focus-healthcheck` beam tasks to
# Focus (alpine + curl + jq + test-metrics.sh / loop.sh / check-health.sh).
#
# Build context must be the repo's dev/ directory, e.g.:
#   docker build -f metrics-test/Dockerfile -t focus-metrics-test:local .
FROM alpine:3.23

RUN apk add --no-cache curl jq

COPY test-metrics.sh loop.sh check-health.sh /usr/local/bin/
RUN chmod +x /usr/local/bin/test-metrics.sh /usr/local/bin/loop.sh /usr/local/bin/check-health.sh

HEALTHCHECK --interval=60s --timeout=30s --retries=3 --start-period=30s \
    CMD ["/usr/local/bin/check-health.sh"]

ENTRYPOINT ["/usr/local/bin/test-metrics.sh"]

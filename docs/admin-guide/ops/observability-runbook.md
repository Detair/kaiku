# Observability Runbook

**Stack:** OpenTelemetry → Tempo (traces) · Prometheus (metrics) · Loki (logs) · Sentry (client errors only)
**Last reviewed:** 2026-02-27

---

## Overview

Kaiku's observability pipeline routes all signals through a single OTel Collector instance so that tooling, sampling policies, and PII scrubbing are applied in one place.

```
vc-server (OTLP)
  │
  ▼
otel-collector:4317 (gRPC) / :4318 (HTTP)
  │
  ├─── traces ──────────► Tempo :4317
  │         │
  │         └─ spanmetrics connector
  │                       │
  ├─── metrics ◄──────────┘ (RED metrics)
  │         └────────────► Prometheus :8889 (scrape)
  │
  └─── logs ───────────► Loki :3100
                          │
                          └─ linked from Sentry via trace_id
```

### Instrumentation summary

| Signal | Source | Retention |
|--------|--------|-----------|
| Traces | vc-server (`tracing` + `opentelemetry` crates) | 30 days (Tempo) |
| RED metrics | spanmetrics connector (derived from traces) | 90 days (Prometheus TSDB) |
| Application metrics | none yet: the server has no native Prometheus endpoint | — |
| Structured logs | vc-server (`tracing-subscriber` OTLP layer) | 14 days (Loki) |
| Crash / exception | Sentry SDK in the desktop/web client only; the server has no Sentry integration (its errors are in its logs and traces) | 90 days |

---

## Dashboard Reference

| Dashboard | Location | Purpose |
|-----------|----------|---------|
| **Kaiku Overview** | Grafana › Kaiku › Kaiku Overview (provisioned by the compose stack) | Request rate, error rate and P95 latency (overall and by route), server log stream |
| **Log Explorer** | Grafana › Explore › Loki | Ad-hoc log queries, e.g. `{service_name="vc-server"}` (the query the shipped dashboard uses) |

There is no provisioned dashboard for voice join latency or client crashes; use
Explore (Tempo, Loki) for those.

> Grafana listens on `127.0.0.1:3000` of the host only (compose binds all
> monitoring ports to localhost): open it through a VPN or an SSH tunnel.
> Default org, folder **Kaiku**.

---

## Alert Runbook Entries

### `APIHighErrorRate` (warning)

**Meaning:** More than 0.1% of API spans are returning `STATUS_CODE_ERROR` over a rolling 5-minute window.

**Immediate triage:**
1. Open the server logs for the last 30 minutes (`docker compose logs server --since 30m | grep -i error`) and, if you use client Sentry, its Issues list (client errors only; the server does not report to Sentry).
2. Find a representative `trace_id` in an error log line or a Sentry client event.
3. Paste `trace_id` into Tempo (Grafana › Explore › Tempo › TraceQL: `{ .trace_id = "<id>" }`).
4. Identify which handler/span is the root cause.
5. Check Loki for correlated `ERROR` log lines: `{service_name="vc-server"} |= "ERROR" | json` (the label the shipped dashboard queries).

**Escalation:** If error rate > 1% or rising, escalate to on-call engineer. Silence after root cause identified and a fix deployed.

---

### `APIP99LatencyHigh` (warning)

**Meaning:** The 99th-percentile API response duration has been above 200ms for 5 minutes.

**Immediate triage:**
1. Check RED dashboard — which `http.route` has the highest P99?
2. In Tempo, run: `{ duration > 200ms }` — sort descending by duration.
3. Examine the slowest traces: identify database, Valkey, or downstream RPC calls.
4. Check PostgreSQL slow query log: `docker compose logs postgres | grep duration`.
5. If a single route dominates, check for missing index or N+1 query pattern.

**Escalation:** If P99 > 500ms or affecting > 10% of requests, escalate to engineering. Apply caching or query optimisation as appropriate.

---

### `VoiceJoinLatencyHigh` (critical)

**Meaning:** The 95th-percentile latency for voice-join spans has exceeded 500ms for 2 minutes. The steady-state end-to-end target is <50ms; this threshold is the _join_ sequence (ICE + DTLS), not media delivery.

**Immediate triage:**
1. Check server CPU/memory: `docker stats canis-server`.
2. Verify STUN/TURN reachability: `ping <STUN_SERVER>`.
3. Check WebRTC SFU port availability: `ss -ulnp | grep 10[0-9][0-9][0-9][0-9]`.
4. In Tempo: `{ span.name =~ ".*voice.*join.*" && duration > 500ms }` — look for ICE negotiation delays.
5. Look for join/leave and ICE errors in the server logs: `docker compose logs server --since 15m | grep -iE 'voice|ice|webrtc'`. (Voice sessions are held in the server's memory, not in Valkey, so there are no voice keys to inspect there.).

**Escalation:** If > 50% of joins are slow, set server maintenance mode and page on-call immediately.

---

### `APIErrorBudgetFastBurn` (critical)

**Meaning:** The API error rate over the last hour is 14.4× the SLO budget (0.001). At this rate the 30-day error budget will be exhausted in ~2 hours.

**Immediate triage:**
1. This alert fires alongside `APIHighErrorRate` — follow that runbook first.
2. Identify the blast radius: single route vs. global degradation.
3. If a recent deployment is correlated: initiate rollback via `git revert` + redeploy.
4. Compare the error rate panel of the Kaiku Overview dashboard before and after the release (client Sentry release health covers the clients only).
5. If not deployment-related: check infrastructure — PostgreSQL, Valkey, network partition.

**Escalation:** Page engineering lead immediately. Open a P1 incident in the incident tracker.

---

### `ObservabilityCollectorDown` (critical)

**Meaning:** Prometheus cannot reach the OTel Collector scrape endpoint (`otel-collector:8889`). All derived metrics (spanmetrics RED) and potentially all trace/log shipping are affected — you are flying blind.

**Immediate triage:**
1. `docker compose ps otel-collector` — check container status.
2. If stopped: `docker compose --profile monitoring up -d otel-collector`.
3. If running but unhealthy: `docker compose logs otel-collector --tail 100` — look for pipeline errors.
4. Validate config: `docker exec canis-otel-collector /otelcol-contrib --config /etc/otelcol-contrib/config.yaml --check`.
5. Confirm vc-server is still exporting OTLP: check server logs for `OpenTelemetry exporter error`.
6. Restore collector first; then verify spanmetrics appear in Prometheus within 15s (flush interval).

**Escalation:** If collector cannot start within 15 minutes, fall back to the server logs (`docker compose logs server`) and file an incident; the server has no native Prometheus endpoint to fall back on.

---

## Files that cannot be deleted

Deleted messages, channels, servers and accounts leave their files to a background clean-up
(`storage_pending_deletes`). A file the object store refuses to delete is retried with growing
pauses (1 minute, doubling to 6 hours) and never given up.

- **Signal:** one error-level log line per file, "Stored object still cannot be deleted", at its 8th
  failed attempt or once it has been queued for 6 hours, whichever comes first. The gauges
  `kaiku_storage_pending_deletes` and `kaiku_storage_oldest_pending_delete_seconds` show the queue; an
  oldest entry that keeps growing means something is stuck.
- **Find the stuck files:**

  ```sql
  SELECT s3_key, attempts, created_at, last_attempt_at, next_attempt_at
  FROM storage_pending_deletes
  WHERE attempts >= 8 OR created_at < now() - interval '6 hours'
  ORDER BY created_at;
  ```

- **Usual causes:** the object store is unreachable or its credentials lost the delete permission.
  Once that is fixed nothing else is needed; to retry at once instead of waiting for the next pause:
  `UPDATE storage_pending_deletes SET next_attempt_at = now() WHERE attempts > 0;`
- Rows with `attempts = 0` and a `next_attempt_at` up to 30 minutes ahead belong to uploads in
  progress and disappear on their own.

## WebSocket connections refused or closed by the server

- **Refused connections** are counted in `kaiku_ws_refused_total` and logged at info level, at most
  once a minute per reason, with the number refused since the last line. `per_address_limit` for many
  people at once behind a reverse proxy means the proxy is not listed in
  `RATE_LIMIT_TRUSTED_PROXIES`: every client then counts as the proxy's address.
- **Resync closes** (`kaiku_ws_resync_closes_total`) are sockets the server closed so the app
  reconnects and catches up. A burst with `access_check_failed` or `access_resync` together with
  `kaiku_ws_access_check_failures_total` points at the database.

## OTel Collector Health Check Commands

```bash
# Check container status
docker compose --profile monitoring ps otel-collector

# Tail live logs (pipeline errors, exporter backpressure)
docker compose --profile monitoring logs -f otel-collector

# Validate config syntax without starting
docker run --rm \
  -v "$PWD/infra/monitoring/otel-collector.yaml:/etc/otelcol-contrib/config.yaml:ro" \
  otel/opentelemetry-collector-contrib:latest \
  --config /etc/otelcol-contrib/config.yaml --check

# Query Prometheus for collector self-metrics (requires collector running)
curl -s http://localhost:8889/metrics | grep otelcol_

# Check pipeline drop rates
curl -s http://localhost:8889/metrics \
  | grep -E 'otelcol_(processor|exporter)_.*dropped'

# Verify spanmetrics are flowing
curl -s http://localhost:8889/metrics \
  | grep traces_span_metrics_calls_total \
  | head -5
```

---

## Sampling and Cardinality Tuning Guide

### Trace sampling

The current collector config uses **no head-based sampling** (all spans are forwarded to Tempo). To add probabilistic sampling, insert a `probabilistic_sampler` processor in the traces pipeline:

```yaml
processors:
  probabilistic_sampler:
    sampling_percentage: 10   # keep 10% of traces
```

For tail-based sampling (keep all errors, sample normal traffic), add the `tail_sampling` processor (requires a single collector instance or aggregator):

```yaml
processors:
  tail_sampling:
    decision_wait: 10s
    policies:
      - name: errors-policy
        type: status_code
        status_code: { status_codes: [ERROR] }
      - name: slow-traces-policy
        type: latency
        latency: { threshold_ms: 500 }
      - name: probabilistic-policy
        type: probabilistic
        probabilistic: { sampling_percentage: 5 }
```

### Metric cardinality

High cardinality arises from dimensions with unbounded values (user IDs, request IDs). The `attributes/metrics_pii` processor already deletes `user_id`, `session_id`, and `http.url`. If Prometheus reports memory pressure:

1. Identify high-cardinality series: `topk(20, count by (__name__)({__name__=~".+"}))`.
2. Add additional delete actions in `attributes/metrics_pii`.
3. Consider replacing `http.route` with a bucketed route pattern if parameterised routes appear as individual label values.
4. Review spanmetrics dimensions: remove dimensions that are not used in dashboards or alert rules.

### Log volume tuning

If Loki ingest cost is high:
- Filter out `DEBUG`-level logs at the collector before export by adding a `filter` processor to the logs pipeline:
  ```yaml
  processors:
    filter/logs_level:
      logs:
        exclude:
          match_type: strict
          severity_texts: ["DEBUG", "TRACE"]
  ```
- Insert `filter/logs_level` before `batch` in the logs pipeline.

---

## Voice sessions with many inactive m-lines

Every track that leaves a participant's voice connection (someone leaves, rejoins, stops a share or a
webcam) stays there as an inactive m-line until that participant rejoins. Each one makes the voice
session descriptions of that connection about 0.5–1 KiB bigger.

- **Signal:** the gauge `kaiku_voice_inactive_mlines` (sum over all live voice connections) and one
  warn-level log line per connection when it reaches 60: "Voice subscriber connection keeps many inactive
  m-lines; rejoining resets them".
- **Effect:** none for a long time; inbound WebSocket messages are limited to 256 KiB (several hundred
  inactive m-lines). A connection that gets there drops and the client rejoins with a fresh one.
- **Action:** none needed; the participant leaving and rejoining voice resets the count.

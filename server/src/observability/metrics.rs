//! OpenTelemetry meter provider initialization.
//!
//! Configures a periodic OTLP metric exporter and installs it as the global
//! meter provider so that any crate can call `opentelemetry::global::meter()`
//! to obtain an instrument without explicit provider wiring.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use opentelemetry::metrics::{Counter, Histogram, UpDownCounter};
use opentelemetry::{global, KeyValue};
use opentelemetry_otlp::WithExportConfig as _;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::Resource;
use sqlx::PgPool;

use crate::config::ObservabilityConfig;

// ============================================================================
// Existing metrics
// ============================================================================

static HTTP_REQUESTS_TOTAL: OnceLock<Counter<u64>> = OnceLock::new();
static HTTP_REQUEST_DURATION_MS: OnceLock<Histogram<f64>> = OnceLock::new();
static VOICE_JOINS_TOTAL: OnceLock<Counter<u64>> = OnceLock::new();
static PUSH_DELIVERIES_TOTAL: OnceLock<Counter<u64>> = OnceLock::new();
static WS_CONNECTIONS_TOTAL: OnceLock<Counter<u64>> = OnceLock::new();

// ============================================================================
// Renamed: auth_attempts_total -> auth_login_attempts_total
// ============================================================================

static AUTH_LOGIN_ATTEMPTS_TOTAL: OnceLock<Counter<u64>> = OnceLock::new();

// ============================================================================
// New metrics (Change 4)
// ============================================================================

static HTTP_ERRORS_TOTAL: OnceLock<Counter<u64>> = OnceLock::new();
static HTTP_ROUTE_DURATION_MS: OnceLock<Histogram<f64>> = OnceLock::new();

/// Unlabelled request latency histogram: exact overall p95 and request totals.
pub const HTTP_DURATION_METRIC: &str = "kaiku_http_request_duration_ms";
/// Request latency by `http.route` x `http.response.status_code` (Top Routes,
/// Top Errors). Subject to a raised per-cycle cardinality budget.
pub const HTTP_ROUTE_DURATION_METRIC: &str = "kaiku_http_route_request_duration_ms";
/// HTTP 4xx/5xx counter by status code: the error-rate source.
pub const HTTP_ERRORS_METRIC: &str = "kaiku_http_errors_total";
static WS_CONNECTIONS_ACTIVE: OnceLock<UpDownCounter<i64>> = OnceLock::new();
/// Registered but not wired — needs reconnect token feature to distinguish
/// new connections from re-connections.
static WS_RECONNECTS_TOTAL: OnceLock<Counter<u64>> = OnceLock::new();
static WS_REFUSED_TOTAL: OnceLock<Counter<u64>> = OnceLock::new();
static WS_RESYNC_CLOSES_TOTAL: OnceLock<Counter<u64>> = OnceLock::new();
static WS_ACCESS_CHECK_FAILURES_TOTAL: OnceLock<Counter<u64>> = OnceLock::new();
static WS_MESSAGES_TOTAL: OnceLock<Counter<u64>> = OnceLock::new();
static VOICE_SESSIONS_ACTIVE: OnceLock<UpDownCounter<i64>> = OnceLock::new();
static VOICE_SESSION_DURATION_SECONDS: OnceLock<Histogram<f64>> = OnceLock::new();

/// Hot-path atomic for RTP packet counting — avoids `OTel` overhead per packet.
static VOICE_RTP_PACKETS_FORWARDED: AtomicU64 = AtomicU64::new(0);
static VOICE_RTP_COUNTER: OnceLock<Counter<u64>> = OnceLock::new();

/// `SQLx` query execution time, wired via `SqlxMetricsLayer` tracing layer.
static DB_QUERY_DURATION_SECONDS: OnceLock<Histogram<f64>> = OnceLock::new();

static AUTH_TOKEN_REFRESH_TOTAL: OnceLock<Counter<u64>> = OnceLock::new();
static RATELIMIT_VALKEY_UNAVAILABLE_TOTAL: OnceLock<Counter<u64>> = OnceLock::new();
static OTEL_EXPORT_FAILURES_TOTAL: OnceLock<Counter<u64>> = OnceLock::new();

/// Registered but not wired — `OTel` SDK 0.29 has no dropped-span callback.
static OTEL_DROPPED_SPANS_TOTAL: OnceLock<Counter<u64>> = OnceLock::new();

/// Build a [`Resource`] describing this service instance for metrics.
///
/// Uses the same attributes as the tracer resource so all telemetry signals
/// correlate under the same service identity.
fn build_resource(config: &ObservabilityConfig) -> Resource {
    let deployment_env =
        std::env::var("DEPLOYMENT_ENVIRONMENT").unwrap_or_else(|_| "local".to_owned());

    Resource::builder()
        .with_service_name(config.service_name.clone())
        .with_attributes([
            KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
            KeyValue::new("deployment.environment", deployment_env),
        ])
        .build()
}

/// Initialise the global `OTel` [`SdkMeterProvider`].
///
/// Returns `None` when `config.enabled` is `false` — the global meter provider
/// is left as the no-op default installed by the `opentelemetry` crate.
///
/// When enabled, a periodic OTLP/gRPC exporter is created (default flush
/// interval: 60 s, overridable via the `OTEL_METRIC_EXPORT_INTERVAL`
/// environment variable in milliseconds) and the provider is registered as the
/// global meter provider.
///
/// The caller should retain the returned `SdkMeterProvider` and call
/// [`SdkMeterProvider::shutdown`] during graceful shutdown.  Dropping the
/// provider without calling `shutdown` triggers shutdown in the `Drop` impl,
/// but explicit shutdown during the orderly teardown phase is preferred.
pub fn init(
    config: &ObservabilityConfig,
    metric_tx: tokio::sync::mpsc::Sender<super::ingestion::CapturedMetricSample>,
) -> Option<SdkMeterProvider> {
    // Always add the native metric exporter so samples are captured to DB
    // even when OTLP export is disabled.
    let native_exporter = super::ingestion::NativeMetricExporter::new(metric_tx);

    if !config.enabled {
        // No OTLP export — only the native exporter
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(native_exporter)
            .build();
        global::set_meter_provider(provider.clone());
        return Some(provider);
    }

    let resource = build_resource(config);

    let exporter = opentelemetry_otlp::MetricExporter::builder()
        .with_tonic()
        .with_endpoint(&config.otlp_endpoint)
        .build()
        .expect("Failed to build OTLP metric exporter");

    // Wrap the exporter to count export failures.
    let exporter = FailureCountingMetricExporter::new(exporter);

    // `with_periodic_exporter` defaults to a 60-second interval.
    // Override by setting `OTEL_METRIC_EXPORT_INTERVAL` (milliseconds).
    let provider = SdkMeterProvider::builder()
        .with_resource(resource)
        // First: at shutdown the readers flush in this order, and an unreachable
        // collector must not hold back what goes to the database.
        .with_periodic_exporter(native_exporter)
        .with_periodic_exporter(exporter)
        .build();

    global::set_meter_provider(provider.clone());

    Some(provider)
}

/// Return the global [`opentelemetry::metrics::Meter`] scoped to `name`.
///
/// Convenience wrapper so callers don't need to import `opentelemetry::global`.
#[must_use]
pub fn meter(name: &'static str) -> opentelemetry::metrics::Meter {
    global::meter(name)
}

/// Registers all application metrics. Call once at startup after `init()`.
pub fn register_metrics() {
    let meter = meter("vc-server");

    // -- Existing metrics --

    HTTP_REQUESTS_TOTAL.get_or_init(|| {
        meter
            .u64_counter("kaiku_http_requests_total")
            .with_description("Total HTTP requests")
            .build()
    });

    HTTP_REQUEST_DURATION_MS.get_or_init(|| {
        meter
            .f64_histogram(HTTP_DURATION_METRIC)
            .with_description("HTTP request latency in milliseconds")
            .with_unit("ms")
            .build()
    });

    HTTP_ROUTE_DURATION_MS.get_or_init(|| {
        meter
            .f64_histogram(HTTP_ROUTE_DURATION_METRIC)
            .with_description("HTTP request latency in milliseconds by route and status code")
            .with_unit("ms")
            .build()
    });

    VOICE_JOINS_TOTAL.get_or_init(|| {
        meter
            .u64_counter("kaiku_voice_joins_total")
            .with_description("Total voice join attempts")
            .build()
    });

    PUSH_DELIVERIES_TOTAL.get_or_init(|| {
        meter
            .u64_counter("kaiku_push_deliveries_total")
            .with_description("Total push deliveries by provider and outcome")
            .build()
    });

    WS_CONNECTIONS_TOTAL.get_or_init(|| {
        meter
            .u64_counter("kaiku_ws_connections_total")
            .with_description("Total WebSocket connection lifecycle events")
            .build()
    });

    // -- Renamed metric (was kaiku_auth_attempts_total) --

    AUTH_LOGIN_ATTEMPTS_TOTAL.get_or_init(|| {
        meter
            .u64_counter("kaiku_auth_login_attempts_total")
            .with_description("Total login attempts by outcome")
            .build()
    });

    // -- New metrics --

    HTTP_ERRORS_TOTAL.get_or_init(|| {
        meter
            .u64_counter(HTTP_ERRORS_METRIC)
            .with_description("HTTP 4xx/5xx responses")
            .build()
    });

    WS_CONNECTIONS_ACTIVE.get_or_init(|| {
        meter
            .i64_up_down_counter("kaiku_ws_connections_active")
            .with_description("Current open WebSocket connections")
            .build()
    });

    WS_RECONNECTS_TOTAL.get_or_init(|| {
        meter
            .u64_counter("kaiku_ws_reconnects_total")
            .with_description("WebSocket reconnection attempts")
            .build()
    });

    WS_REFUSED_TOTAL.get_or_init(|| {
        meter
            .u64_counter("kaiku_ws_refused_total")
            .with_description("WebSocket connections refused by a connection cap, by outcome")
            .build()
    });

    WS_RESYNC_CLOSES_TOTAL.get_or_init(|| {
        meter
            .u64_counter("kaiku_ws_resync_closes_total")
            .with_description(
                "WebSockets closed by the server so the client reconnects and catches up, by outcome",
            )
            .build()
    });

    WS_ACCESS_CHECK_FAILURES_TOTAL.get_or_init(|| {
        meter
            .u64_counter("kaiku_ws_access_check_failures_total")
            .with_description("Failed revalidations of a socket's channel access")
            .build()
    });

    WS_MESSAGES_TOTAL.get_or_init(|| {
        meter
            .u64_counter("kaiku_ws_messages_total")
            .with_description("WebSocket messages dispatched by event type")
            .build()
    });

    VOICE_SESSIONS_ACTIVE.get_or_init(|| {
        meter
            .i64_up_down_counter("kaiku_voice_sessions_active")
            .with_description("Current active voice sessions")
            .build()
    });

    VOICE_SESSION_DURATION_SECONDS.get_or_init(|| {
        meter
            .f64_histogram("kaiku_voice_session_duration_seconds")
            .with_description("Duration of completed voice sessions")
            .with_unit("s")
            .build()
    });

    VOICE_RTP_COUNTER.get_or_init(|| {
        meter
            .u64_counter("kaiku_voice_rtp_packets_forwarded_total")
            .with_description("RTP packets forwarded by the SFU")
            .build()
    });

    DB_QUERY_DURATION_SECONDS.get_or_init(|| {
        meter
            .f64_histogram("kaiku_db_query_duration_seconds")
            .with_description("SQLx query execution time")
            .with_unit("s")
            .build()
    });

    AUTH_TOKEN_REFRESH_TOTAL.get_or_init(|| {
        meter
            .u64_counter("kaiku_auth_token_refresh_total")
            .with_description("Token refresh operations by outcome")
            .build()
    });

    RATELIMIT_VALKEY_UNAVAILABLE_TOTAL.get_or_init(|| {
        meter
            .u64_counter("kaiku_ratelimit_valkey_unavailable_total")
            .with_description(
                "Rate limit checks that could not reach Valkey, by category and outcome",
            )
            .build()
    });

    OTEL_EXPORT_FAILURES_TOTAL.get_or_init(|| {
        meter
            .u64_counter("kaiku_otel_export_failures_total")
            .with_description("OTLP export failures from the SDK")
            .build()
    });

    OTEL_DROPPED_SPANS_TOTAL.get_or_init(|| {
        meter
            .u64_counter("kaiku_otel_dropped_spans_total")
            .with_description("Spans dropped due to queue overflow")
            .build()
    });
    register_storage_cleanup_gauges(&meter);
    register_voice_gauges(&meter);
}

/// Inactive m-lines (transceivers of removed tracks) summed over all live
/// subscriber connections.
static VOICE_INACTIVE_MLINES: AtomicU64 = AtomicU64::new(0);

/// A subscriber connection gained one inactive m-line.
pub fn voice_inactive_mline_added() {
    VOICE_INACTIVE_MLINES.fetch_add(1, Ordering::Relaxed);
}

/// A subscriber connection with `n` inactive m-lines is gone.
pub fn voice_inactive_mlines_released(n: u64) {
    let mut current = VOICE_INACTIVE_MLINES.load(Ordering::Relaxed);
    loop {
        match VOICE_INACTIVE_MLINES.compare_exchange_weak(
            current,
            current.saturating_sub(n),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(actual) => current = actual,
        }
    }
}

fn register_voice_gauges(meter: &opentelemetry::metrics::Meter) {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    REGISTERED.call_once(|| {
        meter
            .u64_observable_gauge("kaiku_voice_inactive_mlines")
            .with_description(
                "Inactive m-lines (removed tracks) kept in live voice subscriber connections",
            )
            .with_callback(|observer| {
                observer.observe(VOICE_INACTIVE_MLINES.load(Ordering::Relaxed), &[]);
            })
            .build();
    });
}

/// Object keys waiting for deletion (outbox `storage_pending_deletes`).
static STORAGE_PENDING_DELETES: AtomicU64 = AtomicU64::new(0);
/// Age in seconds of the oldest key waiting for deletion.
static STORAGE_OLDEST_PENDING_SECONDS: AtomicU64 = AtomicU64::new(0);

/// Record the object-cleanup queue state (set once per worker tick).
pub fn set_storage_pending_deletes(pending: u64, oldest_age_seconds: u64) {
    STORAGE_PENDING_DELETES.store(pending, Ordering::Relaxed);
    STORAGE_OLDEST_PENDING_SECONDS.store(oldest_age_seconds, Ordering::Relaxed);
}

fn register_storage_cleanup_gauges(meter: &opentelemetry::metrics::Meter) {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    REGISTERED.call_once(|| {
        meter
            .u64_observable_gauge("kaiku_storage_pending_deletes")
            .with_description("Stored objects waiting for deletion")
            .with_callback(|observer| {
                observer.observe(STORAGE_PENDING_DELETES.load(Ordering::Relaxed), &[]);
            })
            .build();
        meter
            .u64_observable_gauge("kaiku_storage_oldest_pending_delete_seconds")
            .with_description("Age of the oldest stored object waiting for deletion")
            .with_unit("s")
            .with_callback(|observer| {
                observer.observe(STORAGE_OLDEST_PENDING_SECONDS.load(Ordering::Relaxed), &[]);
            })
            .build();
    });
}

/// Register database pool metrics as observable gauges with callbacks.
///
/// Call once at startup after pool creation and `register_metrics()`.
pub fn register_db_pool_metrics(pool: PgPool) {
    let meter = meter("vc-server");

    let pool_active = pool.clone();
    meter
        .u64_observable_gauge("kaiku_db_pool_connections_active")
        .with_description("Active database pool connections")
        .with_callback(move |observer| {
            observer.observe(u64::from(pool_active.size()), &[]);
        })
        .build();

    meter
        .u64_observable_gauge("kaiku_db_pool_connections_idle")
        .with_description("Idle database pool connections")
        .with_callback(move |observer| {
            observer.observe(pool.num_idle() as u64, &[]);
        })
        .build();
}

/// Register process memory gauge (Linux only, reads `/proc/self/status`).
///
/// Call once at startup after `register_metrics()`.
pub fn register_process_memory_metric() {
    let meter = meter("vc-server");

    meter
        .u64_observable_gauge("kaiku_process_memory_bytes")
        .with_description("Process resident set size (RSS) from /proc/self/status")
        .with_unit("bytes")
        .with_callback(|observer| {
            if let Ok(rss) = read_rss_bytes() {
                observer.observe(rss, &[]);
            }
        })
        .build();
}

/// Register host/process system-statistic gauges.
///
/// CPU, memory, load, open FDs, and thread count. Memory/load/FDs/threads read
/// `/proc` on the metric-export cadence; CPU reports the value cached by the
/// background sampler ([`super::sysinfo::spawn_cpu_sampler`]), because a CPU
/// percent needs two spaced samples. All feed the native telemetry pipeline,
/// so they appear as time series in the admin Command Center regardless of
/// whether the OTLP exporter is enabled. No-ops silently on non-Linux hosts.
pub fn register_system_metrics() {
    use super::sysinfo;
    let meter = meter("vc-server");

    meter
        .f64_observable_gauge("kaiku_process_cpu_percent")
        .with_description("Process CPU usage percent (delta of utime+stime)")
        .with_unit("percent")
        .with_callback(|observer| {
            // Read-only: the value is sampled by `sysinfo::spawn_cpu_sampler`.
            // Sampling here would run once per metric reader (native + OTLP)
            // and only when an export happens, shrinking/skewing the window.
            if let Some(pct) = sysinfo::last_cpu_percent() {
                observer.observe(pct, &[]);
            }
        })
        .build();

    meter
        .u64_observable_gauge("kaiku_system_memory_used_bytes")
        .with_description("System memory in use (MemTotal - MemAvailable)")
        .with_unit("bytes")
        .with_callback(|observer| {
            if let Some((total, avail)) = sysinfo::system_memory_bytes() {
                observer.observe(total.saturating_sub(avail), &[]);
            }
        })
        .build();

    meter
        .u64_observable_gauge("kaiku_system_memory_total_bytes")
        .with_description("Total system memory (MemTotal)")
        .with_unit("bytes")
        .with_callback(|observer| {
            if let Some((total, _)) = sysinfo::system_memory_bytes() {
                observer.observe(total, &[]);
            }
        })
        .build();

    meter
        .f64_observable_gauge("kaiku_load_average_1m")
        .with_description("1-minute system load average")
        .with_callback(|observer| {
            if let Some(load) = sysinfo::load_average_1m() {
                observer.observe(load, &[]);
            }
        })
        .build();

    meter
        .u64_observable_gauge("kaiku_process_open_fds")
        .with_description("Open file descriptors held by the process")
        .with_callback(|observer| {
            if let Some(fds) = sysinfo::open_fds() {
                observer.observe(fds, &[]);
            }
        })
        .build();

    meter
        .u64_observable_gauge("kaiku_process_threads")
        .with_description("OS thread count of the process")
        .with_callback(|observer| {
            if let Some(threads) = sysinfo::thread_count() {
                observer.observe(threads, &[]);
            }
        })
        .build();
}

// ============================================================================
// Recording functions
// ============================================================================

/// Record a voice join attempt with the correct `outcome` label.
pub fn record_voice_join(success: bool) {
    let outcome = if success { "success" } else { "failure" };
    if let Some(counter) = VOICE_JOINS_TOTAL.get() {
        counter.add(1, &[KeyValue::new("outcome", outcome)]);
    }
}

/// Record one push delivery attempt (`provider`: `fcm|unifiedpush|other`,
/// `outcome`: `sent|gone|failed`).
pub fn record_push_delivery(provider: &'static str, outcome: &'static str) {
    if let Some(counter) = PUSH_DELIVERIES_TOTAL.get() {
        counter.add(
            1,
            &[
                KeyValue::new("provider", provider),
                KeyValue::new("outcome", outcome),
            ],
        );
    }
}

/// Record a rate limit check that could not reach Valkey (`outcome`:
/// `fail_open|fail_closed`).
pub fn record_ratelimit_valkey_unavailable(category: &'static str, outcome: &'static str) {
    if let Some(counter) = RATELIMIT_VALKEY_UNAVAILABLE_TOTAL.get() {
        counter.add(
            1,
            &[
                KeyValue::new("category", category),
                KeyValue::new("outcome", outcome),
            ],
        );
    }
}

/// Record a login attempt with `outcome` label.
pub fn record_auth_login_attempt(success: bool) {
    let outcome = if success { "success" } else { "failure" };
    if let Some(counter) = AUTH_LOGIN_ATTEMPTS_TOTAL.get() {
        counter.add(1, &[KeyValue::new("outcome", outcome)]);
    }
}

/// Metrics whose samples are levels (gauges, up/down counters), not
/// per-interval increments. Aggregations over time must average them rather
/// than sum them.
const LEVEL_METRICS: &[&str] = &[
    "kaiku_process_memory_bytes",
    "kaiku_process_cpu_percent",
    "kaiku_system_memory_used_bytes",
    "kaiku_system_memory_total_bytes",
    "kaiku_load_average_1m",
    "kaiku_process_open_fds",
    "kaiku_process_threads",
    "kaiku_db_pool_connections_active",
    "kaiku_db_pool_connections_idle",
    "kaiku_ws_connections_active",
    "kaiku_voice_sessions_active",
    "kaiku_voice_inactive_mlines",
];

/// Whether `metric_name` is a level metric (see [`LEVEL_METRICS`]).
#[must_use]
pub fn is_level_metric(metric_name: &str) -> bool {
    LEVEL_METRICS.contains(&metric_name)
}

/// Route label used when a request matched no route (404 fallback, static
/// file services). Never the raw URI, which would explode label cardinality.
pub const UNMATCHED_ROUTE: &str = "unmatched";

/// Record a completed HTTP request (count, latency, and error if >= 400).
///
/// Called for every request by the `http_metrics` middleware with the matched
/// route template (e.g. `/api/guilds/{id}`, never the raw URI).
///
/// * `kaiku_http_requests_total` and `kaiku_http_request_duration_ms` stay unlabelled: one series,
///   never truncated by the cardinality budget, so the request total and the overall p95 are exact.
/// * `kaiku_http_route_request_duration_ms` carries `http.route` + `http.response.status_code`; the
///   admin Top Routes / Top Errors lists group by it.
/// * `kaiku_http_errors_total` carries the status code (and `error.type`) and is the error-rate
///   source.
pub fn record_http_request(status: u16, duration_ms: f64, route: &str) {
    if let Some(counter) = HTTP_REQUESTS_TOTAL.get() {
        counter.add(1, &[]);
    }
    if let Some(hist) = HTTP_REQUEST_DURATION_MS.get() {
        hist.record(duration_ms, &[]);
    }
    if let Some(hist) = HTTP_ROUTE_DURATION_MS.get() {
        hist.record(
            duration_ms,
            &[
                KeyValue::new("http.route", route.to_owned()),
                KeyValue::new("http.response.status_code", i64::from(status)),
            ],
        );
    }
    if status >= 400 {
        record_http_error(status);
    }
}

/// Record an HTTP error response (status >= 400).
///
/// `error.type` follows the `OTel` HTTP semantic convention: the status code
/// as a string when no more specific error class is known. No route label, so
/// the series count is bounded by the number of status codes.
pub fn record_http_error(status: u16) {
    if let Some(counter) = HTTP_ERRORS_TOTAL.get() {
        counter.add(
            1,
            &[
                KeyValue::new("http.response.status_code", i64::from(status)),
                KeyValue::new("error.type", status.to_string()),
            ],
        );
    }
}

/// Record a WebSocket connection refused by a cap (`outcome`:
/// `per_address_limit|per_account_limit`).
pub fn record_ws_refused(outcome: &'static str) {
    if let Some(counter) = WS_REFUSED_TOTAL.get() {
        counter.add(1, &[KeyValue::new("outcome", outcome)]);
    }
}

/// Record a socket closed so that its client reconnects and catches up
/// (close codes 1011 and 1013; `outcome` names the cause).
pub fn record_ws_resync_close(outcome: &'static str) {
    if let Some(counter) = WS_RESYNC_CLOSES_TOTAL.get() {
        counter.add(1, &[KeyValue::new("outcome", outcome)]);
    }
}

/// Record a failed revalidation of a socket's channel access (database
/// error or timeout).
pub fn record_ws_access_check_failure() {
    if let Some(counter) = WS_ACCESS_CHECK_FAILURES_TOTAL.get() {
        counter.add(1, &[]);
    }
}

/// Record a new WebSocket connection.
pub fn record_ws_connect() {
    if let Some(counter) = WS_CONNECTIONS_ACTIVE.get() {
        counter.add(1, &[]);
    }
}

/// Record a WebSocket disconnection.
pub fn record_ws_disconnect() {
    if let Some(counter) = WS_CONNECTIONS_ACTIVE.get() {
        counter.add(-1, &[]);
    }
}

/// Record a dispatched WebSocket message by event type.
pub fn record_ws_message(event_type: &'static str) {
    if let Some(counter) = WS_MESSAGES_TOTAL.get() {
        counter.add(1, &[KeyValue::new("ws.event_type", event_type)]);
    }
}

/// Record a voice session start.
pub fn record_voice_session_start() {
    if let Some(counter) = VOICE_SESSIONS_ACTIVE.get() {
        counter.add(1, &[]);
    }
}

/// Record a voice session end with duration.
pub fn record_voice_session_end(duration_s: f64) {
    if let Some(counter) = VOICE_SESSIONS_ACTIVE.get() {
        counter.add(-1, &[]);
    }
    if let Some(histogram) = VOICE_SESSION_DURATION_SECONDS.get() {
        histogram.record(duration_s, &[]);
    }
}

/// Increment the RTP packet counter atomically (hot path, no `OTel` overhead).
pub fn record_rtp_packet_forwarded() {
    VOICE_RTP_PACKETS_FORWARDED.fetch_add(1, Ordering::Relaxed);
}

/// Flush the atomic RTP counter into the `OTel` counter. Called periodically.
pub fn flush_rtp_counter() {
    let count = VOICE_RTP_PACKETS_FORWARDED.swap(0, Ordering::Relaxed);
    if count > 0 {
        if let Some(counter) = VOICE_RTP_COUNTER.get() {
            counter.add(count, &[]);
        }
    }
}

/// Record a token refresh attempt with `outcome` label.
pub fn record_token_refresh(success: bool) {
    let outcome = if success { "success" } else { "failure" };
    if let Some(counter) = AUTH_TOKEN_REFRESH_TOTAL.get() {
        counter.add(1, &[KeyValue::new("outcome", outcome)]);
    }
}

/// Record an `OTel` export failure.
pub fn record_otel_export_failure() {
    if let Some(counter) = OTEL_EXPORT_FAILURES_TOTAL.get() {
        counter.add(1, &[]);
    }
}

/// Record a database query duration in seconds.
pub fn record_db_query_duration(duration_s: f64) {
    if let Some(histogram) = DB_QUERY_DURATION_SECONDS.get() {
        histogram.record(duration_s, &[]);
    }
}

// ============================================================================
// Helpers
// ============================================================================

/// Read the process RSS in bytes from `/proc/self/status` (Linux only).
///
/// Parses the `VmRSS:` line which reports resident set size in kB.
pub fn read_rss_bytes() -> std::io::Result<u64> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: u64 = rest
                .trim()
                .trim_end_matches(" kB")
                .trim()
                .parse()
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            return Ok(kb * 1024);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "VmRSS not found in /proc/self/status",
    ))
}

// ============================================================================
// OTel metric exporter wrapper for failure counting
// ============================================================================

use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;

/// Wraps an OTLP `MetricExporter` to count export failures.
#[derive(Debug)]
pub struct FailureCountingMetricExporter<E> {
    inner: E,
}

impl<E> FailureCountingMetricExporter<E> {
    pub const fn new(inner: E) -> Self {
        Self { inner }
    }
}

impl<E: PushMetricExporter> PushMetricExporter for FailureCountingMetricExporter<E> {
    async fn export(&self, metrics: &ResourceMetrics) -> opentelemetry_sdk::error::OTelSdkResult {
        let result = self.inner.export(metrics).await;
        if result.is_err() {
            record_otel_export_failure();
        }
        result
    }

    fn force_flush(&self) -> opentelemetry_sdk::error::OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> opentelemetry_sdk::error::OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn temporality(&self) -> opentelemetry_sdk::metrics::Temporality {
        self.inner.temporality()
    }
}

/// Shared state of [`test_native_provider`].
#[cfg(test)]
pub(crate) type TestProvider = tokio::sync::Mutex<(
    SdkMeterProvider,
    tokio::sync::mpsc::Receiver<super::ingestion::CapturedMetricSample>,
)>;

/// One native-only meter provider (`OBSERVABILITY_ENABLED=false`) shared by
/// all unit tests: the instruments live in process-wide `OnceLock`s, so they
/// must be registered against a single provider. Tests that flush and drain it
/// hold the mutex.
#[cfg(test)]
pub(crate) fn test_native_provider() -> &'static TestProvider {
    static PROVIDER: OnceLock<TestProvider> = OnceLock::new();
    PROVIDER.get_or_init(|| {
        let (tx, rx) = super::ingestion::metric_channel();
        let provider = init(
            &ObservabilityConfig {
                enabled: false,
                otlp_endpoint: String::new(),
                service_name: "vc-server-test".into(),
                trace_sample_ratio: 0.0,
                log_level: String::new(),
            },
            tx,
        )
        .expect("native provider");
        register_metrics();
        register_system_metrics();
        tokio::sync::Mutex::new((provider, rx))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_metrics_does_not_panic() {
        let _ = test_native_provider();
        register_metrics();
        // Calling a second time should also not panic (OnceLock)
        register_metrics();
    }

    #[test]
    fn record_functions_without_init_do_not_panic() {
        // Before register_metrics is called, OnceLocks are empty — these should be no-ops
        record_voice_join(true);
        record_voice_join(false);
        record_auth_login_attempt(true);
        record_auth_login_attempt(false);
        record_http_error(500);
        record_http_request(401, 1.0, UNMATCHED_ROUTE);
        record_ws_connect();
        record_ws_disconnect();
        record_ws_message("ping");
        record_voice_session_start();
        record_voice_session_end(10.5);
        record_rtp_packet_forwarded();
        flush_rtp_counter();
        record_token_refresh(true);
        record_otel_export_failure();
        record_db_query_duration(0.5);
    }

    #[test]
    fn rtp_atomic_flush_works() {
        // Reset counter
        VOICE_RTP_PACKETS_FORWARDED.store(0, Ordering::Relaxed);

        record_rtp_packet_forwarded();
        record_rtp_packet_forwarded();
        record_rtp_packet_forwarded();

        assert_eq!(VOICE_RTP_PACKETS_FORWARDED.load(Ordering::Relaxed), 3);

        // Flush resets to 0
        flush_rtp_counter();
        assert_eq!(VOICE_RTP_PACKETS_FORWARDED.load(Ordering::Relaxed), 0);
    }

    /// With the OTLP exporter disabled, the native exporter must still export
    /// the CPU gauge (from the sampler's cached value) into the panel history.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn cpu_gauge_is_exported_without_otlp_from_sampler_cache() {
        let mut guard = test_native_provider().lock().await;
        let (provider, rx) = &mut *guard;

        // Populate the cache the way the background sampler does.
        let sampler =
            super::super::sysinfo::spawn_cpu_sampler(std::time::Duration::from_millis(10));
        for _ in 0..100 {
            if super::super::sysinfo::last_cpu_percent().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        sampler.abort();

        provider.force_flush().expect("flush");
        let mut cpu = None;
        while let Ok(sample) = rx.try_recv() {
            if sample.metric_name == "kaiku_process_cpu_percent" {
                cpu = sample.value_sum;
            }
        }
        assert!(
            cpu.is_some_and(|p| p >= 0.0),
            "kaiku_process_cpu_percent must be exported (as value_sum) without OTLP"
        );
    }

    /// Overall p95 must come from the unlabelled histogram: 1000 fast requests
    /// and one slow one is a p95 near the fast value. (Averaging per-route p95s
    /// would give ~half the slow value.) The per-route series keeps the slow
    /// route's own p95 for Top Routes.
    #[tokio::test]
    async fn overall_p95_is_not_skewed_by_a_single_slow_route() {
        let mut guard = test_native_provider().lock().await;
        let (provider, rx) = &mut *guard;
        provider.force_flush().expect("flush stale");
        while rx.try_recv().is_ok() {}

        for _ in 0..1000 {
            record_http_request(200, 3.0, "/test/p95/fast");
        }
        record_http_request(200, 4000.0, "/test/p95/slow");
        provider.force_flush().expect("flush");

        let mut overall = None;
        let mut slow_route = None;
        while let Ok(s) = rx.try_recv() {
            if s.metric_name == HTTP_DURATION_METRIC {
                assert_eq!(
                    s.labels,
                    serde_json::json!({}),
                    "total series is unlabelled"
                );
                overall = Some(s);
            } else if s.metric_name == HTTP_ROUTE_DURATION_METRIC
                && s.labels["http.route"] == "/test/p95/slow"
            {
                slow_route = s.value_p95;
            }
        }
        let overall = overall.expect("unlabelled duration sample");
        assert!(overall.value_count.unwrap_or(0) >= 1001);
        let p95 = overall.value_p95.expect("p95");
        assert!(
            p95 < 100.0,
            "overall p95 {p95} must stay near the fast requests"
        );
        assert!(
            slow_route.is_some_and(|p| p >= 1000.0),
            "per-route p95 kept"
        );
    }

    #[test]
    fn read_rss_bytes_returns_nonzero_on_linux() {
        if cfg!(target_os = "linux") {
            let rss = read_rss_bytes().expect("/proc/self/status should be readable");
            assert!(rss > 0, "RSS should be non-zero for a running process");
        }
    }
}

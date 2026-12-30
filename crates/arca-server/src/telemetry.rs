//! OpenTelemetry export (OTLP), configured by `[monitoring.otlp]`.
//!
//! Everything here is built once at startup, and only when a signal is enabled:
//! without it no provider, thread or middleware exists.
//!
//! The SDK exports from a thread of its own, outside the tokio runtime, so a
//! slow or missing collector never delays a request.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use arca_proto::metrics::{MetricsRegistry, BUCKET_BOUNDS_MS};
use arca_proto::middleware::telemetry::LatencyObserver;
use opentelemetry::metrics::{Meter, MeterProvider};
use opentelemetry::trace::TracerProvider;
use opentelemetry::KeyValue;
use opentelemetry_otlp::{MetricExporter, SpanExporter, WithExportConfig, WithHttpConfig, WithTonicConfig};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider, Temporality};
use opentelemetry_sdk::trace::{Sampler, SdkTracerProvider, SpanData};
use opentelemetry_sdk::Resource;

use crate::config::{OtlpConfig, OtlpProtocol};
use crate::trace_request::RequestTracing;

/// How long the shutdown waits for the last export.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// The running exporters.
pub struct Telemetry {
    metrics: Option<(SdkMeterProvider, LatencyObserver)>,
    traces: Option<(SdkTracerProvider, Arc<RequestTracing>)>,
}

impl Telemetry {
    /// Starts the enabled exporters, or returns `None` when there are none.
    /// Must run inside the tokio runtime. An unreachable collector is not an
    /// error: exports are retried at every interval.
    pub fn start(
        config: Option<&OtlpConfig>,
        instance_id: Option<&str>,
        registry: Arc<MetricsRegistry>,
    ) -> Result<Option<Self>> {
        let Some(config) = config.filter(|c| c.metrics || c.traces) else {
            return Ok(None);
        };
        let resource = resource(config, instance_id);

        let metrics = if config.metrics {
            let exporter = Reporting::new("metrics", metric_exporter(config)?);
            let reader = PeriodicReader::builder(exporter)
                .with_interval(Duration::from_secs(config.metrics_interval_seconds))
                .build();
            let provider = SdkMeterProvider::builder()
                .with_resource(resource.clone())
                .with_reader(reader)
                .build();
            let observer = register_metrics(&provider.meter("arca"), registry);
            Some((provider, observer))
        } else {
            None
        };

        let traces = if config.traces {
            // Spans wait in a bounded queue and are dropped when it is full.
            let provider = SdkTracerProvider::builder()
                .with_resource(resource)
                .with_sampler(Sampler::TraceIdRatioBased(config.trace_sample_ratio))
                .with_batch_exporter(Reporting::new("traces", span_exporter(config)?))
                .build();
            let tracing = Arc::new(RequestTracing {
                tracer: provider.tracer("arca"),
                object_keys: config.trace_object_keys,
            });
            Some((provider, tracing))
        } else {
            None
        };

        tracing::info!(
            endpoint = %config.endpoint,
            protocol = ?config.protocol,
            metrics = config.metrics,
            traces = config.traces,
            "OpenTelemetry export enabled"
        );
        Ok(Some(Self { metrics, traces }))
    }

    /// Where the router reports latencies, when metrics are exported.
    pub fn latency_observer(&self) -> Option<LatencyObserver> {
        self.metrics.as_ref().map(|(_, observer)| observer.clone())
    }

    /// The request tracing to mount, when traces are exported.
    pub fn request_tracing(&self) -> Option<Arc<RequestTracing>> {
        self.traces.as_ref().map(|(_, tracing)| tracing.clone())
    }

    /// Exports what is pending and stops. Runs on a plain thread that is
    /// abandoned after [`SHUTDOWN_TIMEOUT`]: the SDK can block for longer than
    /// that on a collector that does not answer, and the runtime would wait for
    /// a blocking task of its own.
    pub async fn shutdown(self) {
        let (done, finished) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            // A failed export was already reported by `Reporting`.
            if let Some((provider, _)) = self.traces {
                let _ = provider.shutdown();
            }
            if let Some((provider, _)) = self.metrics {
                let _ = provider.shutdown();
            }
            let _ = done.send(());
        });
        if tokio::time::timeout(SHUTDOWN_TIMEOUT, finished).await.is_err() {
            tracing::warn!("OpenTelemetry export did not finish in time, the last data is lost");
        }
    }
}

fn resource(config: &OtlpConfig, instance_id: Option<&str>) -> Resource {
    let mut resource = Resource::builder()
        .with_service_name(config.service_name.clone())
        .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")));
    if let Some(id) = instance_id {
        resource = resource.with_attribute(KeyValue::new("service.instance.id", id.to_string()));
    }
    resource.build()
}

fn read_ca(config: &OtlpConfig) -> Result<Option<Vec<u8>>> {
    config
        .ca_file
        .as_ref()
        .map(|path| {
            std::fs::read(path).with_context(|| format!("[monitoring.otlp] reading ca_file {path}"))
        })
        .transpose()
}

/// Builds the exporter of one signal. The builders share their methods but no
/// public trait covers them all, hence the macro.
macro_rules! build_exporter {
    ($exporter:ident, $config:expr, $path:literal) => {{
        let config: &OtlpConfig = $config;
        match config.protocol {
            OtlpProtocol::Grpc => {
                let mut builder = $exporter::builder()
                    .with_tonic()
                    .with_endpoint(config.endpoint.clone())
                    .with_metadata(tonic::metadata::MetadataMap::from_headers(
                        config.headers.to_header_map()?,
                    ));
                if config.endpoint.starts_with("https://") {
                    builder = builder.with_tls_config(grpc_tls(config)?);
                }
                builder.build()
            }
            OtlpProtocol::Http => $exporter::builder()
                .with_http()
                .with_http_client(http_client(config)?)
                .with_endpoint(format!("{}{}", config.endpoint.trim_end_matches('/'), $path))
                .with_headers(config.headers.0.clone().into_iter().collect::<HashMap<_, _>>())
                .build(),
        }
        .context(concat!("[monitoring.otlp] building the exporter for ", $path))
    }};
}

fn metric_exporter(config: &OtlpConfig) -> Result<MetricExporter> {
    build_exporter!(MetricExporter, config, "/v1/metrics")
}

fn span_exporter(config: &OtlpConfig) -> Result<SpanExporter> {
    build_exporter!(SpanExporter, config, "/v1/traces")
}

fn grpc_tls(config: &OtlpConfig) -> Result<tonic::transport::ClientTlsConfig> {
    let mut tls = tonic::transport::ClientTlsConfig::new().with_native_roots();
    if let Some(ca) = read_ca(config)? {
        tls = tls.ca_certificate(tonic::transport::Certificate::from_pem(ca));
    }
    Ok(tls)
}

/// The blocking client: the SDK threads have no tokio reactor for the async
/// one. It must be built outside the runtime, hence the thread.
fn http_client(config: &OtlpConfig) -> Result<reqwest::blocking::Client> {
    let ca = read_ca(config)?;
    std::thread::spawn(move || -> Result<reqwest::blocking::Client> {
        let mut builder = reqwest::blocking::Client::builder();
        if let Some(ca) = ca {
            builder = builder.add_root_certificate(reqwest::Certificate::from_pem(&ca)?);
        }
        Ok(builder.build()?)
    })
    .join()
    .map_err(|_| anyhow::anyhow!("the OTLP HTTP client thread panicked"))?
    .context("[monitoring.otlp] building the HTTP client")
}

/// Registers the metrics of `/admin/metrics` under the same names. Counters and
/// gauges are read from `registry` at every export. The SDK takes no histogram
/// that is already aggregated, so latencies go through the returned observer.
fn register_metrics(meter: &Meter, registry: Arc<MetricsRegistry>) -> LatencyObserver {
    let r = registry.clone();
    meter
        .u64_observable_counter("arca_requests_total")
        .with_description("Total number of requests by operation and status class")
        .with_callback(move |observer| {
            for (operation, status, count) in r.request_counts() {
                observer.observe(
                    count,
                    &[KeyValue::new("operation", operation), KeyValue::new("status", status)],
                );
            }
        })
        .build();

    let r = registry.clone();
    meter
        .u64_observable_gauge("arca_active_connections")
        .with_description("Current number of active HTTP connections")
        .with_callback(move |o| o.observe(r.active_connections.load(Ordering::Relaxed), &[]))
        .build();

    // Published by the metrics snapshot worker: nothing to report before its
    // first run, and no database query from here.
    let store_gauges: [(&'static str, &'static str, fn(&arca_core::StorageStats) -> u64); 3] = [
        ("arca_buckets_total", "Total number of buckets", |s| s.bucket_count),
        ("arca_objects_total", "Total number of objects", |s| s.object_count),
        ("arca_storage_bytes_total", "Total storage size in bytes", |s| s.total_size_bytes),
    ];
    for (name, description, value) in store_gauges {
        let r = registry.clone();
        meter
            .u64_observable_gauge(name)
            .with_description(description)
            .with_callback(move |o| {
                if let Some(stats) = r.store_stats() {
                    o.observe(value(&stats), &[]);
                }
            })
            .build();
    }

    let r = registry.clone();
    meter
        .u64_observable_counter("arca_blob_delete_failures_total")
        .with_description("Blob-delete failures during object deletion (orphan blobs left for GC)")
        .with_callback(move |o| o.observe(r.blob_delete_failures.load(Ordering::Relaxed), &[]))
        .build();
    let r = registry.clone();
    meter
        .u64_observable_counter("arca_blobs_reclaimed_total")
        .with_description("Orphan blob files reclaimed by the single-node blob GC worker")
        .with_callback(move |o| o.observe(r.blobs_reclaimed.load(Ordering::Relaxed), &[]))
        .build();

    if let Some(compression) = registry.compression.clone() {
        register_compression_metrics(meter, compression);
    }

    let latency = meter
        .u64_histogram("arca_request_duration_ms")
        .with_description("Request duration histogram in milliseconds")
        .with_boundaries(BUCKET_BOUNDS_MS.iter().map(|&b| b as f64).collect())
        .build();
    Arc::new(move |operation, ms| latency.record(ms, &[KeyValue::new("operation", operation)]))
}

fn register_compression_metrics(
    meter: &Meter,
    compression: Arc<arca_core::store::CompressionMetrics>,
) {
    let c = compression.clone();
    meter
        .u64_observable_counter("arca_compression_plaintext_bytes_total")
        .with_description("Total plaintext bytes seen by compression, per algorithm")
        .with_callback(move |o| {
            for (algorithm, plain, _) in c.snapshot_bytes() {
                o.observe(plain, &[KeyValue::new("algorithm", algorithm.as_str())]);
            }
        })
        .build();
    let c = compression.clone();
    meter
        .u64_observable_counter("arca_compression_compressed_bytes_total")
        .with_description("Total on-disk bytes after compression, per algorithm")
        .with_callback(move |o| {
            for (algorithm, _, compressed) in c.snapshot_bytes() {
                o.observe(compressed, &[KeyValue::new("algorithm", algorithm.as_str())]);
            }
        })
        .build();
    let c = compression.clone();
    meter
        .u64_observable_counter("arca_compression_skipped_total")
        .with_description("Writes that bypassed compression, by reason")
        .with_callback(move |o| {
            let (disabled, mime, size) = c.snapshot_skipped();
            for (reason, count) in [("disabled", disabled), ("mime", mime), ("size", size)] {
                o.observe(count, &[KeyValue::new("reason", reason)]);
            }
        })
        .build();
    meter
        .f64_observable_gauge("arca_storage_compression_ratio")
        .with_description("Plaintext divided by compressed bytes (higher = better)")
        .with_callback(move |o| {
            let (plain, compressed) = compression
                .snapshot_bytes()
                .iter()
                .fold((0u64, 0u64), |(p, c), (_, plain, comp)| (p + plain, c + comp));
            let ratio = if compressed > 0 { plain as f64 / compressed as f64 } else { 0.0 };
            o.observe(ratio, &[]);
        })
        .build();
}

/// Logs when an exporter starts failing and when it recovers, not every
/// attempt: a collector can stay down for days.
#[derive(Debug)]
struct Reporting<E> {
    signal: &'static str,
    inner: E,
    failing: AtomicBool,
}

impl<E> Reporting<E> {
    fn new(signal: &'static str, inner: E) -> Self {
        Self { signal, inner, failing: AtomicBool::new(false) }
    }

    fn report(&self, result: &OTelSdkResult) {
        let failed = result.is_err();
        if self.failing.swap(failed, Ordering::Relaxed) == failed {
            return;
        }
        match result {
            Err(e) => tracing::warn!(
                signal = self.signal, error = %e,
                "OpenTelemetry export is failing"
            ),
            Ok(()) => tracing::info!(signal = self.signal, "OpenTelemetry export recovered"),
        }
    }
}

impl<E: PushMetricExporter> PushMetricExporter for Reporting<E> {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        let result = self.inner.export(metrics).await;
        self.report(&result);
        result
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn temporality(&self) -> Temporality {
        self.inner.temporality()
    }
}

impl<E: opentelemetry_sdk::trace::SpanExporter> opentelemetry_sdk::trace::SpanExporter
    for Reporting<E>
{
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let result = self.inner.export(batch).await;
        self.report(&result);
        result
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_sdk::error::OTelSdkError;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
    use opentelemetry_sdk::metrics::InMemoryMetricExporter;

    fn labels<'a>(attributes: impl Iterator<Item = &'a KeyValue>) -> String {
        let mut labels: Vec<_> =
            attributes.map(|a| format!("{}=\"{}\"", a.key, a.value)).collect();
        labels.sort();
        if labels.is_empty() { String::new() } else { format!("{{{}}}", labels.join(",")) }
    }

    /// Everything exported, written as `/admin/metrics` writes it.
    fn exported_as_prometheus(metrics: &[ResourceMetrics]) -> Vec<String> {
        let mut out = Vec::new();
        for metric in metrics.iter().flat_map(|r| r.scope_metrics()).flat_map(|s| s.metrics()) {
            let name = metric.name();
            match metric.data() {
                AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                    for p in sum.data_points() {
                        out.push(format!("{name}{} {}", labels(p.attributes()), p.value()));
                    }
                }
                AggregatedMetrics::U64(MetricData::Gauge(gauge)) => {
                    for p in gauge.data_points() {
                        out.push(format!("{name}{} {}", labels(p.attributes()), p.value()));
                    }
                }
                AggregatedMetrics::F64(MetricData::Gauge(gauge)) => {
                    for p in gauge.data_points() {
                        out.push(format!("{name}{} {:.4}", labels(p.attributes()), p.value()));
                    }
                }
                AggregatedMetrics::U64(MetricData::Histogram(histogram)) => {
                    for p in histogram.data_points() {
                        let operation = labels(p.attributes());
                        let operation = operation.trim_matches(['{', '}']);
                        let bounds = p.bounds().map(|b| b.to_string()).chain(["+Inf".into()]);
                        let mut cumulative = 0;
                        for (bound, count) in bounds.zip(p.bucket_counts()) {
                            cumulative += count;
                            out.push(format!(
                                "{name}_bucket{{{operation},le=\"{bound}\"}} {cumulative}"
                            ));
                        }
                        out.push(format!("{name}_sum{{{operation}}} {}", p.sum()));
                        out.push(format!("{name}_count{{{operation}}} {}", p.count()));
                    }
                }
                other => panic!("unexpected data for {name}: {other:?}"),
            }
        }
        out.sort();
        out
    }

    #[test]
    fn exports_the_same_series_as_the_prometheus_endpoint() {
        let mut registry = MetricsRegistry::new();
        registry.set_compression(Arc::new(arca_core::store::CompressionMetrics::new()));
        let registry = Arc::new(registry);
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder().with_periodic_exporter(exporter.clone()).build();
        let observe = register_metrics(&provider.meter("arca"), registry.clone());

        // Bounds, between bounds, zero and beyond the last bound.
        for (operation, status, ms) in [
            ("PutObject", 200, 0),
            ("PutObject", 200, 1),
            ("PutObject", 503, 7),
            ("GetObject", 404, 5000),
            ("GetObject", 200, 9999),
        ] {
            registry.record_request(operation, status, ms);
            observe(operation, ms);
        }
        registry.record_blob_delete_failure();
        registry.record_blobs_reclaimed(3);
        registry.active_connections.store(2, Ordering::Relaxed);
        registry.set_store_stats(arca_core::StorageStats {
            bucket_count: 4,
            object_count: 50,
            total_size_bytes: 600,
        });

        provider.force_flush().unwrap();
        let mut prometheus: Vec<String> = registry
            .render_prometheus(4, 50, 600)
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(str::to_string)
            .collect();
        prometheus.sort();
        assert_eq!(exported_as_prometheus(&exporter.get_finished_metrics().unwrap()), prometheus);
    }

    #[test]
    fn store_gauges_are_absent_before_the_first_snapshot() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder().with_periodic_exporter(exporter.clone()).build();
        let _observe = register_metrics(&provider.meter("arca"), Arc::new(MetricsRegistry::new()));
        provider.force_flush().unwrap();
        let series = exported_as_prometheus(&exporter.get_finished_metrics().unwrap());
        assert!(series.iter().any(|s| s.starts_with("arca_active_connections")));
        assert!(!series.iter().any(|s| s.starts_with("arca_buckets_total")), "{series:?}");
    }

    #[test]
    fn nothing_starts_unless_a_signal_is_enabled() {
        let registry = Arc::new(MetricsRegistry::new());
        assert!(Telemetry::start(None, None, registry.clone()).unwrap().is_none());
        let config: OtlpConfig = toml::from_str("endpoint = \"http://127.0.0.1:1\"").unwrap();
        assert!(Telemetry::start(Some(&config), None, registry).unwrap().is_none());
    }

    #[test]
    fn a_failure_is_reported_once_until_it_recovers() {
        let reporting = Reporting::new("metrics", ());
        let failure = || Err(OTelSdkError::InternalFailure("down".into()));
        assert!(!reporting.failing.load(Ordering::Relaxed));
        reporting.report(&failure());
        assert!(reporting.failing.load(Ordering::Relaxed));
        reporting.report(&failure());
        reporting.report(&Ok(()));
        assert!(!reporting.failing.load(Ordering::Relaxed));
    }

    /// Both transports start with no collector there, and the shutdown gives up
    /// on one that accepts connections and never answers.
    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_is_bounded_when_the_collector_hangs() {
        crate::crypto::ensure_default_crypto_provider();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let stop = |protocol: &'static str| {
            let config: OtlpConfig = toml::from_str(&format!(
                "endpoint = \"{endpoint}\"\nprotocol = \"{protocol}\"\nmetrics = true\ntraces = true"
            ))
            .unwrap();
            async move {
                let registry = Arc::new(MetricsRegistry::new());
                let telemetry =
                    Telemetry::start(Some(&config), Some("node-1"), registry).unwrap().unwrap();
                let tracer = telemetry.request_tracing().unwrap().tracer.clone();
                opentelemetry::trace::Tracer::in_span(&tracer, "pending", |_| {});
                let start = std::time::Instant::now();
                telemetry.shutdown().await;
                assert!(
                    start.elapsed() < SHUTDOWN_TIMEOUT + Duration::from_secs(2),
                    "{protocol} took {:?}",
                    start.elapsed()
                );
            }
        };
        tokio::join!(stop("grpc"), stop("http"));
    }
}

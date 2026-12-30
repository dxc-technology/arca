//! The span of each request, mounted around the router only when
//! `[monitoring.otlp]` enables traces.

use std::borrow::Cow;
use std::sync::Arc;

use arca_proto::middleware::audit::classify_operation;
use arca_proto::s3_operation::split_routed_path;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::{FutureExt, SpanKind, Status, TraceContextExt, Tracer};
use opentelemetry::KeyValue;
use opentelemetry_http::HeaderExtractor;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracer;

#[derive(Clone)]
pub struct RequestTracing {
    pub tracer: SdkTracer,
    /// Record object keys (`trace_object_keys`).
    pub object_keys: bool,
}

/// The span name, or `None` for a request that gets no span: probes, and
/// cluster traffic that does not serve a traced request.
fn span_name(request: &Request, has_parent: bool) -> Option<Cow<'static, str>> {
    let path = request.uri().path();
    if let Some(rest) = path.strip_prefix("/cluster/v1/") {
        let route = rest.split('/').next().unwrap_or_default();
        return has_parent.then(|| format!("Cluster::{route}").into());
    }
    if request.method() == http::Method::OPTIONS {
        return None;
    }
    match classify_operation(request.method().as_str(), path, request.uri().query()) {
        "Admin::Health" | "Admin::Metrics" => None,
        operation => Some(operation.into()),
    }
}

/// Opens the request span, as a child of an incoming `traceparent`. The span
/// ends when the response starts, like the recorded latency. The query string
/// and the headers are never recorded: they can carry credentials.
pub async fn trace_middleware(
    State(tracing): State<Arc<RequestTracing>>,
    request: Request,
    next: Next,
) -> Response {
    let parent = TraceContextPropagator::new().extract(&HeaderExtractor(request.headers()));
    let Some(name) = span_name(&request, parent.has_active_span()) else {
        return next.run(request).await;
    };

    let path = request.uri().path();
    let mut attributes = vec![KeyValue::new("http.request.method", request.method().to_string())];
    if !path.starts_with("/admin/") && !path.starts_with("/cluster/") {
        if let Some((bucket, key)) = split_routed_path(path) {
            if !bucket.is_empty() {
                attributes.push(KeyValue::new("arca.bucket", bucket.to_string()));
            }
            if let Some(key) = key.filter(|_| tracing.object_keys) {
                attributes.push(KeyValue::new("arca.key", key.to_string()));
            }
        }
    }
    let span = tracing
        .tracer
        .span_builder(name)
        .with_kind(SpanKind::Server)
        .with_attributes(attributes)
        .start_with_context(&tracing.tracer, &parent);
    let cx = parent.with_span(span);

    let response = next.run(request).with_context(cx.clone()).await;

    let span = cx.span();
    let status = response.status();
    span.set_attribute(KeyValue::new("http.response.status_code", i64::from(status.as_u16())));
    if let Some(id) = response.headers().get("x-amz-request-id").and_then(|v| v.to_str().ok()) {
        span.set_attribute(KeyValue::new("arca.request_id", id.to_string()));
    }
    if status.is_server_error() {
        span.set_status(Status::error(""));
    }
    span.end();
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::Router;
    use opentelemetry::trace::TracerProvider;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, Sampler, SdkTracerProvider, SpanData};
    use tower::ServiceExt as _;

    const TRACE: &str = "0af7651916cd43dd8448eb211c80319c";
    const PARENT: &str = "b7ad6b7169203331";

    /// Sends one request and returns the spans it produced.
    async fn spans(
        uri: &str,
        traceparent: Option<&str>,
        object_keys: bool,
        ratio: f64,
        status: u16,
    ) -> Vec<SpanData> {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_sampler(Sampler::TraceIdRatioBased(ratio))
            .with_simple_exporter(exporter.clone())
            .build();
        let state = Arc::new(RequestTracing { tracer: provider.tracer("test"), object_keys });
        let app = Router::new()
            .fallback(move || async move {
                (http::StatusCode::from_u16(status).unwrap(), [("x-amz-request-id", "req-1")])
            })
            .layer(axum::middleware::from_fn_with_state(state, trace_middleware));
        let mut request = http::Request::get(uri).header("authorization", "canary-header");
        if let Some(value) = traceparent {
            request = request.header("traceparent", value);
        }
        app.oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
        exporter.get_finished_spans().unwrap()
    }

    fn attribute(span: &SpanData, name: &str) -> Option<String> {
        span.attributes.iter().find(|a| a.key.as_str() == name).map(|a| a.value.to_string())
    }

    #[tokio::test]
    async fn describes_the_request_without_secrets() {
        let spans = spans("/photos/a/b.jpg?X-Amz-Signature=canary", None, false, 1.0, 200).await;
        let [span] = &spans[..] else { panic!("{spans:?}") };
        assert_eq!(span.name, "GetObject");
        assert_eq!(attribute(span, "arca.bucket").as_deref(), Some("photos"));
        assert_eq!(attribute(span, "http.response.status_code").as_deref(), Some("200"));
        assert_eq!(attribute(span, "arca.request_id").as_deref(), Some("req-1"));
        assert_eq!(span.status, Status::Unset);
        let everything = format!("{span:?}");
        assert!(!everything.contains("canary") && !everything.contains("b.jpg"), "{everything}");
    }

    #[tokio::test]
    async fn records_the_key_only_on_request_and_marks_server_errors() {
        let spans = spans("/photos/a/b.jpg", None, true, 1.0, 503).await;
        assert_eq!(attribute(&spans[0], "arca.key").as_deref(), Some("a/b.jpg"));
        assert_eq!(spans[0].status, Status::error(""));
    }

    #[tokio::test]
    async fn continues_the_trace_of_the_caller() {
        let header = format!("00-{TRACE}-{PARENT}-01");
        let spans = spans("/photos/k", Some(&header), false, 1.0, 200).await;
        assert_eq!(spans[0].span_context.trace_id().to_string(), TRACE);
        assert_eq!(spans[0].parent_span_id.to_string(), PARENT);
    }

    #[tokio::test]
    async fn the_caller_does_not_decide_the_sampling() {
        let sampled = format!("00-{TRACE}-{PARENT}-01");
        assert!(spans("/photos/k", Some(&sampled), false, 0.0, 200).await.is_empty());
        let unsampled = format!("00-{TRACE}-{PARENT}-00");
        assert_eq!(spans("/photos/k", Some(&unsampled), false, 1.0, 200).await.len(), 1);
    }

    #[tokio::test]
    async fn probes_and_untraced_cluster_traffic_get_no_span() {
        for uri in ["/admin/health", "/admin/metrics", "/cluster/v1/ping"] {
            assert!(spans(uri, None, false, 1.0, 200).await.is_empty(), "{uri}");
        }
        let header = format!("00-{TRACE}-{PARENT}-01");
        let spans = spans("/cluster/v1/blob/some-id", Some(&header), true, 1.0, 200).await;
        assert_eq!(spans[0].name, "Cluster::blob");
        assert_eq!(attribute(&spans[0], "arca.bucket"), None);
    }
}

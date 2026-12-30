//! The span of each request, mounted around the router only when
//! `[monitoring.otlp]` enables traces.

use std::borrow::Cow;
use std::sync::Arc;

use arca_proto::middleware::audit::classify_operation;
use arca_proto::middleware::telemetry::TraceId;
use arca_proto::s3_operation::split_routed_path;
use axum::extract::{MatchedPath, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::{
    FutureExt, SpanContext, SpanKind, Status, TraceContextExt, Tracer,
};
use opentelemetry::{Context, KeyValue};
use opentelemetry_http::HeaderExtractor;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{
    IdGenerator, RandomIdGenerator, Sampler, SamplingDecision, SdkTracer, ShouldSample,
};

#[derive(Clone)]
pub struct RequestTracing {
    pub tracer: SdkTracer,
    /// Record object keys (`trace_object_keys`).
    pub object_keys: bool,
    /// Share of the requests to trace (`trace_sample_ratio`).
    pub sample_ratio: f64,
}

/// The sampler of the provider: a new trace is drawn by `ratio`, a span with a
/// parent follows it. The middlewares decide which parents to follow.
pub fn sampler(ratio: f64) -> Sampler {
    Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(ratio)))
}

/// Draws whether to record a trace started by a client. Neither its sampled
/// flag nor its trace id counts, or a client could choose to be recorded: the
/// ratio applies to an id drawn here.
fn draw(ratio: f64) -> bool {
    let id = RandomIdGenerator::default().new_trace_id();
    let result = Sampler::TraceIdRatioBased(ratio)
        .should_sample(None, id, "", &SpanKind::Server, &[], &[]);
    result.decision == SamplingDecision::RecordAndSample
}

fn remote_parent(request: &Request) -> Context {
    TraceContextPropagator::new()
        .extract_with_context(&Context::new(), &HeaderExtractor(request.headers()))
}

/// The span name of a client request, or `None` when it gets no span: probes,
/// and cluster routes, which [`trace_peer_middleware`] handles.
fn span_name(request: &Request) -> Option<&'static str> {
    let path = request.uri().path();
    if request.method() == http::Method::OPTIONS || path.starts_with("/cluster/") {
        return None;
    }
    match classify_operation(request.method().as_str(), path, request.uri().query()) {
        "Admin::Health" | "Admin::Metrics" => None,
        operation => Some(operation),
    }
}

/// Runs the rest of the request in a server span. The span ends when the
/// response starts, like the recorded latency.
async fn run_in_span(
    tracer: &SdkTracer,
    name: Cow<'static, str>,
    mut attributes: Vec<KeyValue>,
    parent: Context,
    mut request: Request,
    next: Next,
) -> Response {
    attributes.push(KeyValue::new("http.request.method", request.method().to_string()));
    let span = tracer
        .span_builder(name)
        .with_kind(SpanKind::Server)
        .with_attributes(attributes)
        .start_with_context(tracer, &parent);
    let cx = parent.with_span(span);
    let trace = cx.span().span_context().clone();
    if trace.is_sampled() {
        request.extensions_mut().insert(TraceId(trace.trace_id().to_string()));
    }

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

/// Traces client requests, continuing an incoming `traceparent`. The query
/// string and the headers are never recorded: they can carry credentials.
pub async fn trace_middleware(
    State(tracing): State<Arc<RequestTracing>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(name) = span_name(&request) else {
        return next.run(request).await;
    };

    let mut parent = remote_parent(&request);
    if parent.has_active_span() {
        let caller = parent.span().span_context().clone();
        parent = Context::new().with_remote_span_context(SpanContext::new(
            caller.trace_id(),
            caller.span_id(),
            caller.trace_flags().with_sampled(draw(tracing.sample_ratio)),
            true,
            caller.trace_state().clone(),
        ));
    }

    let mut attributes = Vec::new();
    let path = request.uri().path();
    if !path.starts_with("/admin/") {
        if let Some((bucket, key)) = split_routed_path(path) {
            if !bucket.is_empty() {
                attributes.push(KeyValue::new("arca.bucket", bucket.to_string()));
            }
            if let Some(key) = key.filter(|_| tracing.object_keys) {
                attributes.push(KeyValue::new("arca.key", key.to_string()));
            }
        }
    }
    run_in_span(&tracing.tracer, name.into(), attributes, parent, request, next).await
}

/// Continues the trace of a cluster peer. Mounted inside the authentication of
/// the cluster routes, so it can follow the peer's sampling decision. Calls
/// that serve no traced request carry no `traceparent` and get no span.
pub async fn trace_peer_middleware(
    State(tracing): State<Arc<RequestTracing>>,
    request: Request,
    next: Next,
) -> Response {
    let parent = remote_parent(&request);
    let name = request
        .extensions()
        .get::<MatchedPath>()
        .filter(|_| parent.span().span_context().is_sampled())
        .and_then(|route| route.as_str().split("/v1/").nth(1))
        .and_then(|route| route.split('/').next())
        .map(|route| format!("Cluster::{route}"));
    let Some(name) = name else {
        return next.run(request).await;
    };
    run_in_span(&tracing.tracer, name.into(), Vec::new(), parent, request, next).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::Router;
    use opentelemetry::trace::TracerProvider;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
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
            .with_sampler(sampler(ratio))
            .with_simple_exporter(exporter.clone())
            .build();
        let state = Arc::new(RequestTracing {
            tracer: provider.tracer("test"),
            object_keys,
            sample_ratio: ratio,
        });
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
        let unsampled = format!("00-{TRACE}-{PARENT}-00");
        assert_eq!(spans("/photos/k", Some(&unsampled), false, 1.0, 200).await.len(), 1);

        // The lowest trace id passes any ratio above zero, if it counted.
        let chosen = format!("00-{:032x}-{PARENT}-01", 1);
        assert!(spans("/photos/k", Some(&chosen), false, 0.0, 200).await.is_empty());
        let mut recorded = 0;
        for _ in 0..1000 {
            recorded += spans("/photos/k", Some(&chosen), false, 0.1, 200).await.len();
        }
        assert!((30..200).contains(&recorded), "{recorded} of 1000 at ratio 0.1");
    }

    #[tokio::test]
    async fn only_a_recorded_request_carries_its_trace_id() {
        for (ratio, expected) in [(1.0, TRACE), (0.0, "none")] {
            let provider = SdkTracerProvider::builder().with_sampler(sampler(ratio)).build();
            let state = Arc::new(RequestTracing {
                tracer: provider.tracer("test"),
                object_keys: false,
                sample_ratio: ratio,
            });
            let app = Router::new()
                .fallback(|request: Request| async move {
                    let id = request.extensions().get::<TraceId>();
                    id.map_or("none".to_string(), |id| id.0.clone())
                })
                .layer(axum::middleware::from_fn_with_state(state, trace_middleware));
            let request = http::Request::get("/photos/k")
                .header("traceparent", format!("00-{TRACE}-{PARENT}-01"))
                .body(Body::empty())
                .unwrap();
            let body = app.oneshot(request).await.unwrap().into_body();
            assert_eq!(axum::body::to_bytes(body, 100).await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn probes_and_cluster_routes_get_no_client_span() {
        let header = format!("00-{TRACE}-{PARENT}-01");
        for uri in ["/admin/health", "/admin/metrics", "/cluster/v1/made-up-name"] {
            assert!(spans(uri, Some(&header), false, 1.0, 200).await.is_empty(), "{uri}");
        }
    }

    #[tokio::test]
    async fn a_peer_decides_the_sampling_and_the_route_names_the_span() {
        let sampled = format!("00-{TRACE}-{PARENT}-01");
        let unsampled = format!("00-{TRACE}-{PARENT}-00");
        for (traceparent, expected) in [(Some(&sampled), 1), (Some(&unsampled), 0), (None, 0)] {
            let exporter = InMemorySpanExporter::default();
            let provider = SdkTracerProvider::builder()
                .with_sampler(sampler(0.0))
                .with_simple_exporter(exporter.clone())
                .build();
            let state = Arc::new(RequestTracing {
                tracer: provider.tracer("test"),
                object_keys: true,
                sample_ratio: 0.0,
            });
            let routes = Router::new()
                .route("/v1/blob/{blob_id}", axum::routing::get(|| async {}))
                .layer(axum::middleware::from_fn_with_state(state, trace_peer_middleware));
            let app = Router::new().nest("/cluster", routes);
            let mut request = http::Request::get("/cluster/v1/blob/some-id");
            if let Some(value) = traceparent {
                request = request.header("traceparent", value);
            }
            app.oneshot(request.body(Body::empty()).unwrap()).await.unwrap();

            let spans = exporter.get_finished_spans().unwrap();
            assert_eq!(spans.len(), expected, "{traceparent:?}");
            if let Some(span) = spans.first() {
                assert_eq!(span.name, "Cluster::blob");
                assert_eq!(span.parent_span_id.to_string(), PARENT);
                assert!(!format!("{span:?}").contains("some-id"));
            }
        }
    }
}

//! Request telemetry middleware.
//!
//! Mounted by [`crate::router::build_router_with_telemetry`] only when request
//! telemetry is enabled: without it the router is the plain one, with no check
//! left on the request path.

use std::sync::Arc;
use std::time::Instant;

use axum::extract::State;
use axum::middleware::Next;
use axum::response::Response;

use super::audit::classify_operation;

/// The trace id of a recorded request, set in its extensions for the audit log.
#[derive(Clone)]
pub struct TraceId(pub String);

/// Receives the operation and the latency in milliseconds of every request.
pub type LatencyObserver = Arc<dyn Fn(&'static str, u64) + Send + Sync>;

/// Reports the latency of every request, as the audit middleware records it in
/// `MetricsRegistry`: same requests, same operation names, same unit.
pub async fn latency_middleware(
    State(observe): State<LatencyObserver>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let start = Instant::now();
    let operation = classify_operation(
        request.method().as_str(),
        request.uri().path(),
        request.uri().query(),
    );
    let response = next.run(request).await;
    observe(operation, start.elapsed().as_millis() as u64);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::get;
    use axum::Router;
    use std::sync::Mutex;
    use tower::ServiceExt as _;

    #[tokio::test]
    async fn reports_operation_and_latency() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let observer: LatencyObserver =
            Arc::new(move |op, ms| log.lock().unwrap().push((op, ms)));
        let app = Router::new()
            .route(
                "/{bucket}/{*key}",
                get(|| async {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }),
            )
            .layer(axum::middleware::from_fn_with_state(observer, latency_middleware));

        let request = http::Request::get("/b/k").body(Body::empty()).unwrap();
        app.oneshot(request).await.unwrap();

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "GetObject");
        assert!(seen[0].1 >= 20, "latency was {} ms", seen[0].1);
    }
}

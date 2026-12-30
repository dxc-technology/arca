//! S3-compatible HTTP router with Admin API.

use std::time::Duration;

use axum::routing::{delete, get, post, put};
use axum::Router;
use http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, ETAG};
use http::{HeaderName, Method};
use tower_http::cors::{AllowHeaders, CorsLayer};
use tower_http::classify::ServerErrorsFailureClass;
use tower_http::trace::{OnFailure, OnRequest, OnResponse, TraceLayer};

use crate::handlers::{admin, admin_export, admin_grants, admin_import, admin_monitoring, admin_notifications, admin_presigned_urls, admin_replication, admin_settings, admin_teams, admin_users, archive, bucket, cluster, maintenance, object};
use crate::middleware;
use crate::state::AppState;

/// Builds the Axum router with all S3 routes, Admin API routes, and middleware.
///
/// Layer order for S3 requests (outermost → innermost, i.e. request flows
/// top-down):
///   FailureLog → RequestId → Validate → IP RateLimit → Audit → Trace → CORS →
///   MaintenanceDrain → Auth → Credential RateLimit → [VirtualHost] → handlers
///
/// The first seven wrap every route (see the end of this function); the rest
/// apply to the S3 router only.
///
/// Admin routes live under `/admin/*` with their own auth middleware
/// (JSON errors instead of S3 XML). `/admin/health` is unauthenticated.
///
/// **NormalizeLayer must be applied outside the Router** (in main.rs)
/// because it needs to modify the URI *before* Axum routing (trailing slashes
/// and virtual-hosted-style addressing).
/// Auth reads the original URI from request extensions (set by NormalizeLayer).
pub fn build_router(state: AppState) -> Router {
    build_router_with_telemetry(state, RouterTelemetry::default())
}

/// Optional telemetry layers. With none, the router is the plain one.
#[derive(Default)]
pub struct RouterTelemetry {
    /// Receives the latency of every request.
    pub latency_observer: Option<middleware::telemetry::LatencyObserver>,
    /// Added to the authenticated cluster routes, inside their authentication:
    /// it only sees requests signed by a peer.
    pub cluster_layer: Option<Box<dyn FnOnce(Router<AppState>) -> Router<AppState>>>,
    /// Requests may carry a `TraceId` extension: record it in the audit log.
    pub trace_ids: bool,
}

/// [`build_router`], plus the given telemetry layers.
pub fn build_router_with_telemetry(
    state: AppState,
    telemetry: RouterTelemetry,
) -> Router {
    // --- S3 router ---
    let mut s3_app = Router::new()
        // Service-level: ListBuckets
        .route("/", get(bucket::list_buckets))
        // Bucket operations
        .route(
            "/{bucket}",
            get(bucket::get_bucket)
                .head(bucket::head_bucket)
                .put(bucket::create_bucket)
                .delete(bucket::delete_bucket)
                .post(bucket::post_bucket),
        )
        // Object operations
        .route(
            "/{bucket}/{*key}",
            get(object::get_object)
                .head(object::head_object)
                .put(object::put_object)
                .delete(object::delete_object)
                .post(object::post_object),
        );

    // Per-credential rate limiting (after auth, so identity is available).
    s3_app = s3_app.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        middleware::rate_limit::credential_rate_limit_middleware,
    ));

    // S3 auth middleware (returns S3 XML errors).
    s3_app = s3_app.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        middleware::auth::auth_middleware,
    ));

    // Maintenance-mode drain (Phase 30): when a maintenance-mode job runs on
    // this node, refuse every S3 request with 503 (outermost layer, so a drained
    // node short-circuits before auth). Admin API + worker are unaffected (this
    // is on the S3 router only); the graceful-shutdown drain is separate.
    s3_app = s3_app.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        middleware::maintenance_drain::maintenance_drain_middleware,
    ));

    // --- Admin router (authenticated endpoints) ---
    let admin_auth = Router::new()
        .route("/info", get(admin::info))
        .route("/stats", get(admin::stats))
        .route("/cluster", get(admin::cluster))
        // Maintenance jobs (Phase 30)
        .route(
            "/maintenance/jobs",
            get(maintenance::list_jobs)
                .post(maintenance::create_job)
                .delete(maintenance::clear_jobs),
        )
        .route(
            "/maintenance/jobs/{id}",
            get(maintenance::get_job).delete(maintenance::cancel_job),
        )
        .route("/maintenance/jobs/{id}/pause", post(maintenance::pause_job))
        .route("/maintenance/jobs/{id}/resume", post(maintenance::resume_job))
        // Legacy credential endpoints (operate on calling user's credentials)
        .route(
            "/credentials",
            get(admin::list_credentials).post(admin::create_credential),
        )
        .route(
            "/credentials/{access_key_id}",
            put(admin::update_credential).delete(admin::delete_credential),
        )
        .route("/archive", post(archive::archive))
        .route("/presign", post(admin::presign))
        // User management
        .route("/users", get(admin_users::list_users).post(admin_users::create_user))
        .route(
            "/users/{user_id}",
            get(admin_users::get_user)
                .put(admin_users::update_user)
                .delete(admin_users::delete_user),
        )
        .route(
            "/users/{user_id}/credentials",
            get(admin_users::list_user_credentials).post(admin_users::create_user_credential),
        )
        .route(
            "/users/{user_id}/grants",
            get(admin_users::list_user_grants),
        )
        .route(
            "/users/{user_id}/grants/{grant_id}",
            put(admin_users::attach_user_grant).delete(admin_users::detach_user_grant),
        )
        .route(
            "/users/{user_id}/effective-grants",
            get(admin_users::effective_user_grants),
        )
        .route(
            "/users/{user_id}/teams",
            get(admin_users::list_user_teams),
        )
        // Team management
        .route("/teams", get(admin_teams::list_teams).post(admin_teams::create_team))
        .route(
            "/teams/{team_id}",
            get(admin_teams::get_team)
                .put(admin_teams::update_team)
                .delete(admin_teams::delete_team),
        )
        .route(
            "/teams/{team_id}/members",
            get(admin_teams::list_members),
        )
        .route(
            "/teams/{team_id}/members/{user_id}",
            put(admin_teams::add_member).delete(admin_teams::remove_member),
        )
        .route(
            "/teams/{team_id}/grants",
            get(admin_teams::list_team_grants),
        )
        .route(
            "/teams/{team_id}/grants/{grant_id}",
            put(admin_teams::attach_team_grant).delete(admin_teams::detach_team_grant),
        )
        // TECHDEBT(TD-063): export/import, replication credentials and tests,
        // notification tests and presigned-url routes are missing from
        // documentation/docs/reference/admin-api.md.
        // Instance settings
        .route("/settings", get(admin_settings::list_settings))
        .route(
            "/settings/{key}",
            put(admin_settings::update_setting).delete(admin_settings::delete_setting),
        )
        // Audit log and metrics history
        .route("/audit", get(admin_monitoring::list_audit).delete(admin_monitoring::clear_audit))
        .route("/audit/stats", get(admin_monitoring::audit_stats))
        .route("/metrics/history", get(admin_monitoring::metrics_history))
        // Notification events
        .route("/notifications/events", get(admin_notifications::list_notification_events).delete(admin_notifications::clear_notification_events))
        .route("/notifications/events/count", get(admin_notifications::count_notification_events))
        .route("/notifications/test-webhook", post(admin_notifications::test_webhook))
        .route("/notifications/test-connector", post(admin_notifications::test_connector))
        // Presigned URL tracking
        .route("/presigned-urls", get(admin_presigned_urls::list_presigned_urls))
        .route("/presigned-urls/{id}", delete(admin_presigned_urls::delete_presigned_url))
        // Replication (Phase 28)
        .route(
            "/replication/journal",
            get(admin_replication::list_journal)
                .delete(admin_replication::clear_journal),
        )
        .route(
            "/replication/credentials",
            get(admin_replication::list_credentials),
        )
        .route(
            "/replication/credentials/{name}/usage",
            get(admin_replication::credential_usage),
        )
        .route(
            "/replication/credentials/{name}",
            post(admin_replication::upsert_credential)
                .delete(admin_replication::delete_credential),
        )
        .route("/replication/retry/{id}", post(admin_replication::retry_entry))
        .route(
            "/replication/test-destination",
            post(admin_replication::test_destination),
        )
        // Grant management
        .route("/grants", get(admin_grants::list_grants).post(admin_grants::create_grant))
        .route(
            "/grants/{grant_id}",
            get(admin_grants::get_grant)
                .put(admin_grants::update_grant)
                .delete(admin_grants::delete_grant),
        )
        // Configuration export/import
        .route("/export", get(admin_export::export))
        .route("/import", post(admin_import::import_config))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::admin_auth::admin_auth_middleware,
        ));

    // --- Admin router (identity-only: any authenticated user) ---
    // Self-introspection endpoints that need a valid SigV4 signature but no
    // additional admin grant. Lets a regular S3 user read their own username.
    let admin_identity = Router::new()
        .route("/me", get(admin_users::me))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::admin_auth::admin_identity_middleware,
        ));

    // --- Admin router (public endpoints) ---
    let admin_public = Router::new()
        .route("/health", get(admin::health))
        .route("/metrics", get(admin::prometheus_metrics));

    // --- Combine admin routers ---
    let admin = Router::new()
        .merge(admin_public)
        .merge(admin_identity)
        .merge(admin_auth);

    // --- Cluster router (Phase 29 HA) ---
    // Public inter-node liveness/identity probe — minimized to {status, node_id}
    // (no fingerprint or disk stats): everything else lives on the
    // authenticated ping.
    let cluster_public = Router::new().route("/v1/health", get(cluster::health));

    // Authenticated peer data endpoints: verbatim blob + object-row replication,
    // plus the decision H12 challenge-response ping the membership manager probes.
    // The cluster_auth middleware verifies the shared cluster credential and
    // enforces loop prevention; handlers no-op (404/503) when clustering is off.
    //
    // Body limit: the JSON endpoints carry small payloads (rows, control ops, manifest
    // cursors) — cap their bodies explicitly at 2 MiB instead of relying on the
    // framework default, so an authenticated-but-compromised peer cannot make a
    // receiver buffer arbitrary JSON. The blob route is added AFTER the
    // route_layer call, so it is deliberately NOT capped: blob bodies are
    // legitimately object-sized and stream to disk.
    let cluster_authed = Router::new()
        .route("/v1/ping", get(cluster::ping))
        .route("/v1/object", post(cluster::receive_object))
        .route("/v1/object/delete", post(cluster::receive_version_delete))
        .route("/v1/op", post(cluster::receive_op))
        .route("/v1/manifest", post(cluster::manifest))
        .route("/v1/bucket-empty", post(cluster::bucket_empty))
        .route("/v1/control-snapshot", get(cluster::control_snapshot))
        // Admin proxy receive routes (decision H9): serve THIS
        // node's node-local admin pages (audit, metrics history, notification
        // events, replication journal) to a peer proxying a console `?node=`
        // query. Query filters travel as small JSON bodies (like the manifest
        // request, keeping the signed payload UNSIGNED-PAYLOAD), so the 2 MiB
        // cap applies.
        .route("/v1/admin/audit", post(cluster::admin_audit))
        .route("/v1/admin/metrics-history", post(cluster::admin_metrics_history))
        .route(
            "/v1/admin/notification-events",
            post(cluster::admin_notification_events),
        )
        .route(
            "/v1/admin/replication-journal",
            post(cluster::admin_replication_journal),
        )
        .route_layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024))
        .route(
            "/v1/blob/{blob_id}",
            put(cluster::receive_blob).get(cluster::get_blob),
        );
    let cluster_authed = match telemetry.cluster_layer {
        Some(add_layer) => add_layer(cluster_authed),
        None => cluster_authed,
    };
    let cluster_authed = cluster_authed
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::cluster_auth::cluster_auth_middleware,
        ));

    let cluster_router = Router::new().merge(cluster_public).merge(cluster_authed);

    // --- CORS layer ---
    // Allows the web console (running on a different origin) and third-party
    // clients to access both S3 and Admin API endpoints.
    let cors = CorsLayer::very_permissive()
        .allow_methods([
            Method::GET,
            Method::PUT,
            Method::POST,
            Method::DELETE,
            Method::HEAD,
            Method::OPTIONS,
        ])
        .allow_headers(AllowHeaders::list([
            AUTHORIZATION,
            CONTENT_TYPE,
            HeaderName::from_static("x-amz-content-sha256"),
            HeaderName::from_static("x-amz-date"),
            HeaderName::from_static("x-amz-copy-source"),
            HeaderName::from_static("x-amz-metadata-directive"),
            HeaderName::from_static("x-amz-server-side-encryption-customer-algorithm"),
            HeaderName::from_static("x-amz-server-side-encryption-customer-key"),
            HeaderName::from_static("x-amz-server-side-encryption-customer-key-md5"),
            HeaderName::from_static("x-amz-copy-source-server-side-encryption-customer-algorithm"),
            HeaderName::from_static("x-amz-copy-source-server-side-encryption-customer-key"),
            HeaderName::from_static("x-amz-copy-source-server-side-encryption-customer-key-md5"),
            HeaderName::from_static("x-amz-tagging"),
            HeaderName::from_static("x-amz-tagging-directive"),
            HeaderName::from_static("x-amz-object-lock-mode"),
            HeaderName::from_static("x-amz-object-lock-retain-until-date"),
            HeaderName::from_static("x-amz-object-lock-legal-hold"),
            HeaderName::from_static("x-amz-object-lock-legal-hold-status"),
            HeaderName::from_static("x-amz-bypass-governance-retention"),
            HeaderName::from_static("x-amz-checksum-algorithm"),
            HeaderName::from_static("x-amz-checksum-sha256"),
            HeaderName::from_static("x-amz-checksum-crc32"),
            HeaderName::from_static("x-amz-checksum-crc32c"),
            HeaderName::from_static("x-amz-checksum-crc64nvme"),
            HeaderName::from_static("x-amz-checksum-sha1"),
            HeaderName::from_static("x-amz-storage-class"),
            HeaderName::from_static("x-amz-object-attributes"),
        ]))
        .expose_headers([
            ETAG,
            CONTENT_LENGTH,
            HeaderName::from_static("content-disposition"),
            HeaderName::from_static("x-amz-request-id"),
            HeaderName::from_static("x-amz-server-side-encryption"),
            HeaderName::from_static("x-amz-server-side-encryption-customer-algorithm"),
            HeaderName::from_static("x-amz-server-side-encryption-customer-key-md5"),
            HeaderName::from_static("x-amz-version-id"),
            HeaderName::from_static("x-amz-object-lock-mode"),
            HeaderName::from_static("x-amz-object-lock-retain-until-date"),
            HeaderName::from_static("x-amz-object-lock-legal-hold"),
            HeaderName::from_static("x-amz-checksum-sha256"),
            HeaderName::from_static("x-amz-checksum-crc32"),
            HeaderName::from_static("x-amz-checksum-crc32c"),
            HeaderName::from_static("x-amz-checksum-crc64nvme"),
            HeaderName::from_static("x-amz-checksum-sha1"),
            HeaderName::from_static("x-amz-storage-class"),
        ]);

    // --- Merge everything ---
    // Admin routes are nested under /admin, S3 routes at root.
    // Layer order (outermost → innermost):
    //   FailureLog → RequestId → Validate → IP RateLimit → Audit → Trace → CORS → then the
    //   per-router layers (S3: MaintenanceDrain → Auth → Credential RateLimit
    //   → [VirtualHost]; admin and cluster: their own auth) → Handlers
    let app = Router::new()
        .nest("/admin", admin)
        .nest("/cluster", cluster_router)
        .merge(s3_app)
        .layer(cors)
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(request_span)
                .on_request(RequestLogger)
                .on_response(ResponseLogger)
                .on_failure(BodyFailureLogger),
        );
    let app = if telemetry.trace_ids {
        app.layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::audit::audit_middleware::<true>,
        ))
    } else {
        app.layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::audit::audit_middleware::<false>,
        ))
    };
    // Next to Audit, which feeds the internal metrics: both see the same requests.
    let app = match telemetry.latency_observer {
        Some(observer) => app.layer(axum::middleware::from_fn_with_state(
            observer,
            middleware::telemetry::latency_middleware,
        )),
        None => app,
    };
    app
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::rate_limit::ip_rate_limit_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::validate::validate_middleware,
        ))
        .layer(axum::middleware::from_fn(
            middleware::request_id::request_id_middleware,
        ))
        // Outermost: it sees every response (also the 503 SlowDown of the IP
        // rate limit) with its x-amz-request-id header already set.
        .layer(axum::middleware::from_fn(
            middleware::failure_log::failure_log_middleware,
        ))
        .with_state(state)
}

/// A request URI as the log may show it: the query parameters that authenticate
/// a presigned URL are hidden, since they grant access until it expires.
struct LoggedUri<'a>(&'a http::Uri);

impl std::fmt::Display for LoggedUri<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const SECRET: &[&str] =
            &["x-amz-signature", "x-amz-credential", "x-amz-security-token", "signature"];
        f.write_str(self.0.path())?;
        let mut separator = '?';
        for pair in self.0.query().into_iter().flat_map(|q| q.split('&')) {
            let name = pair.split('=').next().unwrap_or_default();
            // A name can be percent-encoded, and the signature check decodes it.
            let decoded = urlencoding::decode(name).unwrap_or_default();
            if SECRET.iter().any(|s| decoded.eq_ignore_ascii_case(s)) {
                write!(f, "{separator}{name}=REDACTED")?;
            } else {
                write!(f, "{separator}{pair}")?;
            }
            separator = '&';
        }
        Ok(())
    }
}

/// The span of tower-http's default, with [`LoggedUri`].
fn request_span<B>(request: &http::Request<B>) -> tracing::Span {
    tracing::debug_span!(
        "request",
        method = %request.method(),
        uri = %LoggedUri(request.uri()),
        version = ?request.version(),
    )
}

#[derive(Clone)]
struct RequestLogger;

impl<B> OnRequest<B> for RequestLogger {
    fn on_request(&mut self, request: &http::Request<B>, _span: &tracing::Span) {
        tracing::debug!(
            method = %request.method(),
            uri = %LoggedUri(request.uri()),
            "request",
        );
    }
}

/// Logs a response body that failed while streaming. A 5xx status is not
/// logged here: `failure_log_middleware` logs it with its method, path and the
/// level its [`arca_core::FailureClass`] deserves (tower-http's default logged
/// every 5xx at ERROR, deliberate refusals included, without the path).
#[derive(Clone)]
struct BodyFailureLogger;

impl OnFailure<ServerErrorsFailureClass> for BodyFailureLogger {
    fn on_failure(
        &mut self,
        failure: ServerErrorsFailureClass,
        latency: Duration,
        _span: &tracing::Span,
    ) {
        if let ServerErrorsFailureClass::Error(error) = failure {
            tracing::error!(error, latency_ms = latency.as_millis(), "response body failed");
        }
    }
}

#[derive(Clone)]
struct ResponseLogger;

impl<B> OnResponse<B> for ResponseLogger {
    fn on_response(
        self,
        response: &http::Response<B>,
        latency: Duration,
        _span: &tracing::Span,
    ) {
        tracing::debug!(
            status = response.status().as_u16(),
            latency_ms = latency.as_millis(),
            "response",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_logged_uri_hides_what_authenticates_a_presigned_url() {
        let uri: http::Uri = "/b/k?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=canary1\
            &x-amz-signature=canary2&X%2DAmz-Security-Token=canary3&prefix=a/b&acl"
            .parse()
            .unwrap();
        assert_eq!(
            LoggedUri(&uri).to_string(),
            "/b/k?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=REDACTED\
             &x-amz-signature=REDACTED&X%2DAmz-Security-Token=REDACTED&prefix=a/b&acl"
        );
        assert_eq!(LoggedUri(&"/b/k".parse().unwrap()).to_string(), "/b/k");
    }
}

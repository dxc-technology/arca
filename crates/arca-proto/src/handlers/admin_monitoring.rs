//! Admin API handlers for audit log and metrics history.
//!
//! Both stores are strictly node-local, so the list endpoints accept the
//! `?node=` selector (per-node admin views, decision H9) and route through
//! [`admin_proxy::dispatch`]: local data, one eligible peer (server-side
//! proxy), or the timestamp-merged all-nodes view.

use axum::extract::{Query, State};
use axum::response::IntoResponse;
use axum::Json;
use http::StatusCode;
use serde::{Deserialize, Serialize};

use arca_core::store::audit::AuditFilter;

use crate::handlers::admin::AdminError;
use crate::handlers::admin_proxy::{self, AUDIT_FAMILY, METRICS_HISTORY_FAMILY};
use crate::state::AppState;

/// Query parameters for GET /admin/audit. Also the JSON body of the proxied
/// `POST /cluster/v1/admin/audit` — `node` is `skip_serializing` so a
/// forwarded query can never re-proxy.
#[derive(Debug, Serialize, Deserialize)]
pub struct AuditQueryParams {
    pub bucket: Option<String>,
    pub operation: Option<String>,
    pub user_id: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub offset: Option<u32>,
    pub limit: Option<u32>,
    /// `?node=` selector (decision H9): absent/self = local, a peer's id =
    /// proxy, `all` = merged view.
    #[serde(skip_serializing, default)]
    pub node: Option<String>,
}

/// This node's own audit page — the family's single source of truth, shared by
/// the admin handler (Local branch) and the `/cluster/v1/admin/audit` receive
/// handler serving proxied queries from peers.
pub(crate) async fn audit_page(
    state: &AppState,
    params: &AuditQueryParams,
) -> Result<serde_json::Value, AdminError> {
    let audit_store = state
        .audit_store
        .as_ref()
        .ok_or_else(|| AdminError::bad_request("Audit logging is not enabled"))?;

    let filter = AuditFilter {
        bucket: params.bucket.clone(),
        operation: params.operation.clone(),
        user_id: params.user_id.clone(),
        from: params
            .from
            .as_deref()
            .and_then(|s| s.parse().ok()),
        to: params
            .to
            .as_deref()
            .and_then(|s| s.parse().ok()),
        offset: params.offset.unwrap_or(0),
        limit: params.limit.unwrap_or(100).min(1000),
    };

    let entries = audit_store
        .list_audit_entries(&filter)
        .await
        .map_err(AdminError::from_store)?;

    let total = audit_store
        .count_audit_entries(&filter)
        .await
        .map_err(AdminError::from_store)?;

    let mut page = serde_json::json!({
        "entries": entries,
        "total": total,
        "offset": filter.offset,
        "limit": filter.limit,
    });
    if let Some(template) = &state.trace_url_template {
        page["trace_url_template"] = template.as_str().into();
    }
    Ok(page)
}

/// GET /admin/audit — list audit log entries with optional filters.
pub async fn list_audit(
    State(state): State<AppState>,
    Query(params): Query<AuditQueryParams>,
) -> Result<impl IntoResponse, AdminError> {
    let limit = params.limit.unwrap_or(100).min(1000) as usize;
    let page = admin_proxy::dispatch(
        &state,
        &AUDIT_FAMILY,
        params.node.as_deref(),
        &params,
        limit,
        || audit_page(&state, &params),
    )
    .await?;
    Ok(Json(page))
}

/// GET /admin/audit/stats — audit summary counts.
pub async fn audit_stats(
    State(state): State<AppState>,
) -> Result<impl IntoResponse, AdminError> {
    let audit_store = state
        .audit_store
        .as_ref()
        .ok_or_else(|| AdminError::bad_request("Audit logging is not enabled"))?;

    // Total count
    let total = audit_store
        .count_audit_entries(&AuditFilter::default())
        .await
        .map_err(AdminError::from_store)?;

    Ok(Json(serde_json::json!({
        "total_entries": total,
    })))
}

/// Request body for DELETE /admin/audit.
#[derive(Debug, Deserialize)]
pub struct ClearAuditRequest {
    pub confirm: String,
}

/// DELETE /admin/audit — clear all audit log entries.
/// Requires confirmation: body must contain `{"confirm": "CLEAR AUDIT LOG"}`.
pub async fn clear_audit(
    State(state): State<AppState>,
    Json(body): Json<ClearAuditRequest>,
) -> Result<impl IntoResponse, AdminError> {
    if body.confirm != "CLEAR AUDIT LOG" {
        return Err(AdminError::bad_request(
            "Confirmation required: send {\"confirm\": \"CLEAR AUDIT LOG\"}",
        ));
    }

    let audit_store = state
        .audit_store
        .as_ref()
        .ok_or_else(|| AdminError::bad_request("Audit logging is not enabled"))?;

    // Delete all entries by purging with a far-future cutoff
    let cutoff = chrono::Utc::now() + chrono::Duration::days(36500);
    let deleted = audit_store
        .purge_audit_entries(cutoff)
        .await
        .map_err(AdminError::from_store)?;

    Ok((
        StatusCode::OK,
        Json(serde_json::json!({ "deleted": deleted })),
    ))
}

/// Query parameters for GET /admin/metrics/history. Also the JSON body of the
/// proxied `POST /cluster/v1/admin/metrics-history` (`node` never forwarded).
#[derive(Debug, Serialize, Deserialize)]
pub struct MetricsHistoryParams {
    pub from: Option<String>,
    pub to: Option<String>,
    pub limit: Option<u32>,
    /// `?node=` selector (decision H9): absent/self = local, a peer's id =
    /// proxy, `all` = merged view.
    #[serde(skip_serializing, default)]
    pub node: Option<String>,
}

/// This node's own metrics-history page — shared by the admin handler and the
/// `/cluster/v1/admin/metrics-history` receive handler.
pub(crate) async fn metrics_history_page(
    state: &AppState,
    params: &MetricsHistoryParams,
) -> Result<serde_json::Value, AdminError> {
    let metrics_store = state
        .metrics_store
        .as_ref()
        .ok_or_else(|| AdminError::bad_request("Metrics collection is not enabled"))?;

    let from = params.from.as_deref().and_then(|s| s.parse().ok());
    let to = params.to.as_deref().and_then(|s| s.parse().ok());
    let limit = params.limit.unwrap_or(500).min(5000);

    let snapshots = metrics_store
        .list_metrics_snapshots(from, to, limit)
        .await
        .map_err(AdminError::from_store)?;

    Ok(serde_json::json!({
        "snapshots": snapshots,
        "count": snapshots.len(),
    }))
}

/// GET /admin/metrics/history — historical metrics snapshots.
pub async fn metrics_history(
    State(state): State<AppState>,
    Query(params): Query<MetricsHistoryParams>,
) -> Result<impl IntoResponse, AdminError> {
    let limit = params.limit.unwrap_or(500).min(5000) as usize;
    let page = admin_proxy::dispatch(
        &state,
        &METRICS_HISTORY_FAMILY,
        params.node.as_deref(),
        &params,
        limit,
        || metrics_history_page(&state, &params),
    )
    .await?;
    Ok(Json(page))
}

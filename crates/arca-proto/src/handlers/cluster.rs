//! Cluster (HA) HTTP endpoints (Phase 29).
//!
//! - `GET /cluster/v1/health` — public liveness + identity (minimal: no
//!   fingerprint or disk stats).
//! - `GET /cluster/v1/ping` — authenticated identity/health + challenge MAC
//!   (decision H12).
//! - `PUT /cluster/v1/blob/{id}` — receive a blob's raw bytes + sidecar verbatim.
//! - `GET /cluster/v1/blob/{id}` — serve a blob's raw bytes + sidecar (repair).
//! - `POST /cluster/v1/object` — receive an object row verbatim (LWW upsert).
//! - `POST /cluster/v1/object/delete` — receive a version hard-delete.
//!
//! All but `health` sit behind the `cluster_auth` middleware (shared cluster
//! credential + loop prevention). They transfer already-encoded artifacts
//! (compressed/encrypted bytes, canonical rows) byte-for-byte, so blobs and
//! versions keep identical identities on every node.

use axum::body::{Body, Bytes};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;

use arca_core::cluster::{
    ping_nonce_mac, ClusterBucketEmpty, ClusterBucketEmptyRequest, ClusterManifest, ClusterManifestRequest, ClusterObjectAck,
    ClusterPingResponse, ClusterVersionDelete, ControlOp, ManifestEntry,
    CLUSTER_PING_NONCE_HEADER, CLUSTER_SIDECAR_HEADER,
};
use arca_core::store::SidecarMeta;
use arca_core::types::{BlobId, ObjectRecord};
use arca_core::FailureClass;

use crate::log_filter::LOG_LEVEL_KEY;
use crate::state::AppState;

#[derive(Serialize)]
struct ClusterHealthResponse {
    status: &'static str,
    node_id: String,
}

/// `GET /cluster/v1/health` — public liveness + identity for peers.
///
/// Returns ONLY `{status, node_id}`: the config fingerprint would hand an
/// attacker an offline brute-force oracle for the cluster secret, and disk
/// stats are nobody's business unauthenticated — that detail now lives on the
/// authenticated [`ping`]. `node_id` stays public so a peer's membership
/// manager can identify a node (and recognise itself) before it can
/// authenticate it. Responds 404 when this node is not part of a cluster, so a
/// misconfigured probe gets a clear signal.
pub async fn health(State(state): State<AppState>) -> Response {
    match &state.cluster {
        Some(cluster) => Json(ClusterHealthResponse {
            status: "ok",
            node_id: cluster.node_id().to_string(),
        })
        .into_response(),
        None => (StatusCode::NOT_FOUND, "node is not part of a cluster").into_response(),
    }
}

/// `GET /cluster/v1/ping` — authenticated peer liveness + challenge-response
/// (decision H12).
///
/// Sits behind `cluster_auth`, so only a holder of the cluster secret can read
/// the detail that used to be public (fingerprint, disk stats). The prober
/// sends a fresh nonce in [`CLUSTER_PING_NONCE_HEADER`] (signed); the
/// response's `nonce_mac = HMAC(secret, nonce)` proves to the prober that THIS
/// node holds the secret — answering 200 alone proves nothing (a rogue controls
/// its own server), and a recorded MAC is useless against a fresh nonce.
/// `max_seq` reports the object write cursor for cursor rewind detection.
pub async fn ping(
    State(state): State<AppState>,
    matched: Option<axum::Extension<crate::middleware::cluster_auth::MatchedClusterSecret>>,
    headers: HeaderMap,
) -> Response {
    let cluster = match &state.cluster {
        Some(c) => c,
        None => {
            return (StatusCode::NOT_FOUND, "node is not part of a cluster").into_response()
        }
    };
    // Decision H8: MAC the challenge with the secret that verified THIS request
    // — the prober signed with it and verifies the response against it, so
    // during a rotation a peer probing with the old secret still gets a MAC it
    // can check. Falls back to the current secret (the extension is always set
    // by cluster_auth in practice).
    let mac_secret = matched
        .map(|ext| ext.0 .0.to_string())
        .or_else(|| state.cluster_secret.clone());
    let nonce_mac = match (
        headers
            .get(CLUSTER_PING_NONCE_HEADER)
            .and_then(|v| v.to_str().ok()),
        mac_secret.as_deref(),
    ) {
        (Some(nonce), Some(secret)) if !nonce.is_empty() => Some(ping_nonce_mac(secret, nonce)),
        _ => None,
    };
    let (disk_total, disk_available) =
        crate::handlers::admin::aggregate_disk_stats(&state.data_dirs);
    let max_seq = state.metadata.current_object_seq().await.unwrap_or(0);
    Json(ClusterPingResponse {
        status: "ok".to_string(),
        node_id: cluster.node_id().to_string(),
        config_fingerprint: cluster.config_fingerprint(),
        config_fingerprint_v2: cluster.config_fingerprint_v2(),
        disk_total,
        disk_available,
        max_seq,
        nonce_mac,
    })
    .into_response()
}

/// `PUT /cluster/v1/blob/{blob_id}` — store a blob's raw bytes + sidecar verbatim.
///
/// The body is the raw on-disk bytes (already compressed/encrypted), streamed
/// straight to disk under the same `blob_id`. The sidecar travels in the signed
/// [`CLUSTER_SIDECAR_HEADER`] (base64 JSON). Composite blobs (multipart) carry
/// no physical file: an empty body + a sidecar with `composite` set writes only
/// the sidecar. Idempotent — re-delivery overwrites identical bytes.
pub async fn receive_blob(
    State(state): State<AppState>,
    Path(blob_id): Path<String>,
    request: Request,
) -> Response {
    let raw = match &state.cluster_raw_blob {
        Some(r) => r.clone(),
        None => return not_clustered(),
    };
    let blob_id = match parse_blob_id(&blob_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let headers = request.headers().clone();
    let sidecar = match decode_sidecar(&headers) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if !sidecar.has_valid_blob_refs() {
        return err(StatusCode::BAD_REQUEST, "invalid composite part blob id (not a UUID)");
    }

    // Composite blobs have no file of their own; only the sidecar is stored.
    if sidecar.composite.is_none() {
        let body = request.into_body();
        let stream = crate::handlers::body::body_to_byte_stream(body, &headers, None);
        if let Err(e) = raw.write_raw(&blob_id, stream).await {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("write_raw failed: {e}"),
            );
        }
    }

    if let Err(e) = raw.write_sidecar(&blob_id, &sidecar).await {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("write_sidecar failed: {e}"),
        );
    }
    StatusCode::OK.into_response()
}

/// `GET /cluster/v1/blob/{blob_id}` — serve a blob's raw bytes + sidecar.
///
/// Used by read-repair / anti-entropy on a peer that is missing the blob. The
/// sidecar is returned in the [`CLUSTER_SIDECAR_HEADER`]; the body streams the
/// raw bytes (empty for composite blobs). 404 when the blob is unknown here.
pub async fn get_blob(State(state): State<AppState>, Path(blob_id): Path<String>) -> Response {
    let raw = match &state.cluster_raw_blob {
        Some(r) => r.clone(),
        None => return not_clustered(),
    };
    let blob_id = match parse_blob_id(&blob_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let sidecar = match raw.read_sidecar(&blob_id).await {
        Ok(Some(s)) => s,
        Ok(None) => return err(StatusCode::NOT_FOUND, "blob not found"),
        Err(e) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("read_sidecar failed: {e}"),
            )
        }
    };
    let sidecar_b64 = BASE64.encode(serde_json::to_vec(&sidecar).unwrap_or_default());

    // Composite blobs: no physical bytes to serve — sidecar only.
    if sidecar.composite.is_some() {
        return Response::builder()
            .status(StatusCode::OK)
            .header(CLUSTER_SIDECAR_HEADER, sidecar_b64)
            .header(axum::http::header::CONTENT_LENGTH, 0)
            .body(Body::empty())
            .expect("build composite blob response");
    }

    match raw.read_raw(&blob_id).await {
        Ok(result) => Response::builder()
            .status(StatusCode::OK)
            .header(CLUSTER_SIDECAR_HEADER, sidecar_b64)
            .header(axum::http::header::CONTENT_LENGTH, result.content_length)
            .body(Body::from_stream(result.stream))
            .expect("build blob response"),
        Err(e) => err(
            StatusCode::NOT_FOUND,
            &format!("blob bytes not found: {e}"),
        ),
    }
}

/// `POST /cluster/v1/object` — apply an object row received verbatim.
///
/// The body is a JSON [`ObjectRecord`]; it is applied via
/// [`arca_core::store::MetadataStore::apply_remote_object`] (idempotent upsert,
/// LWW conflict resolution, deterministic `is_latest` recompute).
///
/// Responds with a [`ClusterObjectAck`] (decision H2): this peer
/// self-certifies that the row is applied AND that the referenced blob is
/// durably here (sidecar present — the blob fans out on `write_sidecar` before
/// the origin sends the row, so a missing sidecar means that fan-out failed).
/// The origin counts full ACKs against the write quorum.
pub async fn receive_object(State(state): State<AppState>, body: Bytes) -> Response {
    if state.cluster.is_none() {
        return not_clustered();
    }
    let record: ObjectRecord = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, &format!("invalid object json: {e}")),
    };
    if !record.has_valid_blob_ref() {
        return err(StatusCode::BAD_REQUEST, "invalid blob id (not a UUID)");
    }
    match state.metadata.apply_remote_object(&record).await {
        Ok(()) => {
            let has_blob = if record.blob_id.0.is_empty() {
                // Delete markers / tombstones reference no blob: vacuously held.
                true
            } else {
                match &state.cluster_raw_blob {
                    Some(raw) => matches!(raw.read_sidecar(&record.blob_id).await, Ok(Some(_))),
                    None => false,
                }
            };
            Json(ClusterObjectAck {
                applied: true,
                has_blob,
            })
            .into_response()
        }
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("apply_remote_object failed: {e}"),
        ),
    }
}

/// `POST /cluster/v1/object/delete` — apply a replicated version hard-delete.
///
/// The body is a JSON [`ClusterVersionDelete`]; applied via
/// [`arca_core::store::MetadataStore::apply_remote_version_delete`] (idempotent).
///
/// Responds with a [`ClusterObjectAck`] so the origin can count delete ACKs
/// against the write quorum; a delete references no blob, so `has_blob` is
/// vacuously true (decision H2).
pub async fn receive_version_delete(State(state): State<AppState>, body: Bytes) -> Response {
    if state.cluster.is_none() {
        return not_clustered();
    }
    let req: ClusterVersionDelete = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, &format!("invalid delete json: {e}")),
    };
    match state
        .metadata
        .apply_remote_version_delete(&req.bucket, &req.key, &req.version_id)
        .await
    {
        Ok(()) => Json(ClusterObjectAck {
            applied: true,
            has_blob: true,
        })
        .into_response(),
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("apply_remote_version_delete failed: {e}"),
        ),
    }
}

/// `POST /cluster/v1/op` — apply a replicated control-plane operation.
///
/// Applied through `cluster_inner` (the stores BELOW the cluster decorators)
/// so it is NOT re-fanned-out to peers. Idempotent.
pub async fn receive_op(State(state): State<AppState>, body: Bytes) -> Response {
    // The inner control-plane handles are present together iff clustering is on.
    let inner = match &state.cluster_inner {
        Some(i) => i,
        None => return not_clustered(),
    };
    let (metadata, credentials, users, grants, teams, server_config) = (
        &inner.metadata,
        &inner.credentials,
        &inner.users,
        &inner.grants,
        &inner.teams,
        &inner.server_config,
    );
    let op: ControlOp = match serde_json::from_slice(&body) {
        Ok(o) => o,
        Err(e) => return err(StatusCode::BAD_REQUEST, &format!("invalid control op json: {e}")),
    };

    let result = match op {
        ControlOp::BucketUpsert { info } => metadata.apply_remote_bucket(&info).await,
        ControlOp::BucketDelete { name } => metadata.delete_bucket(&name).await.map(|_| ()),
        ControlOp::BucketConfigSet { bucket, key, value } => {
            metadata.set_bucket_config(&bucket, &key, &value).await
        }
        ControlOp::BucketConfigDelete { bucket, key } => {
            metadata.delete_bucket_config(&bucket, &key).await.map(|_| ())
        }
        ControlOp::BucketTags { bucket, tags } => metadata.put_bucket_tags(&bucket, &tags).await,
        ControlOp::CredentialUpsert { credential } => {
            credentials.apply_remote_credential(&credential).await
        }
        ControlOp::CredentialDelete { access_key_id } => {
            credentials.delete_credential(&access_key_id).await.map(|_| ())
        }
        ControlOp::UserUpsert { user } => users.apply_remote_user(&user).await,
        ControlOp::UserDelete { user_id } => users.delete_user(&user_id).await.map(|_| ()),
        ControlOp::GrantUpsert { grant } => grants.apply_remote_grant(&grant).await,
        ControlOp::GrantDelete { grant_id } => grants.delete_grant(&grant_id).await.map(|_| ()),
        ControlOp::UserGrantAttach { user_id, grant_id } => {
            grants.attach_to_user(&user_id, &grant_id).await
        }
        ControlOp::UserGrantDetach { user_id, grant_id } => {
            grants.detach_from_user(&user_id, &grant_id).await.map(|_| ())
        }
        ControlOp::TeamGrantAttach { team_id, grant_id } => {
            grants.attach_to_team(&team_id, &grant_id).await
        }
        ControlOp::TeamGrantDetach { team_id, grant_id } => {
            grants.detach_from_team(&team_id, &grant_id).await.map(|_| ())
        }
        ControlOp::TeamUpsert { team } => teams.apply_remote_team(&team).await,
        ControlOp::TeamDelete { team_id } => teams.delete_team(&team_id).await.map(|_| ()),
        ControlOp::TeamMemberAdd { team_id, user_id } => {
            teams.add_member(&team_id, &user_id).await
        }
        ControlOp::TeamMemberRemove { team_id, user_id } => {
            teams.remove_member(&team_id, &user_id).await.map(|_| ())
        }
        // Node-local keys (the node identity) must never be applied
        // from a peer — the sender already filters them, but a buggy or older
        // peer must not be able to rewrite THIS node's identity. Dropping the
        // op is the correct outcome, so answer 200 (Ok), not an error.
        ControlOp::ServerConfigSet { key, value } => {
            if arca_core::cluster::is_node_local_server_config_key(&key) {
                tracing::warn!(key = %key, "dropping replicated node-local server_config set");
                Ok(())
            } else {
                let result = server_config.set_server_config(&key, &value).await;
                if key == LOG_LEVEL_KEY {
                    state.log_filter.sync(server_config.as_ref()).await;
                }
                result
            }
        }
        ControlOp::ServerConfigDelete { key } => {
            if arca_core::cluster::is_node_local_server_config_key(&key) {
                tracing::warn!(key = %key, "dropping replicated node-local server_config delete");
                Ok(())
            } else {
                let result = server_config.delete_server_config(&key).await.map(|_| ());
                if key == LOG_LEVEL_KEY {
                    state.log_filter.sync(server_config.as_ref()).await;
                }
                result
            }
        }
        ControlOp::ObjectTags {
            bucket,
            key,
            version_id,
            tags,
            updated_at,
        } => match updated_at {
            Some(at) => {
                metadata
                    .apply_remote_object_tags(&bucket, &key, &version_id, &tags, at)
                    .await
            }
            // From a node that predates the timestamp: the last one to arrive
            // wins. A full replace, so an empty list clears.
            None => metadata.put_object_tags(&bucket, &key, &version_id, &tags).await,
        },
        ControlOp::MultipartCreate { record } => {
            metadata.apply_remote_multipart_upload(&record).await
        }
        ControlOp::PartUpsert { part } => {
            // put_part is an idempotent replace by (upload_id, part_number).
            metadata.put_part(&part).await.map(|_| ())
        }
        ControlOp::MultipartDelete { upload_id } => {
            metadata.delete_multipart_upload(&upload_id).await.map(|_| ())
        }
    };

    match result {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("apply control op failed: {e}"),
        ),
    }
}

/// Upper bound on the manifest page size a peer may request, so an
/// anti-entropy pull can never trigger an unbounded scan.
const MANIFEST_MAX_LIMIT: u32 = 1000;

/// `POST /cluster/v1/manifest` — serve this node's changed-since object manifest.
///
/// Body is a JSON [`ClusterManifestRequest`] (`since`, `limit`). Returns every
/// object row with node-local `seq > since` (ascending), capped at
/// [`MANIFEST_MAX_LIMIT`], plus the `cursor` the requester advances to. The peer
/// anti-entropy worker loops this (advancing `since` to `cursor`) until the
/// batch is short, applying each row via `apply_remote_object`.
pub async fn manifest(State(state): State<AppState>, body: Bytes) -> Response {
    if state.cluster.is_none() {
        return not_clustered();
    }
    let req: ClusterManifestRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return err(
                StatusCode::BAD_REQUEST,
                &format!("invalid manifest request json: {e}"),
            )
        }
    };
    let limit = req.limit.clamp(1, MANIFEST_MAX_LIMIT);
    match state.metadata.list_rows_changed_since(req.since, limit).await {
        Ok(rows) => {
            // Empty batch → echo `since` so the caller's cursor doesn't move.
            let cursor = rows.last().map(|(s, _)| *s).unwrap_or(req.since);
            let entries = rows
                .into_iter()
                .map(|(seq, record)| ManifestEntry { seq, record })
                .collect();
            Json(ClusterManifest { entries, cursor }).into_response()
        }
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("manifest failed: {e}"),
        ),
    }
}

/// `POST /cluster/v1/bucket-empty`: whether THIS node holds no object of the
/// bucket (decision H14). Answered by the store below the cluster decorator,
/// which would ask the peers again.
pub async fn bucket_empty(State(state): State<AppState>, body: Bytes) -> Response {
    let inner = match &state.cluster_inner {
        Some(i) => i,
        None => return not_clustered(),
    };
    let req: ClusterBucketEmptyRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return err(
                StatusCode::BAD_REQUEST,
                &format!("invalid bucket-empty request json: {e}"),
            )
        }
    };
    match inner.metadata.bucket_is_empty(&req.bucket).await {
        Ok(empty) => Json(ClusterBucketEmpty { empty }).into_response(),
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("bucket_is_empty failed: {e}"),
        ),
    }
}

/// `GET /cluster/v1/control-snapshot`: returns this node's full control-plane
/// snapshot (credentials, users, teams, grants, buckets + tombstones) for the
/// peer's reconcile pass to merge last-writer-wins. Read-only; built from the
/// inner stores below the cluster decorators.
pub async fn control_snapshot(State(state): State<AppState>) -> Response {
    let inner = match &state.cluster_inner {
        Some(i) => i,
        None => return not_clustered(),
    };
    match inner.control_snapshot.build_control_snapshot().await {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("control snapshot failed: {e}"),
        ),
    }
}

/// Generic receive side of the admin proxy (per-node admin views, decision H9):
/// parses the forwarded query filter from the body and serves THIS node's page
/// via the same function the local admin handler uses. Behind `cluster_auth` (+
/// the mTLS marker when `[cluster.tls]` is on) like every peer endpoint; errors
/// come back as the admin `{"error","message"}` JSON the proxying side surfaces
/// to the console.
macro_rules! admin_proxy_receiver {
    ($(#[$doc:meta])* $name:ident, $params:ty, $page:path) => {
        $(#[$doc])*
        pub async fn $name(State(state): State<AppState>, body: Bytes) -> Response {
            if state.cluster.is_none() {
                return not_clustered();
            }
            let params: $params = match serde_json::from_slice(&body) {
                Ok(p) => p,
                Err(e) => {
                    return err(
                        StatusCode::BAD_REQUEST,
                        &format!("invalid admin query json: {e}"),
                    )
                }
            };
            match $page(&state, &params).await {
                Ok(page) => Json(page).into_response(),
                Err(e) => e.into_response(),
            }
        }
    };
}

admin_proxy_receiver!(
    /// `POST /cluster/v1/admin/audit` — serve this node's audit page to a peer
    /// proxying a `?node=` console query.
    admin_audit,
    crate::handlers::admin_monitoring::AuditQueryParams,
    crate::handlers::admin_monitoring::audit_page
);

admin_proxy_receiver!(
    /// `POST /cluster/v1/admin/metrics-history` — serve this node's metrics
    /// history to a peer proxying a `?node=` console query.
    admin_metrics_history,
    crate::handlers::admin_monitoring::MetricsHistoryParams,
    crate::handlers::admin_monitoring::metrics_history_page
);

admin_proxy_receiver!(
    /// `POST /cluster/v1/admin/notification-events` — serve this node's
    /// notification event log to a peer proxying a `?node=` console query.
    admin_notification_events,
    crate::handlers::admin_notifications::NotificationEventQueryParams,
    crate::handlers::admin_notifications::notification_events_page
);

admin_proxy_receiver!(
    /// `POST /cluster/v1/admin/replication-journal` — serve this node's
    /// replication journal to a peer proxying a `?node=` console query.
    admin_replication_journal,
    crate::handlers::admin_replication::ListJournalQuery,
    crate::handlers::admin_replication::journal_page
);

/// Blob ids are UUIDs minted by this codebase — refuse anything else
/// before the value reaches the blob layer, where it becomes a file name
/// (defense in depth on top of the storage layer's own path handling).
fn parse_blob_id(raw: &str) -> Result<BlobId, Response> {
    match uuid::Uuid::parse_str(raw) {
        Ok(_) => Ok(BlobId(raw.to_string())),
        Err(_) => Err(err(StatusCode::BAD_REQUEST, "invalid blob id (not a UUID)")),
    }
}

/// Decodes the base64-JSON sidecar from the signed cluster sidecar header.
fn decode_sidecar(headers: &HeaderMap) -> Result<SidecarMeta, Response> {
    let b64 = headers
        .get(CLUSTER_SIDECAR_HEADER)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "missing sidecar header"))?;
    let json = BASE64
        .decode(b64)
        .map_err(|_| err(StatusCode::BAD_REQUEST, "invalid sidecar base64"))?;
    serde_json::from_slice(&json)
        .map_err(|_| err(StatusCode::BAD_REQUEST, "invalid sidecar json"))
}

/// A peer called this node's inter-node API, but this node runs without
/// `[cluster]`: a configuration error on one side, so the access log reports it
/// at WARN ([`FailureClass::Notable`]), not as a server fault.
fn not_clustered() -> Response {
    let mut response = err(StatusCode::SERVICE_UNAVAILABLE, "node is not part of a cluster");
    response.extensions_mut().insert(FailureClass::Notable);
    response
}

/// Builds a JSON error response (cluster endpoints speak JSON, not S3 XML).
fn err(status: StatusCode, message: &str) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

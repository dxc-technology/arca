//! Object operation handlers.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::response::Response;
use http::header;
use http::StatusCode;

use std::collections::HashMap;

use base64::Engine;

use arca_core::s3::etag::etag_matches;
use arca_core::s3::xml_types;
use arca_core::store::{
    BlobEncryptionInfo, ByteRange, DeletePrecondition, SidecarMeta, WritePrecondition,
};
use arca_core::types::{BlobId, ObjectRecord};
use arca_core::{FailureClass, S3Error, S3ErrorCode};

use super::sidecar::{
    align_sidecar_version, part_sidecar, propose_version_id, write_sidecar_or_discard,
};
use super::ssec::{extract_ssec_copy_source_key, extract_ssec_key};

/// S3 system metadata headers that are stored and returned alongside user
/// metadata (`x-amz-meta-*`). These are stored in the metadata HashMap
/// with their lowercase header name as key.
const S3_SYSTEM_METADATA_HEADERS: &[&str] = &[
    "cache-control",
    "content-encoding",
    "content-disposition",
    "content-language",
    "expires",
];

/// Encode a unicode string as Latin-1 (ISO-8859-1) bytes for HTTP headers.
/// Characters above U+00FF are replaced with `?`.
fn string_to_latin1(s: &str) -> Vec<u8> {
    s.chars()
        .map(|c| if (c as u32) <= 0xFF { c as u8 } else { b'?' })
        .collect()
}

/// Whether the request may bypass GOVERNANCE retention on `bucket/key`: it
/// sends `x-amz-bypass-governance-retention: true` AND its caller holds
/// `s3:BypassGovernanceRetention` on the object, as AWS requires. The header
/// alone, with only `s3:DeleteObject` or `s3:PutObject`, is not enough.
fn governance_bypass_allowed(request: &axum::extract::Request, bucket: &str, key: &str) -> bool {
    let requested = request
        .headers()
        .get("x-amz-bypass-governance-retention")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("true"));
    requested
        && crate::authorize::is_authorized(
            request.extensions(),
            arca_core::policy::actions::S3_BYPASS_GOVERNANCE_RETENTION,
            &crate::authorize::object_arn(bucket, key),
        )
}

/// Check if Object Lock allows hard-deletion of an object version.
/// Returns Ok(()) if deletion is allowed, Err(S3Error) if blocked.
fn check_object_lock_allows_delete(
    record: &ObjectRecord,
    bypass_governance: bool,
) -> Result<(), S3Error> {
    let now = chrono::Utc::now();
    let resource = format!("/{}/{}", record.bucket, record.key);

    // Legal hold blocks deletion regardless of retention
    if record.legal_hold_status.as_deref() == Some("ON") {
        return Err(S3Error::with_message(
            S3ErrorCode::AccessDenied,
            "Object is under legal hold and cannot be deleted",
            &resource,
        ));
    }

    // Check retention
    if let (Some(mode), Some(until)) = (&record.retention_mode, &record.retain_until_date) {
        if now < *until {
            match mode.as_str() {
                "COMPLIANCE" => {
                    return Err(S3Error::with_message(
                        S3ErrorCode::AccessDenied,
                        format!(
                            "Object is protected by COMPLIANCE retention until {}",
                            until.to_rfc3339()
                        ),
                        &resource,
                    ));
                }
                "GOVERNANCE" => {
                    if !bypass_governance {
                        return Err(S3Error::with_message(
                            S3ErrorCode::AccessDenied,
                            "Object is protected by GOVERNANCE retention. Use x-amz-bypass-governance-retention: true to delete",
                            &resource,
                        ));
                    }
                }
                _ => {}
            }
        }
    }

    Ok(())
}

/// Check if Object Lock allows hard-deletion in batch operations (DeleteObjects).
/// Batch delete does not support per-key bypass headers, so GOVERNANCE retention
/// blocks deletion in batch mode.
pub(super) fn check_object_lock_allows_delete_batch(
    record: &ObjectRecord,
) -> Result<(), S3Error> {
    let now = chrono::Utc::now();
    let resource = format!("/{}/{}", record.bucket, record.key);

    if record.legal_hold_status.as_deref() == Some("ON") {
        return Err(S3Error::with_message(
            S3ErrorCode::AccessDenied,
            "Object is under legal hold and cannot be deleted",
            &resource,
        ));
    }

    if let (Some(mode), Some(until)) = (&record.retention_mode, &record.retain_until_date) {
        if now < *until {
            return Err(S3Error::with_message(
                S3ErrorCode::AccessDenied,
                format!(
                    "Object is protected by {} retention until {}",
                    mode,
                    until.to_rfc3339()
                ),
                &resource,
            ));
        }
    }

    Ok(())
}

/// Extracts user metadata (`x-amz-meta-*`) and S3 system metadata headers
/// from the request headers. Returns a HashMap of lowercased key → value.
pub(super) fn extract_metadata(headers: &http::HeaderMap) -> HashMap<String, String> {
    let mut metadata = HashMap::new();

    for (name, value) in headers {
        let name_lower = name.as_str().to_lowercase();
        if name_lower.starts_with("x-amz-meta-") {
            metadata.insert(name_lower, crate::header_value_to_string(value));
        }
    }

    for &header_name in S3_SYSTEM_METADATA_HEADERS {
        if let Some(value) = headers.get(header_name).and_then(|v| v.to_str().ok()) {
            let value = if header_name == "content-encoding" {
                // Strip "aws-chunked" — it's a transport encoding, not content encoding.
                value
                    .split(',')
                    .map(|s| s.trim())
                    .filter(|s| !s.eq_ignore_ascii_case("aws-chunked"))
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                value.to_string()
            };
            if !value.is_empty() {
                metadata.insert(header_name.to_string(), value);
            }
        }
    }

    metadata
}

use arca_core::error::ArcaError;

use super::multipart_checksum::ChecksumType;
use super::object_parts::{self, PartSelection};
use crate::middleware::identity::requester_username;
use crate::s3_operation::{ObjectDelete, ObjectGet, ObjectPost, ObjectPut};
use crate::state::AppState;
use crate::xml::error_response::{internal_error_response, s3_error_response};

/// Handles errors from blob put operations, translating the errors of the body
/// stream (`EntityTooLarge`, a bad chunk signature) into the proper S3 error
/// response.
fn handle_put_error(err: ArcaError, resource: &str) -> Response {
    match super::body::stream_error_code(&err.to_string()) {
        Some(code) => s3_error_response(S3Error::new(code, resource)),
        None => internal_error_response(err, resource),
    }
}

/// Whether the query string carries `partNumber` (GET / HEAD of one part).
fn wants_part_number(query: &str) -> bool {
    form_urlencoded::parse(query.as_bytes()).any(|(k, _)| k == "partNumber")
}

/// Reads the part layout of `record` into it. The reads that serve S3 requests
/// leave `parts` out (a multipart object can have 10,000 of them), so a request
/// that needs the layout asks for it here.
async fn load_parts(
    state: &crate::AppState,
    bucket: &str,
    key: &str,
    record: &mut ObjectRecord,
    resource: &str,
) -> Result<(), Response> {
    match state
        .metadata
        .get_object_parts(bucket, key, record.version_id.as_deref())
        .await
    {
        Ok(parts) => {
            record.parts = parts;
            Ok(())
        }
        Err(e) => Err(internal_error_response(e, resource)),
    }
}

/// `?partNumber=N` of GET and HEAD (TD-046): `None` without the parameter.
///
/// N must be an integer from 1 to 10000 (`400 InvalidArgument`), cannot be
/// combined with a `Range` header (`400 InvalidRequest`), and must name a part
/// of the object (`400 InvalidPart`), see [`object_parts::select_part`].
fn part_selection(
    query: &str,
    headers: &http::HeaderMap,
    record: &ObjectRecord,
    resource: &str,
) -> Result<Option<PartSelection>, S3Error> {
    let Some(value) = form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "partNumber")
        .map(|(_, v)| v.into_owned())
    else {
        return Ok(None);
    };
    let number = value
        .parse::<u32>()
        .ok()
        .filter(|n| (1..=object_parts::MAX_PART_NUMBER).contains(n))
        .ok_or_else(|| {
            S3Error::with_message(
                S3ErrorCode::InvalidArgument,
                "Part number must be an integer between 1 and 10000, inclusive",
                resource,
            )
        })?;
    if headers.contains_key(header::RANGE) {
        return Err(S3Error::with_message(
            S3ErrorCode::InvalidRequest,
            "Cannot specify both a range header and a partNumber query parameter",
            resource,
        ));
    }
    object_parts::select_part(record, number)
        .map(Some)
        .map_err(|message| S3Error::with_message(S3ErrorCode::InvalidPart, message, resource))
}

/// Adds `x-amz-checksum-<algorithm>` and `x-amz-checksum-type` for the object,
/// or, for `?partNumber` of a multipart object, for that part (the type is the
/// object's). Nothing when there is no checksum to report.
fn with_checksum_headers(
    mut builder: http::response::Builder,
    record: &ObjectRecord,
    part: Option<&PartSelection>,
) -> http::response::Builder {
    let (Some(algorithm), Some(object_value)) = (&record.checksum_algorithm, &record.checksum_value)
    else {
        return builder;
    };
    let value = match part {
        Some(selected) => match &selected.checksum {
            Some(part_checksum) => part_checksum,
            None => return builder,
        },
        None => object_value,
    };
    builder = builder.header(format!("x-amz-checksum-{}", algorithm.to_lowercase()), value.as_str());
    builder.header("x-amz-checksum-type", ChecksumType::of_value(object_value).as_str())
}

/// The checksum a CopyObject keeps from its source: a FULL_OBJECT or
/// single-part checksum describes the same bytes, a COMPOSITE one (`<b64>-N`)
/// describes the parts the copy no longer has.
fn copied_checksum(source: &ObjectRecord) -> (Option<String>, Option<String>) {
    match (&source.checksum_algorithm, &source.checksum_value) {
        (Some(algorithm), Some(value)) if ChecksumType::of_value(value) == ChecksumType::FullObject => {
            (Some(algorithm.clone()), Some(value.clone()))
        }
        _ => (None, None),
    }
}

/// Decodes a base64-encoded 4-byte nonce prefix stored in `encryption_key_id` for SSE-C objects.
fn decode_ssec_nonce_prefix(encoded: Option<&str>) -> Option<[u8; 4]> {
    let b64 = &base64::engine::general_purpose::STANDARD;
    let bytes = b64.decode(encoded?).ok()?;
    if bytes.len() != 4 {
        return None;
    }
    let mut nonce = [0u8; 4];
    nonce.copy_from_slice(&bytes);
    Some(nonce)
}

/// Builds SSE-C `BlobEncryptionInfo` from a nonce prefix.
fn ssec_encryption_info(nonce_prefix: &[u8; 4]) -> BlobEncryptionInfo {
    let b64 = &base64::engine::general_purpose::STANDARD;
    BlobEncryptionInfo {
        algorithm: "SSE-C".into(),
        encrypted_dek: String::new(),
        dek_nonce: String::new(),
        nonce_prefix: b64.encode(nonce_prefix),
        key_id: String::new(),
    }
}

/// Builds a 412 PreconditionFailed S3 XML error response.
fn precondition_failed_response(resource: &str) -> Response {
    s3_error_response(S3Error::new(S3ErrorCode::PreconditionFailed, resource))
}

/// Checks conditional headers (If-Match, If-None-Match, If-Modified-Since,
/// If-Unmodified-Since) against an object's ETag and Last-Modified.
///
/// Returns `Some(response)` if the condition fails (304 or 412), `None` if ok.
fn check_conditionals(
    headers: &http::HeaderMap,
    etag: &str,
    last_modified: &chrono::DateTime<chrono::Utc>,
    is_get_or_head: bool,
    resource: &str,
) -> Option<Response> {
    let quoted_etag = format!("\"{}\"", etag);

    // If-Match: succeed only if ETag matches one of the listed values.
    if let Some(val) = headers.get("if-match").and_then(|v| v.to_str().ok()) {
        if !etag_matches(val, &quoted_etag) {
            return Some(precondition_failed_response(resource));
        }
    }

    // If-None-Match: succeed only if ETag does NOT match any of the listed values.
    if let Some(val) = headers.get("if-none-match").and_then(|v| v.to_str().ok()) {
        if etag_matches(val, &quoted_etag) {
            if is_get_or_head {
                return Some(
                    Response::builder()
                        .status(StatusCode::NOT_MODIFIED)
                        .header("ETag", &quoted_etag)
                        .body(Body::empty())
                        .expect("build 304 response"),
                );
            } else {
                return Some(precondition_failed_response(resource));
            }
        }
    }

    // If-Modified-Since: for GET/HEAD only — return 304 if not modified.
    if is_get_or_head {
        if let Some(val) = headers
            .get("if-modified-since")
            .and_then(|v| v.to_str().ok())
        {
            if let Ok(since) = httpdate::parse_http_date(val) {
                let since_dt: chrono::DateTime<chrono::Utc> = since.into();
                if *last_modified <= since_dt {
                    return Some(
                        Response::builder()
                            .status(StatusCode::NOT_MODIFIED)
                            .header("ETag", &quoted_etag)
                            .body(Body::empty())
                            .expect("build 304 response"),
                    );
                }
            }
        }
    }

    // If-Unmodified-Since: return 412 if modified after the given date.
    if let Some(val) = headers
        .get("if-unmodified-since")
        .and_then(|v| v.to_str().ok())
    {
        if let Ok(since) = httpdate::parse_http_date(val) {
            let since_dt: chrono::DateTime<chrono::Utc> = since.into();
            if *last_modified > since_dt {
                return Some(precondition_failed_response(resource));
            }
        }
    }

    None
}

/// Checks copy-source conditional headers for CopyObject / UploadPartCopy.
///
/// S3 uses `x-amz-copy-source-if-match`, `x-amz-copy-source-if-none-match`,
/// `x-amz-copy-source-if-modified-since`, `x-amz-copy-source-if-unmodified-since`
/// instead of the standard `If-Match` etc. All failures return 412.
fn check_copy_source_conditionals(
    headers: &http::HeaderMap,
    etag: &str,
    last_modified: &chrono::DateTime<chrono::Utc>,
    resource: &str,
) -> Option<Response> {
    let quoted_etag = format!("\"{}\"", etag);

    if let Some(val) = headers
        .get("x-amz-copy-source-if-match")
        .and_then(|v| v.to_str().ok())
    {
        if !etag_matches(val, &quoted_etag) {
            return Some(precondition_failed_response(resource));
        }
    }

    if let Some(val) = headers
        .get("x-amz-copy-source-if-none-match")
        .and_then(|v| v.to_str().ok())
    {
        if etag_matches(val, &quoted_etag) {
            return Some(precondition_failed_response(resource));
        }
    }

    if let Some(val) = headers
        .get("x-amz-copy-source-if-modified-since")
        .and_then(|v| v.to_str().ok())
    {
        if let Ok(since) = httpdate::parse_http_date(val) {
            let since_dt: chrono::DateTime<chrono::Utc> = since.into();
            if *last_modified <= since_dt {
                return Some(precondition_failed_response(resource));
            }
        }
    }

    if let Some(val) = headers
        .get("x-amz-copy-source-if-unmodified-since")
        .and_then(|v| v.to_str().ok())
    {
        if let Ok(since) = httpdate::parse_http_date(val) {
            let since_dt: chrono::DateTime<chrono::Utc> = since.into();
            if *last_modified > since_dt {
                return Some(precondition_failed_response(resource));
            }
        }
    }

    None
}

/// Builds a `DeletePrecondition` from `DeleteObject`'s conditional headers
/// (`If-Match`, `x-amz-if-match-last-modified-time`, `x-amz-if-match-size`).
fn build_delete_precondition(headers: &http::HeaderMap) -> DeletePrecondition {
    DeletePrecondition {
        if_match: headers
            .get("if-match")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string()),
        if_match_last_modified: headers
            .get("x-amz-if-match-last-modified-time")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| httpdate::parse_http_date(v).ok())
            .map(chrono::DateTime::<chrono::Utc>::from),
        if_match_size: headers
            .get("x-amz-if-match-size")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok()),
        if_match_blob_id: None,
    }
}

/// PUT /{bucket}/{*key} — PutObject, CopyObject, UploadPart, or UploadPartCopy
///
/// Dispatches based on headers and query parameters:
/// - `?partNumber=N&uploadId=X` → UploadPart (or UploadPartCopy if x-amz-copy-source present)
/// - `x-amz-copy-source` header → CopyObject
/// - Otherwise → PutObject
/// Cluster write-space guard. With full replication the smallest node bounds
/// capacity, so a write that would not fit on some node must be refused even if
/// the receiving node has room — otherwise it cannot be durably replicated.
/// Returns `Err(507)` when the cluster's minimum free space (over alive nodes)
/// is below `needed`. No-op on a single node (a local ENOSPC surfaces normally).
/// Gated by `Content-Length`; size-unknown streaming uploads and CopyObject
/// (no body length here) are not pre-checked.
fn check_cluster_space(state: &AppState, needed: u64, resource: &str) -> Result<(), Response> {
    let Some(cluster) = state.cluster.as_ref() else {
        return Ok(());
    };
    let (local_total, local_available) =
        crate::handlers::admin::aggregate_disk_stats(&state.data_dirs);
    let (_min_total, min_available) = cluster.min_disk(local_total, local_available);
    if let Some(avail) = min_available {
        if avail < needed {
            // The cluster state logger reports these refusals at ERROR
            // (rate-limited, with a count): space needs an operator.
            cluster.record_write_refused_no_space(needed, avail);
            return Err(s3_error_response(
                S3Error::with_message(
                    S3ErrorCode::InsufficientStorage,
                    "a node in the cluster lacks the disk space to store this object",
                    resource,
                )
                .with_failure_class(FailureClass::Expected),
            ));
        }
    }
    Ok(())
}

pub async fn put_object(
    State(state): State<AppState>,
    Path((bucket, key)): Path<(String, String)>,
    request: axum::extract::Request,
) -> Response {
    // PutObjectTagging / PutObjectRetention / PutObjectLegalHold, dispatched
    // on the operation the auth middleware authorized.
    let operation = ObjectPut::classify(request.uri().query().unwrap_or(""));
    {
        let query_owned = request.uri().query().unwrap_or("").to_string();
        let resource = format!("/{bucket}/{key}");
        match operation {
            ObjectPut::Tagging { .. } => {
                return put_object_tagging(&state, &bucket, &key, &resource, &query_owned, request)
                    .await;
            }
            ObjectPut::Retention => {
                return put_object_retention(&state, &bucket, &key, &resource, &query_owned, request)
                    .await;
            }
            ObjectPut::LegalHold => {
                return put_object_legal_hold(&state, &bucket, &key, &resource, &query_owned, request)
                    .await;
            }
            // TECHDEBT(TD-007): `PUT ?acl` must not overwrite the object.
            ObjectPut::Unimplemented => {
                return crate::xml::error_response::not_implemented_response(&resource);
            }
            ObjectPut::UploadPart | ObjectPut::PutObject => {}
        }
    }

    // Cluster write-space guard (full replication ⇒ smallest node bounds
    // capacity): refuse a write that would not fit on some node. Applies to
    // PutObject and UploadPart (Content-Length = body size); tagging/retention
    // above are tiny and already returned.
    {
        let needed = request
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        if let Err(resp) = check_cluster_space(&state, needed, &format!("/{bucket}/{key}")) {
            return resp;
        }
    }

    // UploadPart / UploadPartCopy: both partNumber and uploadId present.
    if let (ObjectPut::UploadPart, Some(query)) = (operation, request.uri().query()) {
        let params: Vec<(String, String)> = form_urlencoded::parse(query.as_bytes())
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let part_number = params.iter().find(|(k, _)| k == "partNumber");
        let upload_id = params.iter().find(|(k, _)| k == "uploadId");

        if let (Some((_, pn)), Some((_, uid))) = (part_number, upload_id) {
            let pn: u32 = match pn.parse() {
                Ok(n) => n,
                Err(_) => {
                    let resource = format!("/{bucket}/{key}");
                    return s3_error_response(S3Error::with_message(
                        S3ErrorCode::InvalidArgument,
                        "Invalid partNumber",
                        &resource,
                    ));
                }
            };

            // UploadPartCopy: partNumber + uploadId + x-amz-copy-source.
            if request.headers().contains_key("x-amz-copy-source") {
                return upload_part_copy(state, bucket, key, pn, uid.clone(), request).await;
            }

            return super::multipart::upload_part(state, bucket, key, pn, uid.clone(), request)
                .await;
        }
    }

    // Check for CopyObject (same PUT endpoint, distinguished by header).
    if request.headers().contains_key("x-amz-copy-source") {
        return copy_object(state, bucket, key, request).await;
    }

    let resource = format!("/{bucket}/{key}");
    if let Err(denied) = authorize_write_headers(&request, &bucket, &key, &resource, true, true) {
        return denied;
    }

    // Check bucket exists.
    match state.metadata.head_bucket(&bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::new(
                S3ErrorCode::NoSuchBucket,
                &resource,
            ));
        }
        Err(e) => return internal_error_response(e, &resource),
    }

    // Check conditional headers against existing object (for optimistic concurrency).
    let has_conditionals = request.headers().contains_key("if-match")
        || request.headers().contains_key("if-none-match");
    if has_conditionals {
        let existing = match state.metadata.get_object(&bucket, &key).await {
            Ok(obj) => obj,
            Err(e) => return internal_error_response(e, &resource),
        };
        match existing {
            Some(ref obj) => {
                if let Some(resp) = check_conditionals(
                    request.headers(),
                    &obj.etag,
                    &obj.last_modified,
                    false,
                    &resource,
                ) {
                    return resp;
                }
            }
            None => {
                // If-Match on non-existent object → 404 NoSuchKey.
                if request.headers().contains_key("if-match") {
                    return s3_error_response(S3Error::new(
                        S3ErrorCode::NoSuchKey,
                        &resource,
                    ));
                }
                // If-None-Match: * on non-existent object → proceed (condition met).
            }
        }
    }

    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let metadata = extract_metadata(request.headers());
    // Inline tags (x-amz-tagging), validated before the blob is written and
    // stored in the same transaction as the object row.
    let inline_tags = match request.headers().get("x-amz-tagging").and_then(|v| v.to_str().ok()) {
        Some(th) => match xml_types::parse_tagging_header(th) {
            Ok(tags) => tags,
            Err(e) => return s3_error_response(e),
        },
        None => Vec::new(),
    };

    // Fast-reject if Content-Length exceeds the configured body size limit.
    let max_body = if state.max_body_size > 0 {
        Some(state.max_body_size)
    } else {
        None
    };
    if let Some(limit) = max_body {
        if let Some(cl) = request.headers().get(header::CONTENT_LENGTH) {
            if let Ok(len) = cl.to_str().unwrap_or("").parse::<u64>() {
                if len > limit {
                    return s3_error_response(S3Error::new(
                        S3ErrorCode::EntityTooLarge,
                        &resource,
                    ));
                }
            }
        }
    }

    let owner = requester_username(request.extensions());
    let chunk_verifier = request.extensions().get::<arca_auth::ChunkVerifier>().cloned();
    let headers = request.headers().clone();
    let body = request.into_body();
    let (stream, integrity) =
        match super::body::verified_body_stream(body, &headers, max_body, &resource, chunk_verifier) {
            Ok(r) => r,
            Err(e) => return s3_error_response(e),
        };

    // Check for SSE-C headers.
    let ssec_key = match extract_ssec_key(&headers, &resource) {
        Ok(k) => k,
        Err(e) => return s3_error_response(e),
    };

    // SSE conflict detection: reject SSE-C combined with SSE-S3/SSE-KMS.
    let has_sse_header = headers
        .get("x-amz-server-side-encryption")
        .and_then(|v| v.to_str().ok())
        .is_some();
    if ssec_key.is_some() && has_sse_header {
        return s3_error_response(S3Error::with_message(
            S3ErrorCode::InvalidArgument,
            "Requests specifying Server Side Encryption with Customer provided keys must not specify a server side encryption algorithm",
            &resource,
        ));
    }

    // Write blob: SSE-C uses customer key, otherwise route through encrypting/plain store.
    let blob_id = BlobId::new();
    let (put_result, encryption_info) = if let Some(ref ssec) = ssec_key {
        let ssec_blob = match &state.ssec_blob {
            Some(b) => b,
            None => {
                return s3_error_response(S3Error::with_message(
                    S3ErrorCode::InvalidArgument,
                    "SSE-C is not available",
                    &resource,
                ));
            }
        };
        let (result, nonce_prefix) =
            match ssec_blob.put_with_key(&blob_id, stream, &ssec.key).await {
                Ok(r) => r,
                Err(e) => return handle_put_error(e, &resource),
            };
        (result, Some(ssec_encryption_info(&nonce_prefix)))
    } else {
        let write_blob = state.blob_for_write(&bucket).await;
        let size_hint = headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        let hints = arca_core::store::PutHints {
            content_type: content_type.clone(),
            size_hint,
            bucket: Some(bucket.clone()),
        };
        let result = match write_blob.put_with_hints(&blob_id, stream, hints).await {
            Ok(r) => r,
            Err(e) => return handle_put_error(e, &resource),
        };
        let enc = result.encryption.clone();
        (result, enc)
    };

    // Body integrity: Content-MD5, x-amz-checksum-* and a hex
    // x-amz-content-sha256 are checked against what was stored, before the
    // sidecar and the metadata row make the blob reachable.
    let (checksum_algorithm, checksum_value) = match integrity.verify(&put_result.etag, &resource) {
        Ok(c) => c,
        Err(e) => {
            if let Err(del_err) = state.blob.delete(&blob_id).await {
                tracing::warn!(error = %del_err, "Failed to delete blob after failed integrity check");
            }
            return s3_error_response(e);
        }
    };

    let now = chrono::Utc::now();

    // Write sidecar (for disaster recovery).
    let mut sidecar = SidecarMeta {
        bucket: bucket.clone(),
        key: key.clone(),
        size: put_result.size,
        etag: put_result.etag.clone(),
        content_type: content_type.clone(),
        last_modified: now.to_rfc3339(),
        metadata: metadata.clone(),
        encryption: encryption_info.clone(),
        compression: put_result.compression.clone(),
        version_id: propose_version_id(&state, &bucket).await,
        composite: None,
        owner: Some(owner.clone()),
        multipart_part: false,
    };
    if let Err(resp) =
        write_sidecar_or_discard(state.blob.as_ref(), &blob_id, &sidecar, &resource).await
    {
        return resp;
    }

    // Insert into metadata (returns old record for cleanup).
    // Object Lock: resolve retention from headers or bucket default
    let (lock_mode, lock_until, lock_hold) = resolve_object_lock_headers(
        &headers, &state, &bucket, now,
    )
    .await;

    // Storage class
    let storage_class = headers
        .get("x-amz-storage-class")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("STANDARD")
        .to_string();

    // For SSE-C, store the nonce_prefix in encryption_key_id (no master key ID).
    let record = ObjectRecord {
        bucket,
        key,
        blob_id,
        size: put_result.size,
        etag: put_result.etag.clone(),
        content_type,
        last_modified: now,
        metadata,
        encryption_algorithm: encryption_info.as_ref().map(|e| e.algorithm.clone()),
        encryption_key_id: encryption_info.as_ref().map(|e| {
            if e.algorithm == "SSE-C" {
                e.nonce_prefix.clone()
            } else {
                e.key_id.clone()
            }
        }),
        owner: owner.clone(),
        version_id: sidecar.version_id.clone(),
        is_latest: true,
        is_delete_marker: false,
        is_tombstone: false,
        retention_mode: lock_mode,
        retain_until_date: lock_until,
        legal_hold_status: lock_hold,
        storage_class,
        checksum_algorithm,
        checksum_value,
        parts: None,
        replication_status: None,
        lock_updated_at: None,
        content_updated_at: None,
        tags: None,
    };
    // Authoritative CAS check: evaluated inside the same metadata transaction
    // that installs this record, so a concurrent conflicting write cannot
    // slip past both writers' early checks (the `check_conditionals` early
    // check above, an optimisation only — this is the actual decision point).
    let write_pre = WritePrecondition {
        if_match: headers
            .get("if-match")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string()),
        if_none_match: headers
            .get("if-none-match")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string()),
    };
    let (old, version_id) = match state
        .metadata
        .put_object_tagged_if(&record, &write_pre, &inline_tags)
        .await
    {
        Ok(r) => r,
        Err(ArcaError::S3(e))
            if matches!(
                e.code,
                S3ErrorCode::PreconditionFailed | S3ErrorCode::NoSuchKey
            ) =>
        {
            // The blob was already written; the CAS check refused the
            // commit, so discard it. (The request body was fully read, so
            // CloseOnUnreadBodyLayer keeps the connection open.)
            if let Err(del_err) = state.blob.delete(&record.blob_id).await {
                tracing::warn!(
                    error = %del_err,
                    "Failed to delete blob after refused conditional PutObject"
                );
            }
            return s3_error_response(e);
        }
        // TECHDEBT(TD-057): the fresh blob is kept on a database error, which
        // does not prove that nothing was committed; gc reclaims an orphan.
        Err(e) => return internal_error_response(e, &resource),
    };

    align_sidecar_version(
        state.blob.as_ref(),
        &record.blob_id,
        &mut sidecar,
        version_id.as_deref(),
    )
    .await;

    // Clean up old blob in background (don't block the response).
    if let Some(old_record) = old {
        let blob = state.blob.clone();
        tokio::spawn(async move {
            if let Err(e) = blob.delete(&old_record.blob_id).await {
                tracing::warn!(error = %e, "Failed to delete old blob during overwrite");
            }
        });
    }

    // Emit notification event
    state.emit_event(arca_core::s3::notification::S3Event {
        event_name: "s3:ObjectCreated:Put".to_string(),
        bucket: record.bucket.clone(),
        key: record.key.clone(),
        size: record.size,
        etag: put_result.etag.clone(),
        version_id: version_id.clone(),
        sequencer: uuid::Uuid::new_v4().simple().to_string(),
        user_identity: Some(owner.clone()),
        source_ip: None,
        request_id: None,
        timestamp: chrono::Utc::now(),
    });

    // Phase 28 — Replication. On the REPLICA side (incoming replicated write)
    // this stamps the object REPLICA and does NOT emit journal entries; on the
    // source side it inserts one journal row per matching rule and stamps
    // PENDING. Returns None when replication is not configured.
    let replication_status = crate::replication::emit_and_stamp(
        &state,
        &headers,
        &record.bucket,
        &record.key,
        version_id.as_deref(),
        arca_core::store::replication::ReplicationEventType::Put,
        &inline_tags,
    )
    .await;

    let etag = format!("\"{}\"", put_result.etag);
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("ETag", &etag);
    if let Some(ref vid) = version_id {
        builder = builder.header("x-amz-version-id", vid.as_str());
    }
    if let Some(status) = replication_status {
        builder = builder.header("x-amz-replication-status", status.as_header());
    }
    if let Some(ref ssec) = ssec_key {
        builder = builder
            .header("x-amz-server-side-encryption-customer-algorithm", "AES256")
            .header("x-amz-server-side-encryption-customer-key-md5", &ssec.key_md5);
    } else if record.encryption_algorithm.is_some() {
        builder = builder.header("x-amz-server-side-encryption", "AES256");
    }
    if let (Some(ref algo), Some(ref val)) = (&record.checksum_algorithm, &record.checksum_value) {
        let header_name = format!("x-amz-checksum-{}", algo.to_lowercase());
        builder = builder.header(header_name, val.as_str());
    }
    builder
        .body(Body::empty())
        .expect("build put_object response")
}

/// Refuses a copy whose caller may not read the source object.
///
/// The auth middleware authorized the destination from the request path; the
/// source is named by `x-amz-copy-source`, so it is checked here, before
/// anything reveals whether the source bucket or key exists (AWS requires
/// `s3:GetObject` on the source of CopyObject and UploadPartCopy, and
/// `s3:GetObjectVersion` when the source names a version).
fn authorize_copy_source(
    extensions: &http::Extensions,
    src_bucket: &str,
    src_key: &str,
    src_version_id: Option<&str>,
    resource: &str,
) -> Result<(), Response> {
    use arca_core::policy::actions::{S3_GET_OBJECT, S3_GET_OBJECT_VERSION};
    let action = if src_version_id.is_some() { S3_GET_OBJECT_VERSION } else { S3_GET_OBJECT };
    let source = crate::authorize::object_arn(src_bucket, src_key);
    if crate::authorize::is_authorized(extensions, action, &source) {
        Ok(())
    } else {
        Err(s3_error_response(S3Error::new(S3ErrorCode::AccessDenied, resource)))
    }
}

/// Refuses a write whose headers do more than `s3:PutObject` allows.
///
/// As on AWS, object-lock headers on PutObject need `s3:PutObjectRetention`
/// (mode, retain-until date) or `s3:PutObjectLegalHold`, and tags set with
/// `x-amz-tagging` need `s3:PutObjectTagging`: otherwise a caller who may only
/// write could lock an object in COMPLIANCE mode for years, which nobody can
/// then delete. `lock_headers` is false where Arca ignores them (copies and
/// multipart uploads). Checked before anything is written.
pub(crate) fn authorize_write_headers(
    request: &axum::extract::Request,
    bucket: &str,
    key: &str,
    resource: &str,
    tags_set: bool,
    lock_headers: bool,
) -> Result<(), Response> {
    use arca_core::policy::actions::{
        S3_PUT_OBJECT_LEGAL_HOLD, S3_PUT_OBJECT_RETENTION, S3_PUT_OBJECT_TAGGING,
    };
    let headers = request.headers();
    let mut needed = Vec::new();
    if tags_set && headers.contains_key("x-amz-tagging") {
        needed.push(S3_PUT_OBJECT_TAGGING);
    }
    if lock_headers {
        if headers.contains_key("x-amz-object-lock-mode")
            || headers.contains_key("x-amz-object-lock-retain-until-date")
        {
            needed.push(S3_PUT_OBJECT_RETENTION);
        }
        // The AWS request header, and its response-header name (also read).
        if headers.contains_key("x-amz-object-lock-legal-hold")
            || headers.contains_key("x-amz-object-lock-legal-hold-status")
        {
            needed.push(S3_PUT_OBJECT_LEGAL_HOLD);
        }
    }
    let object = crate::authorize::object_arn(bucket, key);
    if needed
        .iter()
        .all(|action| crate::authorize::is_authorized(request.extensions(), action, &object))
    {
        Ok(())
    } else {
        Err(s3_error_response(S3Error::new(S3ErrorCode::AccessDenied, resource)))
    }
}

/// CopyObject — copies a source object to the destination bucket/key.
///
/// Streams the source blob through `BlobStore::get()` → `BlobStore::put()` to reuse
/// existing code paths and correctly compute the new blob's MD5.
async fn copy_object(
    state: AppState,
    dest_bucket: String,
    dest_key: String,
    request: axum::extract::Request,
) -> Response {
    let resource = format!("/{dest_bucket}/{dest_key}");
    let owner = requester_username(request.extensions());

    // Parse x-amz-copy-source header.
    let copy_source = request
        .headers()
        .get("x-amz-copy-source")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let (src_bucket, src_key, src_version_id) = match parse_copy_source(copy_source) {
        Some(parsed) => parsed,
        None => {
            return s3_error_response(S3Error::with_message(
                S3ErrorCode::InvalidArgument,
                "Invalid x-amz-copy-source header",
                &resource,
            ));
        }
    };
    if let Err(denied) = authorize_copy_source(
        request.extensions(),
        &src_bucket,
        &src_key,
        src_version_id.as_deref(),
        &resource,
    ) {
        return denied;
    }
    // Tags replaced on the copy need `s3:PutObjectTagging` on the destination.
    let replaces_tags = request
        .headers()
        .get("x-amz-tagging-directive")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|d| d.eq_ignore_ascii_case("REPLACE"));
    if let Err(denied) =
        authorize_write_headers(&request, &dest_bucket, &dest_key, &resource, replaces_tags, false)
    {
        return denied;
    }

    // Check destination bucket exists.
    match state.metadata.head_bucket(&dest_bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource));
        }
        Err(e) => return internal_error_response(e, &resource),
    }

    // Check source bucket exists.
    match state.metadata.head_bucket(&src_bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::new(
                S3ErrorCode::NoSuchBucket,
                format!("/{src_bucket}/{src_key}"),
            ));
        }
        Err(e) => return internal_error_response(e, &resource),
    }

    // Get source object record (specific version if requested).
    let src_record = if let Some(ref vid) = src_version_id {
        match state
            .metadata
            .get_object_version(&src_bucket, &src_key, vid)
            .await
        {
            Ok(Some(r)) if r.is_delete_marker => {
                return s3_error_response(S3Error::with_message(
                    S3ErrorCode::InvalidRequest,
                    "The source of a copy request may not specifically refer to a delete marker by version id.",
                    &resource,
                ));
            }
            Ok(Some(r)) => r,
            Ok(None) => {
                return s3_error_response(S3Error::new(
                    S3ErrorCode::NoSuchVersion,
                    format!("/{src_bucket}/{src_key}"),
                ));
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    } else {
        match state.metadata.get_object(&src_bucket, &src_key).await {
            Ok(Some(r)) => r,
            Ok(None) => {
                return s3_error_response(S3Error::new(
                    S3ErrorCode::NoSuchKey,
                    format!("/{src_bucket}/{src_key}"),
                ));
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    };

    // Check copy-source conditional headers against source object.
    // CopyObject uses x-amz-copy-source-if-match etc. instead of If-Match.
    if let Some(resp) = check_copy_source_conditionals(
        request.headers(),
        &src_record.etag,
        &src_record.last_modified,
        &resource,
    ) {
        return resp;
    }

    // Parse x-amz-metadata-directive (default: COPY).
    let metadata_directive = request
        .headers()
        .get("x-amz-metadata-directive")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("COPY");

    // Parse x-amz-tagging-directive (default: COPY).
    let tagging_directive = request
        .headers()
        .get("x-amz-tagging-directive")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("COPY")
        .to_string();
    let tagging_header = request
        .headers()
        .get("x-amz-tagging")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    // S3 requires REPLACE directive when copying an object to itself.
    if src_bucket == dest_bucket
        && src_key == dest_key
        && !metadata_directive.eq_ignore_ascii_case("REPLACE")
    {
        return s3_error_response(S3Error::with_message(
            S3ErrorCode::InvalidRequest,
            "This copy request is illegal because it is trying to copy an object to itself without changing the object's metadata, storage class, website redirect location or encryption attributes.",
            &resource,
        ));
    }

    // The destination's tags, resolved before the copy is written: REPLACE
    // takes the request's x-amz-tagging, COPY (the default) the source
    // version's tags, read now because a copy onto itself replaces them. They
    // are stored in the same transaction as the destination row.
    let dest_tags = if tagging_directive.eq_ignore_ascii_case("REPLACE") {
        match tagging_header.as_deref().map(xml_types::parse_tagging_header) {
            Some(Ok(tags)) => tags,
            Some(Err(e)) => return s3_error_response(e),
            None => Vec::new(),
        }
    } else {
        let src_tag_vid = src_record.version_id.as_deref().unwrap_or("");
        match state.metadata.get_object_tags(&src_bucket, &src_key, src_tag_vid).await {
            Ok(tags) => tags,
            Err(e) => return internal_error_response(e, &resource),
        }
    };

    // Determine content-type and metadata based on directive.
    let (content_type, metadata) = if metadata_directive.eq_ignore_ascii_case("REPLACE") {
        // REPLACE: use headers from the copy request.
        let ct = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let md = extract_metadata(request.headers());
        (ct, md)
    } else {
        // COPY (default): preserve source metadata.
        (src_record.content_type.clone(), src_record.metadata.clone())
    };

    // Extract SSE-C keys for source (copy-source headers) and destination (standard headers).
    let src_ssec = match extract_ssec_copy_source_key(request.headers(), &resource) {
        Ok(k) => k,
        Err(e) => return s3_error_response(e),
    };
    let dest_ssec = match extract_ssec_key(request.headers(), &resource) {
        Ok(k) => k,
        Err(e) => return s3_error_response(e),
    };

    // Validate: source SSE-C key required if source object is SSE-C encrypted.
    let src_is_ssec = src_record.encryption_algorithm.as_deref() == Some("SSE-C");
    if src_is_ssec && src_ssec.is_none() {
        return s3_error_response(S3Error::with_message(
            S3ErrorCode::InvalidRequest,
            "The source object was stored using SSE-C. You must provide the source encryption key.",
            &resource,
        ));
    }

    // Stream source blob through get → put to create a new copy.
    let get_result = if src_is_ssec {
        let ssec = src_ssec.as_ref().unwrap();
        let ssec_blob = match &state.ssec_blob {
            Some(b) => b,
            None => {
                return s3_error_response(S3Error::with_message(
                    S3ErrorCode::InvalidArgument,
                    "SSE-C is not available",
                    &resource,
                ));
            }
        };
        let nonce_prefix =
            match decode_ssec_nonce_prefix(src_record.encryption_key_id.as_deref()) {
                Some(n) => n,
                None => {
                    return internal_error_response(
                        arca_core::error::ArcaError::Internal(
                            "invalid SSE-C nonce prefix on source".into(),
                        ),
                        &resource,
                    );
                }
            };
        match ssec_blob
            .get_with_key(
                &src_record.blob_id,
                None,
                &ssec.key,
                &nonce_prefix,
                src_record.size,
            )
            .await
        {
            Ok(r) => r,
            Err(e) => return internal_error_response(e, &resource),
        }
    } else {
        match state.blob.get(&src_record.blob_id, None).await {
            Ok(r) => r,
            Err(e) => return internal_error_response(e, &resource),
        }
    };

    let new_blob_id = BlobId::new();
    let (put_result, encryption_info) = if let Some(ref ssec) = dest_ssec {
        let ssec_blob = match &state.ssec_blob {
            Some(b) => b,
            None => {
                return s3_error_response(S3Error::with_message(
                    S3ErrorCode::InvalidArgument,
                    "SSE-C is not available",
                    &resource,
                ));
            }
        };
        let (result, nonce_prefix) = match ssec_blob
            .put_with_key(&new_blob_id, get_result.stream, &ssec.key)
            .await
        {
            Ok(r) => r,
            Err(e) => return internal_error_response(e, &resource),
        };
        (result, Some(ssec_encryption_info(&nonce_prefix)))
    } else {
        let write_blob = state.blob_for_write(&dest_bucket).await;
        let hints = arca_core::store::PutHints {
            content_type: content_type.clone(),
            size_hint: Some(get_result.content_length),
            bucket: Some(dest_bucket.clone()),
        };
        let result = match write_blob
            .put_with_hints(&new_blob_id, get_result.stream, hints)
            .await
        {
            Ok(r) => r,
            Err(e) => return internal_error_response(e, &resource),
        };
        let enc = result.encryption.clone();
        (result, enc)
    };

    let now = chrono::Utc::now();

    // Write sidecar.
    let mut sidecar = SidecarMeta {
        bucket: dest_bucket.clone(),
        key: dest_key.clone(),
        size: put_result.size,
        etag: put_result.etag.clone(),
        content_type: content_type.clone(),
        last_modified: now.to_rfc3339(),
        metadata: metadata.clone(),
        encryption: encryption_info.clone(),
        compression: put_result.compression.clone(),
        version_id: propose_version_id(&state, &dest_bucket).await,
        composite: None,
        owner: Some(owner.clone()),
        multipart_part: false,
    };
    if let Err(resp) =
        write_sidecar_or_discard(state.blob.as_ref(), &new_blob_id, &sidecar, &resource).await
    {
        return resp;
    }

    // Insert metadata record.
    let record = ObjectRecord {
        bucket: dest_bucket,
        key: dest_key,
        blob_id: new_blob_id,
        size: put_result.size,
        etag: put_result.etag.clone(),
        content_type,
        last_modified: now,
        metadata,
        encryption_algorithm: encryption_info.as_ref().map(|e| e.algorithm.clone()),
        encryption_key_id: encryption_info.as_ref().map(|e| {
            if e.algorithm == "SSE-C" {
                e.nonce_prefix.clone()
            } else {
                e.key_id.clone()
            }
        }),
        owner: owner.clone(),
        version_id: sidecar.version_id.clone(),
        is_latest: true,
        is_delete_marker: false,
        is_tombstone: false,
        retention_mode: None,
        retain_until_date: None,
        legal_hold_status: None,
        storage_class: src_record.storage_class.clone(),
        checksum_algorithm: copied_checksum(&src_record).0,
        checksum_value: copied_checksum(&src_record).1,
        parts: None,
        replication_status: None,
        lock_updated_at: None,
        content_updated_at: None,
        tags: None,
    };
    let (old, version_id) = match state
        .metadata
        .put_object_tagged_if(&record, &WritePrecondition::default(), &dest_tags)
        .await
    {
        Ok(r) => r,
        // TECHDEBT(TD-057): the fresh blob is kept on a database error, which
        // does not prove that nothing was committed; gc reclaims an orphan.
        Err(e) => return internal_error_response(e, &resource),
    };

    align_sidecar_version(
        state.blob.as_ref(),
        &record.blob_id,
        &mut sidecar,
        version_id.as_deref(),
    )
    .await;

    // Clean up old blob in background (don't block the response).
    if let Some(old_record) = old {
        let blob = state.blob.clone();
        tokio::spawn(async move {
            if let Err(e) = blob.delete(&old_record.blob_id).await {
                tracing::warn!(error = %e, "Failed to delete old blob during copy overwrite");
            }
        });
    }

    // Emit notification event
    state.emit_event(arca_core::s3::notification::S3Event {
        event_name: "s3:ObjectCreated:Copy".to_string(),
        bucket: record.bucket.clone(),
        key: record.key.clone(),
        size: record.size,
        etag: put_result.etag.clone(),
        version_id: version_id.clone(),
        sequencer: uuid::Uuid::new_v4().simple().to_string(),
        user_identity: Some(owner.clone()),
        source_ip: None,
        request_id: None,
        timestamp: chrono::Utc::now(),
    });

    // Phase 28 — Replication. Treat CopyObject as a Put on the destination.
    let replication_status = crate::replication::emit_and_stamp(
        &state,
        request.headers(),
        &record.bucket,
        &record.key,
        version_id.as_deref(),
        arca_core::store::replication::ReplicationEventType::Put,
        &dest_tags,
    )
    .await;

    // CopyObject returns XML body (not just headers like PutObject).
    let xml = xml_types::copy_object_result(&put_result.etag, &now);
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/xml");
    // Add x-amz-copy-source-version-id if source had a version_id.
    if let Some(ref vid) = src_record.version_id {
        builder = builder.header("x-amz-copy-source-version-id", vid.as_str());
    }
    // Add x-amz-version-id for the new destination version.
    if let Some(ref vid) = version_id {
        builder = builder.header("x-amz-version-id", vid.as_str());
    }
    if let Some(status) = replication_status {
        builder = builder.header("x-amz-replication-status", status.as_header());
    }
    if let Some(ref ssec) = dest_ssec {
        builder = builder
            .header("x-amz-server-side-encryption-customer-algorithm", "AES256")
            .header("x-amz-server-side-encryption-customer-key-md5", &ssec.key_md5);
    } else if record.encryption_algorithm.is_some() {
        builder = builder.header("x-amz-server-side-encryption", "AES256");
    }
    builder
        .body(Body::from(xml))
        .expect("build copy_object response")
}

/// PUT /{bucket}/{key}?partNumber=N&uploadId=X with x-amz-copy-source — UploadPartCopy
///
/// Copies data from a source object into a multipart upload part.
async fn upload_part_copy(
    state: AppState,
    bucket: String,
    key: String,
    part_number: u32,
    upload_id: String,
    request: axum::extract::Request,
) -> Response {
    let resource = format!("/{bucket}/{key}");

    // TECHDEBT(TD-010): SSE-C is not yet supported for multipart uploads.
    if request
        .headers()
        .contains_key("x-amz-server-side-encryption-customer-algorithm")
        || request
            .headers()
            .contains_key("x-amz-copy-source-server-side-encryption-customer-algorithm")
    {
        return s3_error_response(S3Error::with_message(
            S3ErrorCode::InvalidArgument,
            "SSE-C is not supported for multipart uploads",
            &resource,
        ));
    }

    // Parse x-amz-copy-source header.
    let copy_source = request
        .headers()
        .get("x-amz-copy-source")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let (src_bucket, src_key, src_version_id) = match parse_copy_source(copy_source) {
        Some(parsed) => parsed,
        None => {
            return s3_error_response(S3Error::with_message(
                S3ErrorCode::InvalidArgument,
                "Invalid x-amz-copy-source header",
                &resource,
            ));
        }
    };
    if let Err(denied) = authorize_copy_source(
        request.extensions(),
        &src_bucket,
        &src_key,
        src_version_id.as_deref(),
        &resource,
    ) {
        return denied;
    }

    // Parse optional x-amz-copy-source-range header.
    let copy_range = request
        .headers()
        .get("x-amz-copy-source-range")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    // Verify the multipart upload exists and matches bucket/key.
    let upload = match state.metadata.get_multipart_upload(&upload_id).await {
        Ok(Some(u)) => u,
        Ok(None) => {
            return s3_error_response(S3Error::new(S3ErrorCode::NoSuchUpload, &resource));
        }
        Err(e) => return internal_error_response(e, &resource),
    };
    if upload.bucket != bucket || upload.key != key {
        return s3_error_response(S3Error::new(S3ErrorCode::NoSuchUpload, &resource));
    }

    // Get source object (specific version if requested).
    let src_record = if let Some(ref vid) = src_version_id {
        match state
            .metadata
            .get_object_version(&src_bucket, &src_key, vid)
            .await
        {
            Ok(Some(r)) if r.is_delete_marker => {
                return s3_error_response(S3Error::with_message(
                    S3ErrorCode::InvalidRequest,
                    "The source of a copy request may not specifically refer to a delete marker by version id.",
                    &resource,
                ));
            }
            Ok(Some(r)) => r,
            Ok(None) => {
                return s3_error_response(S3Error::new(
                    S3ErrorCode::NoSuchVersion,
                    format!("/{src_bucket}/{src_key}"),
                ));
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    } else {
        match state.metadata.get_object(&src_bucket, &src_key).await {
            Ok(Some(r)) => r,
            Ok(None) => {
                return s3_error_response(S3Error::new(
                    S3ErrorCode::NoSuchKey,
                    format!("/{src_bucket}/{src_key}"),
                ));
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    };

    // Copy-source conditional headers, evaluated against the source exactly as
    // CopyObject does, before any source byte is read.
    if let Some(resp) = check_copy_source_conditionals(
        request.headers(),
        &src_record.etag,
        &src_record.last_modified,
        &resource,
    ) {
        return resp;
    }

    // Parse the copy-source-range if provided.
    let byte_range = match copy_range {
        Some(ref range_str) => {
            match parse_copy_source_range(range_str, src_record.size) {
                Ok(r) => Some(r),
                Err(CopyRangeError::InvalidFormat(msg)) => {
                    return s3_error_response(S3Error::with_message(
                        S3ErrorCode::InvalidArgument,
                        msg,
                        &resource,
                    ));
                }
                Err(CopyRangeError::OutOfRange(msg)) => {
                    return s3_error_response(S3Error::with_message(
                        S3ErrorCode::InvalidRange,
                        msg,
                        &resource,
                    ));
                }
            }
        }
        None => None,
    };

    // Stream source blob (optionally ranged) through get → put.
    let get_result = match state.blob.get(&src_record.blob_id, byte_range).await {
        Ok(r) => r,
        Err(e) => return internal_error_response(e, &resource),
    };

    let blob_id = BlobId::new();
    let write_blob = state.blob_for_write(&bucket).await;
    let put_result = match write_blob.put(&blob_id, get_result.stream).await {
        Ok(r) => r,
        Err(e) => return internal_error_response(e, &resource),
    };

    // Write sidecar for the part blob, exactly like UploadPart: it makes the
    // blob durable, lets EncryptingBlobStore.get() decrypt an encrypted part
    // and lets FsBlobStore::concat assemble plain parts as a composite.
    let sidecar = part_sidecar(&bucket, &key, &upload_id, part_number, &put_result);
    if let Err(resp) =
        write_sidecar_or_discard(state.blob.as_ref(), &blob_id, &sidecar, &resource).await
    {
        return resp;
    }

    // Insert part record (returns old for cleanup).
    let part = arca_core::types::PartRecord {
        upload_id: upload_id.clone(),
        part_number,
        blob_id,
        size: put_result.size,
        etag: put_result.etag.clone(),
        checksum_value: None,
        last_modified: Some(chrono::Utc::now()),
    };
    let old_part = match state.metadata.put_part(&part).await {
        Ok(old) => old,
        // TECHDEBT(TD-057): the fresh blob is kept on a database error, which
        // does not prove that nothing was committed; gc reclaims an orphan.
        Err(e) => return internal_error_response(e, &resource),
    };

    // Clean up old part blob if re-uploading same part number.
    if let Some(old) = old_part {
        if let Err(e) = state.blob.delete(&old.blob_id).await {
            tracing::warn!(error = %e, "Failed to delete old part blob");
        }
    }

    let etag = format!("\"{}\"", put_result.etag);
    let now = chrono::Utc::now();

    // UploadPartCopy returns XML with ETag and LastModified.
    let xml = xml_types::copy_object_result(&put_result.etag, &now);
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/xml")
        .header("ETag", &etag)
        .body(Body::from(xml))
        .expect("build upload_part_copy response")
}

/// Parses `x-amz-copy-source-range` header (format: `bytes=START-END`).
enum CopyRangeError {
    /// Malformed format (400 InvalidArgument).
    InvalidFormat(&'static str),
    /// Valid format but out of bounds (416 InvalidRange).
    OutOfRange(&'static str),
}

fn parse_copy_source_range(value: &str, file_size: u64) -> Result<ByteRange, CopyRangeError> {
    let range_str = value
        .strip_prefix("bytes=")
        .ok_or(CopyRangeError::InvalidFormat("Invalid range format"))?;
    let parts: Vec<&str> = range_str.splitn(2, '-').collect();
    if parts.len() != 2 || parts[1].is_empty() {
        return Err(CopyRangeError::InvalidFormat("Invalid range format"));
    }
    // Reject multi-range (e.g. "0-2,3-5").
    if parts[1].contains(',') {
        return Err(CopyRangeError::InvalidFormat("Invalid range format"));
    }
    let start: u64 = parts[0]
        .parse()
        .map_err(|_| CopyRangeError::InvalidFormat("Invalid range start"))?;
    let end: u64 = parts[1]
        .parse()
        .map_err(|_| CopyRangeError::InvalidFormat("Invalid range end"))?;
    // For copy-source ranges, both start and end must be within the source.
    if start > end || end >= file_size {
        return Err(CopyRangeError::OutOfRange(
            "The requested range is not satisfiable",
        ));
    }
    Ok(ByteRange {
        start,
        end: Some(end),
    })
}

/// Parses the `x-amz-copy-source` header value into (bucket, key, optional version_id).
///
/// The header value may be URL-encoded and may contain a `?versionId=` suffix.
/// Format: `/bucket/key` or `bucket/key` (leading slash optional).
fn parse_copy_source(value: &str) -> Option<(String, String, Option<String>)> {
    // Extract optional ?versionId= suffix BEFORE URL-decoding, since a literal
    // '?' in the key would be encoded as %3F in the URL.
    let (path, version_id) = if let Some(qmark) = value.find('?') {
        let query = &value[qmark + 1..];
        let vid = form_urlencoded::parse(query.as_bytes())
            .find(|(k, _)| k == "versionId")
            .map(|(_, v)| v.into_owned());
        (&value[..qmark], vid)
    } else {
        (value, None)
    };

    let decoded = urlencoding::decode(path).ok()?;
    let decoded = decoded.as_ref();

    // Strip optional leading slash.
    let path = decoded.strip_prefix('/').unwrap_or(decoded);

    // Split into bucket/key.
    let slash_pos = path.find('/')?;
    let bucket = &path[..slash_pos];
    let key = &path[slash_pos + 1..];

    if bucket.is_empty() || key.is_empty() {
        return None;
    }

    Some((bucket.to_string(), key.to_string(), version_id))
}

/// GET /{bucket}/{*key} — GetObject or GetObjectTagging
pub async fn get_object(
    State(state): State<AppState>,
    Path((bucket, key)): Path<(String, String)>,
    request: axum::extract::Request,
) -> Response {
    let resource = format!("/{bucket}/{key}");
    let query_str = request.uri().query().unwrap_or("").to_string();

    // Dispatch on the operation the auth middleware authorized.
    match ObjectGet::classify(&query_str) {
        ObjectGet::Tagging { .. } => {
            return get_object_tagging(&state, &bucket, &key, &resource, &query_str).await;
        }
        ObjectGet::Retention => {
            return get_object_retention(&state, &bucket, &key, &resource, &query_str).await;
        }
        ObjectGet::LegalHold => {
            return get_object_legal_hold(&state, &bucket, &key, &resource, &query_str).await;
        }
        // ListParts: GET /{bucket}/{key}?uploadId=X
        ObjectGet::ListParts => {
            return list_parts_handler(&state, &bucket, &key, &resource, &query_str).await;
        }
        // GetObjectAttributes: GET /{bucket}/{key}?attributes
        ObjectGet::Attributes { .. } => {
            let attrs_header = request
                .headers()
                .get("x-amz-object-attributes")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            return get_object_attributes(&state, &bucket, &key, &resource, &query_str, request.headers(), &attrs_header).await;
        }
        // TECHDEBT(TD-007): `GET ?acl` is not the object's content.
        ObjectGet::Unimplemented => {
            return crate::xml::error_response::not_implemented_response(&resource);
        }
        ObjectGet::GetObject { .. } => {}
    }

    // Parse ?versionId= from query params.
    let version_id = if query_str.is_empty() {
        None
    } else {
        form_urlencoded::parse(query_str.as_bytes())
            .find(|(k, _)| k == "versionId")
            .map(|(_, v)| v.into_owned())
    };

    // Check bucket exists (S3 returns NoSuchBucket, not NoSuchKey).
    match state.metadata.head_bucket(&bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource));
        }
        Err(e) => return internal_error_response(e, &resource),
    }

    // The record with its tag count (x-amz-tagging-count), in one query.
    let (record, tag_count) = if let Some(ref vid) = version_id {
        match state
            .metadata
            .get_object_version_with_tag_count(&bucket, &key, vid)
            .await
        {
            Ok(Some((r, _))) if r.is_delete_marker => {
                // GetObject on a delete marker returns 405 MethodNotAllowed.
                let mut builder = Response::builder()
                    .status(StatusCode::METHOD_NOT_ALLOWED)
                    .header("x-amz-delete-marker", "true")
                    .header("Allow", "DELETE");
                if let Some(ref v) = r.version_id {
                    builder = builder.header("x-amz-version-id", v.as_str());
                }
                return builder.body(Body::empty()).expect("build delete marker 405 response");
            }
            Ok(Some(found)) => found,
            Ok(None) => {
                return s3_error_response(S3Error::new(S3ErrorCode::NoSuchVersion, &resource));
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    } else {
        match state.metadata.get_object_with_tag_count(&bucket, &key).await {
            Ok(Some(found)) => found,
            Ok(None) => {
                // Check if the latest version is a delete marker.
                if let Ok(Some(latest)) = state.metadata.get_latest_object(&bucket, &key).await {
                    if latest.is_delete_marker {
                        let mut resp = s3_error_response(S3Error::new(S3ErrorCode::NoSuchKey, &resource));
                        resp.headers_mut().insert("x-amz-delete-marker", "true".parse().unwrap());
                        if let Some(ref v) = latest.version_id {
                            if let Ok(hv) = v.parse() {
                                resp.headers_mut().insert("x-amz-version-id", hv);
                            }
                        }
                        return resp;
                    }
                }
                return s3_error_response(S3Error::new(S3ErrorCode::NoSuchKey, &resource));
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    };

    // Check conditional headers (If-Match, If-None-Match, etc.).
    if let Some(resp) = check_conditionals(
        request.headers(),
        &record.etag,
        &record.last_modified,
        true,
        &resource,
    ) {
        return resp;
    }

    // Check for SSE-C object.
    let ssec_key = match extract_ssec_key(request.headers(), &resource) {
        Ok(k) => k,
        Err(e) => return s3_error_response(e),
    };
    let is_ssec = record.encryption_algorithm.as_deref() == Some("SSE-C");
    if is_ssec && ssec_key.is_none() {
        return s3_error_response(S3Error::with_message(
            S3ErrorCode::InvalidRequest,
            "The object was stored using SSE-C. You must provide the customer encryption key.",
            &resource,
        ));
    }

    let checksum_requested = request.headers()
        .get("x-amz-checksum-mode")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("ENABLED"));

    // ?partNumber=N selects the bytes of one part (TD-046); it cannot be
    // combined with a Range header, which part_selection refuses.
    let mut record = record;
    if wants_part_number(&query_str) {
        if let Err(resp) = load_parts(&state, &bucket, &key, &mut record, &resource).await {
            return resp;
        }
    }
    let part = match part_selection(&query_str, request.headers(), &record, &resource) {
        Ok(part) => part,
        Err(e) => return s3_error_response(e),
    };

    let range = parse_range_header(request.headers(), record.size);

    let byte_range = match (&part, range) {
        (Some(selected), _) => selected.range,
        (None, RangeParseResult::Range(r)) => Some(r),
        (None, RangeParseResult::None) => None,
        (None, RangeParseResult::Invalid) => {
            return s3_error_response(S3Error::new(S3ErrorCode::InvalidRange, &resource));
        }
    };

    let (status, content_length, content_range) = match byte_range {
        Some(ref r) => {
            let end = r.end.unwrap_or(record.size - 1);
            let len = end - r.start + 1;
            let range_str = format!("bytes {}-{}/{}", r.start, end, record.size);
            (StatusCode::PARTIAL_CONTENT, len, Some(range_str))
        }
        // An empty part of a multipart object: no bytes, still a part.
        None if part.as_ref().is_some_and(|p| p.parts_count.is_some()) => {
            (StatusCode::PARTIAL_CONTENT, 0, None)
        }
        None => (StatusCode::OK, record.size, None),
    };

    let get_result = if is_ssec {
        let ssec = ssec_key.as_ref().unwrap();
        let ssec_blob = match &state.ssec_blob {
            Some(b) => b,
            None => {
                return s3_error_response(S3Error::with_message(
                    S3ErrorCode::InvalidArgument,
                    "SSE-C is not available",
                    &resource,
                ));
            }
        };
        let nonce_prefix = match decode_ssec_nonce_prefix(record.encryption_key_id.as_deref()) {
            Some(n) => n,
            None => {
                return internal_error_response(
                    arca_core::error::ArcaError::Internal("invalid SSE-C nonce prefix".into()),
                    &resource,
                );
            }
        };
        match ssec_blob
            .get_with_key(&record.blob_id, byte_range, &ssec.key, &nonce_prefix, record.size)
            .await
        {
            Ok(r) => r,
            Err(e) => return internal_error_response(e, &resource),
        }
    } else {
        match state.blob.get(&record.blob_id, byte_range).await {
            Ok(r) => r,
            Err(e) => return internal_error_response(e, &resource),
        }
    };

    let etag = format!("\"{}\"", record.etag);
    let last_modified = record.last_modified.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
    let mut content_type = record
        .content_type
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());

    // Parse response override query parameters (response-content-type, etc.).
    let mut override_cache_control = None;
    let mut override_content_disposition = None;
    let mut override_content_encoding = None;
    let mut override_content_language = None;
    let mut override_content_type = None;
    let mut override_expires = None;
    if let Some(query) = request.uri().query() {
        for (k, v) in form_urlencoded::parse(query.as_bytes()) {
            match k.as_ref() {
                "response-cache-control" => override_cache_control = Some(v.into_owned()),
                "response-content-disposition" => {
                    override_content_disposition = Some(v.into_owned())
                }
                "response-content-encoding" => override_content_encoding = Some(v.into_owned()),
                "response-content-language" => override_content_language = Some(v.into_owned()),
                "response-content-type" => override_content_type = Some(v.into_owned()),
                "response-expires" => override_expires = Some(v.into_owned()),
                _ => {}
            }
        }
    }
    if let Some(ct) = override_content_type {
        content_type = ct;
    }

    let mut builder = Response::builder()
        .status(status)
        .header("ETag", &etag)
        .header("Last-Modified", &last_modified)
        .header("Content-Length", content_length)
        .header("Content-Type", &content_type)
        .header("Accept-Ranges", "bytes");

    if let Some(ref vid) = record.version_id {
        builder = builder.header("x-amz-version-id", vid.as_str());
    }
    if let Some(ref rs) = record.replication_status {
        builder = builder.header("x-amz-replication-status", rs.as_str());
    }
    if let Some(range_str) = content_range {
        builder = builder.header("Content-Range", range_str);
    }
    if let Some(v) = override_cache_control {
        builder = builder.header("Cache-Control", v);
    }
    if let Some(v) = override_content_disposition {
        builder = builder.header("Content-Disposition", v);
    }
    if let Some(v) = override_content_encoding {
        builder = builder.header("Content-Encoding", v);
    }
    if let Some(v) = override_content_language {
        builder = builder.header("Content-Language", v);
    }
    if let Some(v) = override_expires {
        builder = builder.header("Expires", v);
    }

    if is_ssec {
        let ssec = ssec_key.as_ref().unwrap();
        builder = builder
            .header("x-amz-server-side-encryption-customer-algorithm", "AES256")
            .header("x-amz-server-side-encryption-customer-key-md5", &ssec.key_md5);
    } else if record.encryption_algorithm.is_some() {
        builder = builder.header("x-amz-server-side-encryption", "AES256");
    }

    // x-amz-tagging-count: number of tags (only if > 0).
    if tag_count > 0 {
        builder = builder.header("x-amz-tagging-count", tag_count.to_string());
    }

    // Object Lock headers
    if let Some(ref mode) = record.retention_mode {
        builder = builder.header("x-amz-object-lock-mode", mode.as_str());
    }
    if let Some(ref until) = record.retain_until_date {
        builder = builder.header("x-amz-object-lock-retain-until-date", until.to_rfc3339());
    }
    if record.legal_hold_status.as_deref() == Some("ON") {
        builder = builder.header("x-amz-object-lock-legal-hold", "ON");
    }

    // Checksum header: only return when client sends x-amz-checksum-mode: ENABLED
    // (skip on range/partial responses: stored checksum is for full object;
    // a `?partNumber` response carries the checksum of that part instead)
    if let Some(parts_count) = part.as_ref().and_then(|p| p.parts_count) {
        builder = builder.header("x-amz-mp-parts-count", parts_count.to_string());
    }
    if checksum_requested {
        let selected_part = part.as_ref().filter(|p| p.parts_count.is_some());
        let whole = status != StatusCode::PARTIAL_CONTENT || selected_part.is_some();
        if whole {
            builder = with_checksum_headers(builder, &record, selected_part);
        }
    }

    // Storage class (only if not STANDARD, per S3 convention)
    if record.storage_class != "STANDARD" {
        builder = builder.header("x-amz-storage-class", record.storage_class.as_str());
    }

    // Return stored metadata as response headers.
    // Values may contain unicode chars; encode as Latin-1 for HTTP headers
    // (clients like boto3 decode header bytes as Latin-1 per HTTP spec).
    for (key, value) in &record.metadata {
        if let Ok(hv) = http::HeaderValue::from_bytes(&string_to_latin1(value)) {
            builder = builder.header(key.as_str(), hv);
        }
    }

    builder
        .body(Body::from_stream(get_result.stream))
        .expect("build get_object response")
}

/// HEAD /{bucket}/{*key} — HeadObject
pub async fn head_object(
    State(state): State<AppState>,
    Path((bucket, key)): Path<(String, String)>,
    request: axum::extract::Request,
) -> Response {
    let resource = format!("/{bucket}/{key}");

    // Parse ?versionId= from query params.
    let version_id = request.uri().query().and_then(|q| {
        form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "versionId")
            .map(|(_, v)| v.into_owned())
    });

    // Check bucket exists.
    match state.metadata.head_bucket(&bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource));
        }
        Err(e) => return internal_error_response(e, &resource),
    }

    // The record with its tag count (x-amz-tagging-count), in one query.
    let (record, tag_count) = if let Some(ref vid) = version_id {
        match state
            .metadata
            .get_object_version_with_tag_count(&bucket, &key, vid)
            .await
        {
            Ok(Some((r, _))) if r.is_delete_marker => {
                // HeadObject on a delete marker returns 404 with marker headers.
                let mut builder = Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .header("x-amz-delete-marker", "true");
                if let Some(ref v) = r.version_id {
                    builder = builder.header("x-amz-version-id", v.as_str());
                }
                return builder.body(Body::empty()).expect("build delete marker 404 response");
            }
            Ok(Some(found)) => found,
            Ok(None) => {
                return s3_error_response(S3Error::new(S3ErrorCode::NoSuchVersion, &resource));
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    } else {
        match state.metadata.get_object_with_tag_count(&bucket, &key).await {
            Ok(Some(found)) => found,
            Ok(None) => {
                // Check if the latest version is a delete marker.
                if let Ok(Some(latest)) = state.metadata.get_latest_object(&bucket, &key).await {
                    if latest.is_delete_marker {
                        let mut resp = s3_error_response(S3Error::new(S3ErrorCode::NoSuchKey, &resource));
                        resp.headers_mut().insert("x-amz-delete-marker", "true".parse().unwrap());
                        if let Some(ref v) = latest.version_id {
                            if let Ok(hv) = v.parse() {
                                resp.headers_mut().insert("x-amz-version-id", hv);
                            }
                        }
                        return resp;
                    }
                }
                return s3_error_response(S3Error::new(S3ErrorCode::NoSuchKey, &resource));
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    };

    // Check conditional headers (If-Match, If-None-Match, etc.).
    if let Some(resp) = check_conditionals(
        request.headers(),
        &record.etag,
        &record.last_modified,
        true,
        &resource,
    ) {
        return resp;
    }

    // Check for SSE-C object.
    let ssec_key = match extract_ssec_key(request.headers(), &resource) {
        Ok(k) => k,
        Err(e) => return s3_error_response(e),
    };
    let is_ssec = record.encryption_algorithm.as_deref() == Some("SSE-C");
    if is_ssec && ssec_key.is_none() {
        return s3_error_response(S3Error::with_message(
            S3ErrorCode::InvalidRequest,
            "The object was stored using SSE-C. You must provide the customer encryption key.",
            &resource,
        ));
    }

    // ?partNumber=N: the size and the position of one part (TD-046).
    let mut record = record;
    if wants_part_number(request.uri().query().unwrap_or("")) {
        if let Err(resp) = load_parts(&state, &bucket, &key, &mut record, &resource).await {
            return resp;
        }
    }
    let part = match part_selection(
        request.uri().query().unwrap_or(""),
        request.headers(),
        &record,
        &resource,
    ) {
        Ok(part) => part,
        Err(e) => return s3_error_response(e),
    };
    let (status, content_length, content_range) = match part.as_ref().and_then(|p| p.range) {
        Some(r) => {
            let end = r.end.unwrap_or(record.size.saturating_sub(1));
            (
                StatusCode::PARTIAL_CONTENT,
                end - r.start + 1,
                Some(format!("bytes {}-{}/{}", r.start, end, record.size)),
            )
        }
        None if part.as_ref().is_some_and(|p| p.parts_count.is_some()) => {
            (StatusCode::PARTIAL_CONTENT, 0, None)
        }
        None => (StatusCode::OK, record.size, None),
    };

    let etag = format!("\"{}\"", record.etag);
    let last_modified = record.last_modified.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
    let content_type = record
        .content_type
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());

    let mut builder = Response::builder()
        .status(status)
        .header("ETag", &etag)
        .header("Last-Modified", &last_modified)
        .header("Content-Length", content_length)
        .header("Content-Type", &content_type)
        .header("Accept-Ranges", "bytes");
    if let Some(range_str) = content_range {
        builder = builder.header("Content-Range", range_str);
    }
    if let Some(parts_count) = part.as_ref().and_then(|p| p.parts_count) {
        builder = builder.header("x-amz-mp-parts-count", parts_count.to_string());
    }

    if let Some(ref vid) = record.version_id {
        builder = builder.header("x-amz-version-id", vid.as_str());
    }
    if let Some(ref rs) = record.replication_status {
        builder = builder.header("x-amz-replication-status", rs.as_str());
    }

    if is_ssec {
        let ssec = ssec_key.as_ref().unwrap();
        builder = builder
            .header("x-amz-server-side-encryption-customer-algorithm", "AES256")
            .header("x-amz-server-side-encryption-customer-key-md5", &ssec.key_md5);
    } else if record.encryption_algorithm.is_some() {
        builder = builder.header("x-amz-server-side-encryption", "AES256");
    }

    // x-amz-tagging-count: number of tags (only if > 0).
    if tag_count > 0 {
        builder = builder.header("x-amz-tagging-count", tag_count.to_string());
    }

    // Object Lock headers
    if let Some(ref mode) = record.retention_mode {
        builder = builder.header("x-amz-object-lock-mode", mode.as_str());
    }
    if let Some(ref until) = record.retain_until_date {
        builder = builder.header("x-amz-object-lock-retain-until-date", until.to_rfc3339());
    }
    if record.legal_hold_status.as_deref() == Some("ON") {
        builder = builder.header("x-amz-object-lock-legal-hold", "ON");
    }

    // Checksum header: only return when client sends x-amz-checksum-mode: ENABLED
    let head_checksum_mode = request.headers()
        .get("x-amz-checksum-mode")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("ENABLED"));
    if head_checksum_mode {
        let selected_part = part.as_ref().filter(|p| p.parts_count.is_some());
        builder = with_checksum_headers(builder, &record, selected_part);
    }

    // Storage class (only if not STANDARD, per S3 convention)
    if record.storage_class != "STANDARD" {
        builder = builder.header("x-amz-storage-class", record.storage_class.as_str());
    }

    // Return stored metadata as response headers.
    // Values may contain unicode chars; encode as Latin-1 for HTTP headers
    // (clients like boto3 decode header bytes as Latin-1 per HTTP spec).
    for (key, value) in &record.metadata {
        if let Ok(hv) = http::HeaderValue::from_bytes(&string_to_latin1(value)) {
            builder = builder.header(key.as_str(), hv);
        }
    }

    builder
        .body(Body::empty())
        .expect("build head_object response")
}

/// DELETE /{bucket}/{*key} — DeleteObject or AbortMultipartUpload
///
/// Dispatches based on query parameters:
/// - `?uploadId=X` → AbortMultipartUpload
/// - Otherwise → DeleteObject
pub async fn delete_object(
    State(state): State<AppState>,
    Path((bucket, key)): Path<(String, String)>,
    request: axum::extract::Request,
) -> Response {
    // Dispatch on the operation the auth middleware authorized.
    let operation = ObjectDelete::classify(request.uri().query().unwrap_or(""));
    if let ObjectDelete::Tagging { .. } = operation {
        let resource = format!("/{bucket}/{key}");
        let query = request.uri().query().unwrap_or("");
        return delete_object_tagging(&state, &bucket, &key, &resource, query).await;
    }

    // AbortMultipartUpload, or DeleteObject with an optional versionId.
    let mut version_id = None;
    if let Some(query) = request.uri().query() {
        let params: Vec<(String, String)> = form_urlencoded::parse(query.as_bytes())
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        if operation == ObjectDelete::AbortMultipartUpload {
            let uid = params
                .iter()
                .find(|(k, _)| k == "uploadId")
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            return super::multipart::abort_multipart_upload(state, bucket, key, uid).await;
        }
        version_id = params
            .iter()
            .find(|(k, _)| k == "versionId")
            .map(|(_, v)| v.clone());
    }

    let resource = format!("/{bucket}/{key}");
    let headers = request.headers().clone();
    let bypass_governance = governance_bypass_allowed(&request, &bucket, &key);

    // Check bucket exists (S3 returns NoSuchBucket, not NoSuchKey).
    match state.metadata.head_bucket(&bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource));
        }
        Err(e) => return internal_error_response(e, &resource),
    }

    // Versioned delete: permanent removal of a specific version.
    if let Some(ref vid) = version_id {
        let delete_pre = build_delete_precondition(&headers);

        // Object Lock enforcement: check if version is locked before hard-deleting.
        // Per S3 semantics (and delete_object_version_if's own rule), both the
        // lock check and the conditional-delete precondition are skipped
        // entirely when the targeted version is itself a delete marker.
        if let Ok(Some(lock_record)) = state.metadata.get_object_version(&bucket, &key, vid).await {
            if !lock_record.is_delete_marker {
                if let Err(e) = check_object_lock_allows_delete(&lock_record, bypass_governance) {
                    return s3_error_response(e);
                }
                if let Err(code) = delete_pre.evaluate(Some(&lock_record)) {
                    return s3_error_response(S3Error::new(code, &resource));
                }
            }
        }

        // Authoritative CAS check happens inside delete_object_version_if,
        // evaluated in the same transaction that performs the delete — the
        // check above is an optimisation only.
        let old = match state
            .metadata
            .delete_object_version_if(&bucket, &key, vid, &delete_pre)
            .await
        {
            Ok(old) => old,
            Err(e) => return internal_error_response(e, &resource),
        };

        let mut builder = Response::builder().status(StatusCode::NO_CONTENT);
        if let Some(ref old_record) = old {
            builder = builder.header("x-amz-version-id", vid.as_str());
            if old_record.is_delete_marker {
                builder = builder.header("x-amz-delete-marker", "true");
            } else {
                // Delete blob only for real objects, not delete markers.
                if let Err(e) = state.blob.delete(&old_record.blob_id).await {
                    tracing::warn!(error = %e, "Failed to delete blob for versioned delete");
                    if let Some(ref m) = state.metrics_registry {
                        m.record_blob_delete_failure();
                    }
                }
            }
        }
        return builder
            .body(Body::empty())
            .expect("build versioned delete_object response");
    }

    // Check conditional headers on delete (If-Match, x-amz-if-match-*).
    let delete_pre = build_delete_precondition(&headers);

    if !delete_pre.is_empty() {
        // Use get_latest_object to include delete markers for conditional checks.
        let existing = match state.metadata.get_latest_object(&bucket, &key).await {
            Ok(obj) => obj,
            Err(e) => return internal_error_response(e, &resource),
        };
        // A missing object is always Ok(()) — DELETE on an absent key is a
        // no-op, never a precondition failure — so this falls through to 204.
        if let Err(code) = delete_pre.evaluate(existing.as_ref()) {
            return s3_error_response(S3Error::new(code, &resource));
        }
    }

    // Authoritative CAS check happens inside delete_object_if, evaluated in
    // the same transaction that performs the delete — the check above is an
    // optimisation only.
    let marker_owner = requester_username(request.extensions());
    let old = match state
        .metadata
        .delete_object_if(&bucket, &key, &delete_pre, &marker_owner)
        .await
    {
        Ok(old) => old,
        Err(e) => return internal_error_response(e, &resource),
    };

    let mut builder = Response::builder().status(StatusCode::NO_CONTENT);

    if let Some(ref old_record) = old {
        // If the returned record is a delete marker (versioned soft-delete),
        // add version headers and don't delete any blob.
        if old_record.is_delete_marker {
            if let Some(ref vid) = old_record.version_id {
                builder = builder.header("x-amz-version-id", vid.as_str());
            }
            builder = builder.header("x-amz-delete-marker", "true");
        } else {
            // Non-versioned delete or versioned with old record returned: delete blob.
            if let Some(ref vid) = old_record.version_id {
                builder = builder.header("x-amz-version-id", vid.as_str());
            }
            if let Err(e) = state.blob.delete(&old_record.blob_id).await {
                tracing::warn!(error = %e, "Failed to delete blob for deleted object");
                if let Some(ref m) = state.metrics_registry {
                    m.record_blob_delete_failure();
                }
            }
        }
    }

    // Emit notification event (for actual deletes and delete markers)
    if old.is_some() {
        let event_name = if old.as_ref().is_some_and(|r| r.is_delete_marker) {
            "s3:ObjectRemoved:DeleteMarkerCreated"
        } else {
            "s3:ObjectRemoved:Delete"
        };
        state.emit_event(arca_core::s3::notification::S3Event {
            event_name: event_name.to_string(),
            bucket: bucket.clone(),
            key: key.clone(),
            size: 0,
            etag: String::new(),
            version_id: old.as_ref().and_then(|r| r.version_id.clone()),
            sequencer: uuid::Uuid::new_v4().simple().to_string(),
            user_identity: Some(marker_owner.clone()),
            source_ip: None,
            request_id: None,
            timestamp: chrono::Utc::now(),
        });
    }

    // Phase 28 — Replication. Only delete-marker creation is replicated (matches
    // AWS default DeleteMarkerReplication behaviour). Hard deletes of specific
    // versions (handled earlier in this function) are never replicated.
    if let Some(ref old_record) = old {
        if old_record.is_delete_marker {
            let _ = crate::replication::emit_and_stamp(
                &state,
                &headers,
                &bucket,
                &key,
                old_record.version_id.as_deref(),
                arca_core::store::replication::ReplicationEventType::DeleteMarker,
                &[],
            )
            .await;
        }
    }

    // S3 returns 204 regardless of whether the object existed.
    builder
        .body(Body::empty())
        .expect("build delete_object response")
}

/// POST /{bucket}/{*key} — CreateMultipartUpload or CompleteMultipartUpload
///
/// Dispatches based on query parameters:
/// - `?uploads` → CreateMultipartUpload
/// - `?uploadId=X` → CompleteMultipartUpload
pub async fn post_object(
    State(state): State<AppState>,
    Path((bucket, key)): Path<(String, String)>,
    request: axum::extract::Request,
) -> Response {
    let query = request.uri().query().unwrap_or("");
    match ObjectPost::classify(query) {
        // ?uploads, or ?uploads= as mc sends it
        ObjectPost::CreateMultipartUpload => {
            super::multipart::create_multipart_upload(state, bucket, key, request).await
        }
        ObjectPost::CompleteMultipartUpload => {
            let uid = form_urlencoded::parse(query.as_bytes())
                .find(|(k, _)| k == "uploadId")
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default();
            super::multipart::complete_multipart_upload(state, bucket, key, uid, request).await
        }
        ObjectPost::Unimplemented => {
            crate::xml::error_response::not_implemented_response(&format!("/{bucket}/{key}"))
        }
    }
}

/// Result of parsing the Range header.
enum RangeParseResult {
    /// Valid range to apply.
    Range(ByteRange),
    /// No Range header present.
    None,
    /// Invalid or unsatisfiable range — should return 416.
    Invalid,
}

/// Parses the `Range` header into a `ByteRange`.
///
/// Supports `bytes=START-END`, `bytes=START-`, and `bytes=-N` (suffix) formats.
fn parse_range_header(headers: &http::HeaderMap, file_size: u64) -> RangeParseResult {
    let range_str = match headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        Some(s) => s,
        None => return RangeParseResult::None,
    };
    let range_str = match range_str.strip_prefix("bytes=") {
        Some(s) => s,
        None => return RangeParseResult::Invalid,
    };

    let parts: Vec<&str> = range_str.splitn(2, '-').collect();
    if parts.len() != 2 {
        return RangeParseResult::Invalid;
    }

    if parts[0].is_empty() {
        // Suffix range: bytes=-N (last N bytes).
        let suffix_len: u64 = match parts[1].parse() {
            Ok(n) if n > 0 => n,
            _ => return RangeParseResult::Invalid,
        };
        if file_size == 0 {
            return RangeParseResult::Invalid;
        }
        let start = file_size.saturating_sub(suffix_len);
        return RangeParseResult::Range(ByteRange { start, end: None });
    }

    let start: u64 = match parts[0].parse() {
        Ok(n) => n,
        Err(_) => return RangeParseResult::Invalid,
    };
    let end: Option<u64> = if parts[1].is_empty() {
        None
    } else {
        match parts[1].parse() {
            Ok(n) => Some(n),
            Err(_) => return RangeParseResult::Invalid,
        }
    };

    // Clamp end to file size.
    let end = end.map(|e| e.min(file_size - 1));

    if start >= file_size {
        return RangeParseResult::Invalid;
    }

    RangeParseResult::Range(ByteRange { start, end })
}

// -- Object Lock helpers --

/// Resolve Object Lock fields for a new object from request headers or bucket default.
async fn resolve_object_lock_headers(
    headers: &http::HeaderMap,
    state: &crate::AppState,
    bucket: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> (Option<String>, Option<chrono::DateTime<chrono::Utc>>, Option<String>) {
    // Check explicit headers first
    let header_mode = headers
        .get("x-amz-object-lock-mode")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let header_until = headers
        .get("x-amz-object-lock-retain-until-date")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            chrono::DateTime::parse_from_rfc3339(s)
                .map(|dt| dt.with_timezone(&chrono::Utc))
                .ok()
        });
    // `x-amz-object-lock-legal-hold` is the AWS request header (what SDKs
    // send); `-status` is its response-header name, accepted as before.
    let header_hold = headers
        .get("x-amz-object-lock-legal-hold")
        .or_else(|| headers.get("x-amz-object-lock-legal-hold-status"))
        .and_then(|v| v.to_str().ok())
        .and_then(|s| if s == "ON" { Some("ON".to_string()) } else { None });

    if header_mode.is_some() || header_until.is_some() {
        return (header_mode, header_until, header_hold);
    }

    // No explicit headers: check bucket default retention
    if let Ok(Some(config_json)) = state.metadata.get_bucket_config(bucket, "object_lock").await {
        if let Ok(config) =
            serde_json::from_str::<arca_core::s3::object_lock::ObjectLockConfiguration>(&config_json)
        {
            if let Some(ref dr) = config.default_retention {
                let until = arca_core::s3::object_lock::compute_retain_until(dr, now);
                return (Some(dr.mode.clone()), Some(until), header_hold);
            }
        }
    }

    (None, None, header_hold)
}

// -- Object tagging helpers --

/// Resolve the version_id for tagging operations: use explicit versionId param, or find the latest.
async fn resolve_version_for_tagging(
    state: &crate::AppState,
    bucket: &str,
    key: &str,
    query: &str,
    resource: &str,
) -> Result<(String, Option<String>), Response> {
    // Check bucket exists
    match state.metadata.head_bucket(bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => return Err(s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, resource))),
        Err(e) => return Err(internal_error_response(e, resource)),
    }

    // Parse versionId from query
    let version_id = form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "versionId")
        .map(|(_, v)| v.into_owned());

    // Verify the object/version exists
    let record = if let Some(ref vid) = version_id {
        match state.metadata.get_object_version(bucket, key, vid).await {
            Ok(Some(r)) => r,
            Ok(None) => return Err(s3_error_response(S3Error::new(S3ErrorCode::NoSuchVersion, resource))),
            Err(e) => return Err(internal_error_response(e, resource)),
        }
    } else {
        match state.metadata.get_object(bucket, key).await {
            Ok(Some(r)) => r,
            Ok(None) => return Err(s3_error_response(S3Error::new(S3ErrorCode::NoSuchKey, resource))),
            Err(e) => return Err(internal_error_response(e, resource)),
        }
    };

    if record.is_delete_marker {
        return Err(s3_error_response(S3Error::new(S3ErrorCode::NoSuchKey, resource)));
    }

    // The version_id for tag storage: use the record's version_id or "" for unversioned
    let tag_vid = record.version_id.clone().unwrap_or_default();
    Ok((tag_vid, record.version_id))
}

async fn get_object_tagging(
    state: &crate::AppState,
    bucket: &str,
    key: &str,
    resource: &str,
    query: &str,
) -> Response {
    let (tag_vid, resp_vid) = match resolve_version_for_tagging(state, bucket, key, query, resource).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    match state.metadata.get_object_tags(bucket, key, &tag_vid).await {
        Ok(tags) => {
            let xml = xml_types::tagging_result(&tags);
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "application/xml");
            if let Some(ref vid) = resp_vid {
                builder = builder.header("x-amz-version-id", vid.as_str());
            }
            builder.body(Body::from(xml)).expect("build get_object_tagging response")
        }
        Err(e) => internal_error_response(e, resource),
    }
}

async fn put_object_tagging(
    state: &crate::AppState,
    bucket: &str,
    key: &str,
    resource: &str,
    query: &str,
    request: axum::extract::Request,
) -> Response {
    let (tag_vid, resp_vid) = match resolve_version_for_tagging(state, bucket, key, query, resource).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let headers = request.headers().clone();
    let body_bytes = match axum::body::to_bytes(request.into_body(), 64 * 1024).await {
        Ok(b) => b,
        Err(_) => return s3_error_response(S3Error::new(S3ErrorCode::InvalidRequest, resource)),
    };
    let xml_str = String::from_utf8_lossy(&body_bytes);
    let tags = match xml_types::parse_tagging_xml(&xml_str) {
        Ok(t) => t,
        Err(e) => return s3_error_response(e),
    };

    match state.metadata.put_object_tags(bucket, key, &tag_vid, &tags).await {
        Ok(()) => {
            // Phase 28 — Replication: replicate tag change.
            let _ = crate::replication::emit_and_stamp(
                state,
                &headers,
                bucket,
                key,
                resp_vid.as_deref(),
                arca_core::store::replication::ReplicationEventType::Tag,
                &tags,
            )
            .await;

            let mut builder = Response::builder().status(StatusCode::OK);
            if let Some(ref vid) = resp_vid {
                builder = builder.header("x-amz-version-id", vid.as_str());
            }
            builder.body(Body::empty()).expect("build put_object_tagging response")
        }
        Err(e) => internal_error_response(e, resource),
    }
}

async fn delete_object_tagging(
    state: &crate::AppState,
    bucket: &str,
    key: &str,
    resource: &str,
    query: &str,
) -> Response {
    let (tag_vid, resp_vid) = match resolve_version_for_tagging(state, bucket, key, query, resource).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    match state.metadata.delete_object_tags(bucket, key, &tag_vid).await {
        Ok(_) => {
            let mut builder = Response::builder().status(StatusCode::NO_CONTENT);
            if let Some(ref vid) = resp_vid {
                builder = builder.header("x-amz-version-id", vid.as_str());
            }
            builder.body(Body::empty()).expect("build delete_object_tagging response")
        }
        Err(e) => internal_error_response(e, resource),
    }
}

// ── Object Lock: Retention handlers ──

async fn put_object_retention(
    state: &crate::AppState,
    bucket: &str,
    key: &str,
    resource: &str,
    query: &str,
    request: axum::extract::Request,
) -> Response {
    // Check bucket exists
    match state.metadata.head_bucket(bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, resource)),
        Err(e) => return internal_error_response(e, resource),
    }

    // Verify Object Lock is enabled on the bucket
    match state.metadata.get_bucket_config(bucket, "object_lock").await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::with_message(
                S3ErrorCode::InvalidRequest,
                "Bucket is missing Object Lock Configuration",
                resource,
            ));
        }
        Err(e) => return internal_error_response(e, resource),
    }

    // Parse versionId from query
    let version_id = form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "versionId")
        .map(|(_, v)| v.into_owned());

    let bypass_governance = governance_bypass_allowed(&request, bucket, key);

    // Parse XML body
    let body_bytes = match axum::body::to_bytes(request.into_body(), 64 * 1024).await {
        Ok(b) => b,
        Err(_) => return s3_error_response(S3Error::new(S3ErrorCode::InvalidRequest, resource)),
    };
    let xml_str = String::from_utf8_lossy(&body_bytes);
    let (new_mode, new_until) = match arca_core::s3::object_lock::parse_retention_xml(&xml_str) {
        Ok(v) => v,
        Err(e) => return s3_error_response(e),
    };

    // Fetch existing object to check current retention
    let existing = if let Some(ref vid) = version_id {
        state.metadata.get_object_version(bucket, key, vid).await
    } else {
        state.metadata.get_object(bucket, key).await
    };
    let record = match existing {
        Ok(Some(r)) => r,
        Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchKey, resource)),
        Err(e) => return internal_error_response(e, resource),
    };

    // Enforce COMPLIANCE rules: can only extend, never shorten or change mode
    if let Some(ref current_mode) = record.retention_mode {
        if let Some(ref current_until) = record.retain_until_date {
            if chrono::Utc::now() < *current_until {
                // Retention is still active
                if current_mode == "COMPLIANCE" {
                    // COMPLIANCE: can only extend the date, cannot change mode
                    if new_mode != "COMPLIANCE" || new_until < *current_until {
                        return s3_error_response(S3Error::with_message(
                            S3ErrorCode::AccessDenied,
                            "COMPLIANCE retention can only be extended, not shortened or changed",
                            resource,
                        ));
                    }
                } else if current_mode == "GOVERNANCE" && !bypass_governance {
                    // GOVERNANCE: need bypass header to modify
                    return s3_error_response(S3Error::with_message(
                        S3ErrorCode::AccessDenied,
                        "Object is under GOVERNANCE retention. Use x-amz-bypass-governance-retention: true to modify",
                        resource,
                    ));
                }
            }
        }
    }

    let retain_str = new_until.to_rfc3339();
    let vid_ref = version_id.as_deref();
    match state
        .metadata
        .set_object_retention(bucket, key, vid_ref, Some(&new_mode), Some(&retain_str))
        .await
    {
        Ok(true) => {
            let mut builder = Response::builder().status(StatusCode::OK);
            if let Some(ref vid) = version_id {
                builder = builder.header("x-amz-version-id", vid.as_str());
            }
            builder.body(Body::empty()).expect("build put_object_retention response")
        }
        Ok(false) => s3_error_response(S3Error::new(S3ErrorCode::NoSuchKey, resource)),
        Err(e) => internal_error_response(e, resource),
    }
}

async fn get_object_retention(
    state: &crate::AppState,
    bucket: &str,
    key: &str,
    resource: &str,
    query: &str,
) -> Response {
    // Check bucket exists
    match state.metadata.head_bucket(bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, resource)),
        Err(e) => return internal_error_response(e, resource),
    }

    let version_id = form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "versionId")
        .map(|(_, v)| v.into_owned());

    let record = if let Some(ref vid) = version_id {
        state.metadata.get_object_version(bucket, key, vid).await
    } else {
        state.metadata.get_object(bucket, key).await
    };
    let record = match record {
        Ok(Some(r)) => r,
        Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchKey, resource)),
        Err(e) => return internal_error_response(e, resource),
    };

    match (&record.retention_mode, &record.retain_until_date) {
        (Some(mode), Some(until)) => {
            let xml = arca_core::s3::object_lock::retention_to_xml(mode, until);
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "application/xml");
            if let Some(ref vid) = version_id {
                builder = builder.header("x-amz-version-id", vid.as_str());
            }
            builder.body(Body::from(xml)).expect("build get_object_retention response")
        }
        _ => s3_error_response(S3Error::with_message(
            S3ErrorCode::NoSuchKey,
            "No retention policy is set on this object",
            resource,
        )),
    }
}

// ── Object Lock: Legal Hold handlers ──

async fn put_object_legal_hold(
    state: &crate::AppState,
    bucket: &str,
    key: &str,
    resource: &str,
    query: &str,
    request: axum::extract::Request,
) -> Response {
    // Check bucket exists
    match state.metadata.head_bucket(bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, resource)),
        Err(e) => return internal_error_response(e, resource),
    }

    // Object Lock must be enabled on the bucket for legal hold
    match state.metadata.get_bucket_config(bucket, "object_lock").await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::with_message(
                S3ErrorCode::InvalidRequest,
                "Bucket does not have Object Lock enabled",
                resource,
            ));
        }
        Err(e) => return internal_error_response(e, resource),
    }

    let version_id = form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "versionId")
        .map(|(_, v)| v.into_owned());

    // Parse XML body
    let body_bytes = match axum::body::to_bytes(request.into_body(), 64 * 1024).await {
        Ok(b) => b,
        Err(_) => return s3_error_response(S3Error::new(S3ErrorCode::InvalidRequest, resource)),
    };
    let xml_str = String::from_utf8_lossy(&body_bytes);
    let status = match arca_core::s3::object_lock::parse_legal_hold_xml(&xml_str) {
        Ok(s) => s,
        Err(e) => return s3_error_response(e),
    };

    let hold_value = if status == "ON" { Some("ON") } else { None };
    let vid_ref = version_id.as_deref();
    match state
        .metadata
        .set_object_legal_hold(bucket, key, vid_ref, hold_value)
        .await
    {
        Ok(true) => {
            let mut builder = Response::builder().status(StatusCode::OK);
            if let Some(ref vid) = version_id {
                builder = builder.header("x-amz-version-id", vid.as_str());
            }
            builder.body(Body::empty()).expect("build put_object_legal_hold response")
        }
        Ok(false) => s3_error_response(S3Error::new(S3ErrorCode::NoSuchKey, resource)),
        Err(e) => internal_error_response(e, resource),
    }
}

async fn get_object_legal_hold(
    state: &crate::AppState,
    bucket: &str,
    key: &str,
    resource: &str,
    query: &str,
) -> Response {
    // Check bucket exists
    match state.metadata.head_bucket(bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, resource)),
        Err(e) => return internal_error_response(e, resource),
    }

    let version_id = form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "versionId")
        .map(|(_, v)| v.into_owned());

    let record = if let Some(ref vid) = version_id {
        state.metadata.get_object_version(bucket, key, vid).await
    } else {
        state.metadata.get_object(bucket, key).await
    };
    let record = match record {
        Ok(Some(r)) => r,
        Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchKey, resource)),
        Err(e) => return internal_error_response(e, resource),
    };

    let status = if record.legal_hold_status.as_deref() == Some("ON") {
        "ON"
    } else {
        "OFF"
    };
    let xml = arca_core::s3::object_lock::legal_hold_to_xml(status);
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/xml");
    if let Some(ref vid) = version_id {
        builder = builder.header("x-amz-version-id", vid.as_str());
    }
    builder.body(Body::from(xml)).expect("build get_object_legal_hold response")
}

// ── ListParts handler ──

async fn list_parts_handler(
    state: &crate::AppState,
    bucket: &str,
    key: &str,
    resource: &str,
    query: &str,
) -> Response {
    // Check bucket exists
    match state.metadata.head_bucket(bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, resource)),
        Err(e) => return internal_error_response(e, resource),
    }

    // Parse query params
    let params: Vec<(String, String)> = form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

    let upload_id = match params.iter().find(|(k, _)| k == "uploadId") {
        Some((_, v)) => v.clone(),
        None => return s3_error_response(S3Error::new(S3ErrorCode::InvalidArgument, resource)),
    };

    let max_parts: u32 = params
        .iter()
        .find(|(k, _)| k == "max-parts")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(1000);

    let part_number_marker: u32 = params
        .iter()
        .find(|(k, _)| k == "part-number-marker")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);

    // Verify upload exists
    let upload = match state.metadata.get_multipart_upload(&upload_id).await {
        Ok(Some(u)) => u,
        Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchUpload, resource)),
        Err(e) => return internal_error_response(e, resource),
    };

    // Get all parts
    let all_parts = match state.metadata.list_parts(&upload_id).await {
        Ok(p) => p,
        Err(e) => return internal_error_response(e, resource),
    };

    // Apply pagination
    let filtered: Vec<&arca_core::types::PartRecord> = all_parts
        .iter()
        .filter(|p| p.part_number > part_number_marker)
        .collect();

    let is_truncated = filtered.len() > max_parts as usize;
    let page: Vec<arca_core::types::PartRecord> = filtered
        .into_iter()
        .take(max_parts as usize)
        .cloned()
        .collect();

    let next_marker = if is_truncated {
        page.last().map(|p| p.part_number)
    } else {
        None
    };

    let xml = xml_types::list_parts_result(
        bucket,
        key,
        &upload_id,
        &upload.initiator,
        "STANDARD",
        part_number_marker,
        next_marker,
        max_parts,
        is_truncated,
        &page,
        upload.checksum_algorithm.as_deref(),
    );

    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/xml")
        .body(Body::from(xml))
        .expect("build list_parts response")
}

// ── GetObjectAttributes handler ──

async fn get_object_attributes(
    state: &crate::AppState,
    bucket: &str,
    key: &str,
    resource: &str,
    query: &str,
    headers: &http::HeaderMap,
    attrs_header: &str,
) -> Response {
    // Check bucket exists
    match state.metadata.head_bucket(bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, resource)),
        Err(e) => return internal_error_response(e, resource),
    }

    // Parse requested attributes from x-amz-object-attributes header
    let requested: Vec<&str> = attrs_header.split(',').map(|s| s.trim()).collect();

    // Parse versionId
    let version_id = form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "versionId")
        .map(|(_, v)| v.into_owned());

    // Fetch object
    let record = if let Some(ref vid) = version_id {
        state.metadata.get_object_version(bucket, key, vid).await
    } else {
        state.metadata.get_object(bucket, key).await
    };
    let record = match record {
        Ok(Some(r)) => r,
        Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchKey, resource)),
        Err(e) => return internal_error_response(e, resource),
    };

    // The part layout is read only when ObjectParts was asked for.
    let mut record = record;
    if requested.contains(&"ObjectParts") {
        if let Err(resp) = load_parts(state, bucket, key, &mut record, resource).await {
            return resp;
        }
    }

    // Build response with only requested attributes
    let etag = if requested.contains(&"ETag") {
        Some(record.etag.as_str())
    } else {
        None
    };

    let checksum = if requested.contains(&"Checksum") {
        match (&record.checksum_algorithm, &record.checksum_value) {
            (Some(algorithm), Some(value)) => Some(xml_types::ResultChecksum {
                algorithm,
                value,
                kind: ChecksumType::of_value(value).as_str(),
            }),
            _ => None,
        }
    } else {
        None
    };

    // ObjectParts: a page of the recorded layout (TD-046). `x-amz-max-parts`
    // and `x-amz-part-number-marker` page it the way ListParts pages.
    let header_u32 = |name: &str, default: u32| -> Result<u32, S3Error> {
        match headers.get(name) {
            None => Ok(default),
            Some(v) => v.to_str().ok().and_then(|s| s.trim().parse::<u32>().ok()).ok_or_else(|| {
                S3Error::with_message(
                    S3ErrorCode::InvalidArgument,
                    format!("Invalid value for {name}"),
                    resource,
                )
            }),
        }
    };
    let max_parts = match header_u32("x-amz-max-parts", object_parts::DEFAULT_MAX_PARTS) {
        Ok(n) => n.clamp(1, object_parts::DEFAULT_MAX_PARTS),
        Err(e) => return s3_error_response(e),
    };
    let part_number_marker = match header_u32("x-amz-part-number-marker", 0) {
        Ok(n) => n,
        Err(e) => return s3_error_response(e),
    };
    let page_parts: Vec<arca_core::types::ObjectPart>;
    let object_parts_page = if requested.contains(&"ObjectParts") {
        match &record.parts {
            Some(parts) => {
                let page = object_parts::parts_page(parts, part_number_marker, max_parts);
                page_parts = page.parts.iter().map(|p| (*p).clone()).collect();
                Some(xml_types::ObjectPartsPage {
                    total_parts: page.total,
                    part_number_marker,
                    next_part_number_marker: page.next_marker,
                    max_parts,
                    is_truncated: page.next_marker.is_some(),
                    checksum_algorithm: record.checksum_algorithm.as_deref(),
                    parts: &page_parts,
                })
            }
            // A multipart object completed before the layout was recorded:
            // only the number of parts is known, from the ETag (`<md5>-<count>`).
            None => record
                .etag
                .rsplit_once('-')
                .and_then(|(_, n)| n.parse::<u32>().ok())
                .map(|total_parts| xml_types::ObjectPartsPage {
                    total_parts,
                    part_number_marker: 0,
                    next_part_number_marker: None,
                    max_parts,
                    is_truncated: false,
                    checksum_algorithm: None,
                    parts: &[],
                }),
        }
    } else {
        None
    };

    let storage_class = if requested.contains(&"StorageClass") {
        Some(record.storage_class.as_str())
    } else {
        None
    };

    let object_size = if requested.contains(&"ObjectSize") {
        Some(record.size)
    } else {
        None
    };

    let xml = xml_types::get_object_attributes_result(&xml_types::ObjectAttributesResponse {
        etag,
        checksum,
        object_parts: object_parts_page,
        storage_class,
        object_size,
    });

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/xml");
    if let Some(ref vid) = version_id {
        builder = builder.header("x-amz-version-id", vid.as_str());
    }
    builder
        .body(Body::from(xml))
        .expect("build get_object_attributes response")
}

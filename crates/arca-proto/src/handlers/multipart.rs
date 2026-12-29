//! Multipart upload handlers.

use axum::body::Body;
use axum::response::Response;
use http::header;
use http::StatusCode;
use md5::{Digest, Md5};

use arca_core::error::ArcaError;
use arca_core::s3::xml_types;
use arca_core::store::{SidecarMeta, WritePrecondition};
use arca_core::types::{BlobId, MultipartUploadRecord, ObjectPart, ObjectRecord, PartRecord};
use arca_core::{S3Error, S3ErrorCode};

use super::object::extract_metadata;
use super::sidecar::{
    align_sidecar_version, part_sidecar, propose_version_id, write_sidecar_or_discard,
};

use super::integrity::ChecksumAlgorithm;
use super::multipart_checksum::{plan_complete, select_for_upload, ChecksumType};
use crate::middleware::identity::requester_username;
use crate::state::AppState;
use crate::xml::error_response::{internal_error_response, s3_error_response};

/// SSE-C header name used to detect SSE-C requests on multipart operations.
const SSEC_ALGO_HEADER: &str = "x-amz-server-side-encryption-customer-algorithm";

/// Minimum part size (5 MB) — all parts except the last must be at least this size.
const MIN_PART_SIZE: u64 = 5_242_880;

/// Maximum part number (S3 allows 1-10000).
const MAX_PART_NUMBER: u32 = 10_000;

/// POST /{bucket}/{key}?uploads — CreateMultipartUpload
pub async fn create_multipart_upload(
    state: AppState,
    bucket: String,
    key: String,
    request: axum::extract::Request,
) -> Response {
    let resource = format!("/{bucket}/{key}");
    // Tags set at creation need `s3:PutObjectTagging`, as on PutObject.
    if let Err(denied) =
        super::object::authorize_write_headers(&request, &bucket, &key, &resource, true, false)
    {
        return denied;
    }

    // TECHDEBT(TD-010): SSE-C is not yet supported for multipart uploads.
    if request.headers().contains_key(SSEC_ALGO_HEADER) {
        return s3_error_response(S3Error::with_message(
            S3ErrorCode::InvalidArgument,
            "SSE-C is not supported for multipart uploads",
            &resource,
        ));
    }

    // Check bucket exists.
    match state.metadata.head_bucket(&bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource));
        }
        Err(e) => return internal_error_response(e, &resource),
    }

    // Content-Type captured from CreateMultipartUpload init request (matches AWS behavior).
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let mut metadata = extract_metadata(request.headers());

    // Capture x-amz-tagging header for application at CompleteMultipartUpload time.
    // Validate early so invalid tags are rejected at init time.
    let tagging_header = request
        .headers()
        .get("x-amz-tagging")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    if let Some(ref th) = tagging_header {
        if let Err(e) = xml_types::parse_tagging_header(th) {
            return s3_error_response(e);
        }
        // Store as internal sentinel key (filtered out at completion).
        metadata.insert("_arca_tagging".to_string(), th.clone());
    }

    // x-amz-checksum-algorithm and x-amz-checksum-type: the algorithm the
    // parts' checksums use and how the object's checksum is made from them
    // (see `multipart_checksum`).
    let checksum = match select_for_upload(request.headers(), &resource) {
        Ok(selection) => selection,
        Err(e) => return s3_error_response(e),
    };

    let upload_id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now();
    let initiator = requester_username(request.extensions());

    let record = MultipartUploadRecord {
        upload_id: upload_id.clone(),
        bucket: bucket.clone(),
        key: key.clone(),
        content_type,
        initiated_at: now,
        metadata,
        checksum_algorithm: checksum.map(|(algorithm, _)| algorithm.name().to_string()),
        checksum_type: checksum.map(|(_, kind)| kind.as_str().to_string()),
        initiator,
    };

    if let Err(e) = state.metadata.create_multipart_upload(&record).await {
        return internal_error_response(e, &resource);
    }

    let xml = xml_types::initiate_multipart_upload_result(&bucket, &key, &upload_id);
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/xml");
    if let Some((algorithm, kind)) = checksum {
        builder = builder
            .header("x-amz-checksum-algorithm", algorithm.name())
            .header("x-amz-checksum-type", kind.as_str());
    }
    builder
        .body(Body::from(xml))
        .expect("build create_multipart_upload response")
}

/// PUT /{bucket}/{key}?partNumber=N&uploadId=X — UploadPart
pub async fn upload_part(
    state: AppState,
    bucket: String,
    key: String,
    part_number: u32,
    upload_id: String,
    request: axum::extract::Request,
) -> Response {
    let resource = format!("/{bucket}/{key}");
    // Tags set at creation need `s3:PutObjectTagging`, as on PutObject.
    if let Err(denied) =
        super::object::authorize_write_headers(&request, &bucket, &key, &resource, true, false)
    {
        return denied;
    }

    // TECHDEBT(TD-010): SSE-C is not yet supported for multipart uploads.
    if request.headers().contains_key(SSEC_ALGO_HEADER) {
        return s3_error_response(S3Error::with_message(
            S3ErrorCode::InvalidArgument,
            "SSE-C is not supported for multipart uploads",
            &resource,
        ));
    }

    // Validate part number range.
    if part_number < 1 || part_number > MAX_PART_NUMBER {
        return s3_error_response(S3Error::with_message(
            S3ErrorCode::InvalidArgument,
            format!("Part number must be between 1 and {MAX_PART_NUMBER}"),
            &resource,
        ));
    }

    // Verify upload exists and matches bucket/key.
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

    // Fast-reject if Content-Length exceeds the configured body size limit.
    let max_body = if state.max_body_size > 0 {
        Some(state.max_body_size)
    } else {
        None
    };
    if let Some(limit) = max_body {
        if let Some(cl) = request.headers().get(http::header::CONTENT_LENGTH) {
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

    let chunk_verifier = request.extensions().get::<arca_auth::ChunkVerifier>().cloned();
    let headers = request.headers().clone();
    let body = request.into_body();
    // An upload created with a checksum algorithm needs that checksum on every
    // part: computed here when the client sends none, refused when it sends
    // another algorithm's.
    let required = upload
        .checksum_algorithm
        .as_deref()
        .and_then(ChecksumAlgorithm::from_name);
    let (stream, integrity) =
        match super::body::verified_body_stream_requiring(
            body,
            &headers,
            max_body,
            &resource,
            chunk_verifier,
            required,
        ) {
            Ok(r) => r,
            Err(e) => return s3_error_response(e),
        };

    // Write part blob (route through encrypting or plain store based on bucket config).
    let blob_id = BlobId::new();
    let write_blob = state.blob_for_write(&bucket).await;
    let put_result = match write_blob.put(&blob_id, stream).await {
        Ok(r) => r,
        Err(e) => {
            return match super::body::stream_error_code(&e.to_string()) {
                Some(code) => s3_error_response(S3Error::new(code, &resource)),
                None => internal_error_response(e, &resource),
            };
        }
    };

    // Body integrity, same contract as PutObject: verified before the part
    // sidecar and row exist.
    let (checksum_algorithm, checksum_value) = match integrity.verify(&put_result.etag, &resource) {
        Ok(c) => c,
        Err(e) => {
            if let Err(del_err) = state.blob.delete(&blob_id).await {
                tracing::warn!(error = %del_err, "Failed to delete part blob after failed integrity check");
            }
            return s3_error_response(e);
        }
    };

    // Write sidecar for the part blob (it also makes the blob durable, so a
    // failure fails the request). Two readers depend on it:
    // * `EncryptingBlobStore.get()` reads it to find the per-part DEK during
    //   CompleteMultipartUpload assembly (when parts are encrypted).
    // * `FsBlobStore::concat` reads it to capture each part's etag/size and
    //   decide whether the composite fast-path is safe (when parts are plain).
    let sidecar = part_sidecar(&bucket, &key, &upload_id, part_number, &put_result);
    if let Err(resp) =
        write_sidecar_or_discard(state.blob.as_ref(), &blob_id, &sidecar, &resource).await
    {
        return resp;
    }

    // Insert part record (returns old for cleanup). The part checksum is
    // kept when it uses the upload's algorithm, the one ListParts reports.
    let same_algorithm = matches!(
        (checksum_algorithm.as_deref(), upload.checksum_algorithm.as_deref()),
        (Some(algo), Some(upload_algo)) if algo.eq_ignore_ascii_case(upload_algo)
    );
    let part_checksum = if same_algorithm { checksum_value.clone() } else { None };
    let part = PartRecord {
        upload_id: upload_id.clone(),
        part_number,
        blob_id,
        size: put_result.size,
        etag: put_result.etag.clone(),
        checksum_value: part_checksum,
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
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("ETag", &etag);
    if let (Some(algo), Some(val)) = (&checksum_algorithm, &checksum_value) {
        builder = builder.header(format!("x-amz-checksum-{}", algo.to_lowercase()), val.as_str());
    }
    builder
        .body(Body::empty())
        .expect("build upload_part response")
}

/// POST /{bucket}/{key}?uploadId=X — CompleteMultipartUpload
pub async fn complete_multipart_upload(
    state: AppState,
    bucket: String,
    key: String,
    upload_id: String,
    request: axum::extract::Request,
) -> Response {
    let resource = format!("/{bucket}/{key}");

    // Verify upload exists. If already completed, return idempotent success
    // by looking up the assembled object (S3 CompleteMultipartUpload is idempotent).
    let upload = match state.metadata.get_multipart_upload(&upload_id).await {
        Ok(Some(u)) => u,
        Ok(None) => {
            // Upload already completed? Return success if object exists.
            if let Ok(Some(obj)) = state.metadata.get_object(&bucket, &key).await {
                if obj.etag.contains('-') {
                    let checksum = match (&obj.checksum_algorithm, &obj.checksum_value) {
                        (Some(algorithm), Some(value)) => Some(xml_types::ResultChecksum {
                            algorithm,
                            value,
                            kind: ChecksumType::of_value(value).as_str(),
                        }),
                        _ => None,
                    };
                    let xml = xml_types::complete_multipart_upload_result(
                        &bucket, &key, &obj.etag, checksum.as_ref(),
                    );
                    return Response::builder()
                        .status(StatusCode::OK)
                        .header("Content-Type", "application/xml")
                        .body(Body::from(xml))
                        .expect("build idempotent complete_multipart_upload response");
                }
            }
            return s3_error_response(S3Error::new(S3ErrorCode::NoSuchUpload, &resource));
        }
        Err(e) => return internal_error_response(e, &resource),
    };

    if upload.bucket != bucket || upload.key != key {
        return s3_error_response(S3Error::new(S3ErrorCode::NoSuchUpload, &resource));
    }

    // Check conditional headers (If-Match, If-None-Match) against existing object.
    let if_match = request
        .headers()
        .get("if-match")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let if_none_match = request
        .headers()
        .get("if-none-match")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    if let Some(resp) =
        check_complete_conditionals(&state, &bucket, &key, &if_match, &if_none_match, &resource)
            .await
    {
        return resp;
    }

    let owner = requester_username(request.extensions());

    // Capture headers before consuming the body (needed later for the
    // replication emit on loop-prevention header detection).
    let request_headers = request.headers().clone();

    // Read and parse XML body (1 MB limit).
    let body_bytes = match axum::body::to_bytes(request.into_body(), 1_048_576).await {
        Ok(b) => b,
        Err(_) => {
            return s3_error_response(S3Error::with_message(
                S3ErrorCode::InvalidArgument,
                "Request body too large or invalid",
                &resource,
            ));
        }
    };
    let body_str = match std::str::from_utf8(&body_bytes) {
        Ok(s) => s,
        Err(_) => {
            return s3_error_response(S3Error::with_message(
                S3ErrorCode::InvalidArgument,
                "Request body is not valid UTF-8",
                &resource,
            ));
        }
    };

    let mut complete_body = match xml_types::parse_complete_multipart_upload(body_str) {
        Ok(b) => b,
        Err(_) => {
            return s3_error_response(S3Error::new(S3ErrorCode::MalformedXML, &resource));
        }
    };

    // Validate non-empty, sort by part number, and deduplicate (keep last entry per part).
    if complete_body.parts.is_empty() {
        return s3_error_response(S3Error::new(S3ErrorCode::MalformedXML, &resource));
    }

    // Stable sort + reverse dedup: keep the last-submitted entry for each part number.
    complete_body.parts.sort_by_key(|p| p.part_number);
    complete_body.parts.reverse();
    complete_body.parts.dedup_by_key(|p| p.part_number);
    complete_body.parts.reverse();

    // Get stored parts.
    let stored_parts = match state.metadata.list_parts(&upload_id).await {
        Ok(p) => p,
        Err(e) => return internal_error_response(e, &resource),
    };

    // Build lookup map of stored parts by part_number.
    let parts_map: std::collections::HashMap<u32, &PartRecord> =
        stored_parts.iter().map(|p| (p.part_number, p)).collect();

    // Match client ETags against stored parts and collect matched parts in order.
    let mut matched_parts: Vec<&PartRecord> = Vec::with_capacity(complete_body.parts.len());
    for client_part in &complete_body.parts {
        let stored = match parts_map.get(&client_part.part_number) {
            Some(p) => p,
            None => {
                return s3_error_response(S3Error::new(S3ErrorCode::InvalidPart, &resource));
            }
        };

        // Strip quotes from client ETag for comparison.
        let client_etag = client_part.etag.trim_matches('"');
        if client_etag != stored.etag {
            return s3_error_response(S3Error::new(S3ErrorCode::InvalidPart, &resource));
        }

        matched_parts.push(stored);
    }

    // Check part sizes: all parts except the last must be >= 5 MB.
    for (i, part) in matched_parts.iter().enumerate() {
        let is_last = i == matched_parts.len() - 1;
        if !is_last && part.size < MIN_PART_SIZE {
            return s3_error_response(S3Error::new(S3ErrorCode::EntityTooSmall, &resource));
        }
    }

    // Checksum and size checks, and the checksum the object gets (TD-046),
    // before anything is assembled: a refused request leaves the upload as it
    // was, so the client can fix it and complete again.
    let object_checksum = match plan_complete(
        &upload,
        &matched_parts,
        &complete_body.parts,
        &request_headers,
        &resource,
    ) {
        Ok(checksum) => checksum,
        Err(e) => return s3_error_response(e),
    };

    // Assemble parts into a final blob via filesystem-level concatenation.
    let final_blob_id = BlobId::new();
    let part_blob_ids: Vec<BlobId> = matched_parts.iter().map(|p| p.blob_id.clone()).collect();
    let write_blob = state.blob_for_write(&bucket).await;
    let put_result = match write_blob.concat(&part_blob_ids, &final_blob_id).await {
        Ok(r) => r,
        Err(e) => return internal_error_response(e, &resource),
    };

    // Compute composite ETag: hex(MD5(binary_MD5(part1) || binary_MD5(part2) || ...))-{count}
    let mut md5_concat = Vec::new();
    for part in &matched_parts {
        let part_md5_bytes = match hex::decode(&part.etag) {
            Ok(b) => b,
            Err(_) => {
                return s3_error_response(S3Error::with_message(
                    S3ErrorCode::InternalError,
                    "Invalid part ETag format",
                    &resource,
                ));
            }
        };
        md5_concat.extend_from_slice(&part_md5_bytes);
    }
    let composite_hash = Md5::digest(&md5_concat);
    let composite_etag = format!("{}-{}", hex::encode(composite_hash), matched_parts.len());

    let now = chrono::Utc::now();

    // When the encrypted blob store returns `composite_parts`, the final
    // blob is a composite of still-on-disk encrypted parts (no decrypt+
    // re-encrypt was done). Carry the parts list into the sidecar; the
    // part source blobs MUST stay on disk and must NOT be deleted below.
    let is_composite = put_result.composite_parts.is_some();

    // Extract inline tags sentinel from upload metadata before building the
    // sidecar and the object record.
    let mut obj_metadata = upload.metadata;
    // Validated at CreateMultipartUpload; stored with the object row.
    let inline_tags = obj_metadata
        .remove("_arca_tagging")
        .and_then(|th| xml_types::parse_tagging_header(&th).ok())
        .unwrap_or_default();

    // Write sidecar for the final blob.
    let mut sidecar = SidecarMeta {
        bucket: bucket.clone(),
        key: key.clone(),
        size: put_result.size,
        etag: composite_etag.clone(),
        content_type: upload.content_type.clone(),
        last_modified: now.to_rfc3339(),
        metadata: obj_metadata.clone(),
        encryption: put_result.encryption.clone(),
        compression: None,
        version_id: propose_version_id(&state, &bucket).await,
        composite: put_result.composite_parts.clone(),
        owner: Some(owner.clone()),
        multipart_part: false,
    };
    if let Err(resp) =
        write_sidecar_or_discard(state.blob.as_ref(), &final_blob_id, &sidecar, &resource).await
    {
        return resp;
    }

    // Insert object record (returns old for cleanup).
    let record = ObjectRecord {
        bucket: bucket.clone(),
        key: key.clone(),
        blob_id: final_blob_id,
        size: put_result.size,
        etag: composite_etag.clone(),
        content_type: upload.content_type,
        last_modified: now,
        metadata: obj_metadata,
        encryption_algorithm: put_result.encryption.as_ref().map(|e| e.algorithm.clone()),
        encryption_key_id: put_result.encryption.as_ref().map(|e| e.key_id.clone()),
        owner: owner.clone(),
        version_id: sidecar.version_id.clone(),
        is_latest: true,
        is_delete_marker: false,
        is_tombstone: false,
        retention_mode: None,
        retain_until_date: None,
        legal_hold_status: None,
        storage_class: "STANDARD".to_string(),
        checksum_algorithm: object_checksum.as_ref().map(|c| c.algorithm.name().to_string()),
        checksum_value: object_checksum.as_ref().map(|c| c.value.clone()),
        // The layout is always kept, with or without a checksum: it is what
        // `?partNumber` and GetObjectAttributes read.
        parts: Some(
            matched_parts
                .iter()
                .map(|p| ObjectPart {
                    part_number: p.part_number,
                    size: p.size,
                    checksum: p.checksum_value.clone(),
                })
                .collect(),
        ),
        replication_status: None,
        lock_updated_at: None,
        content_updated_at: None,
        tags: None,
    };
    // Authoritative CAS check, same contract as PutObject: evaluated inside
    // the metadata transaction that installs this record, so it cannot drift
    // from check_complete_conditionals' early reject above.
    let write_pre = WritePrecondition {
        if_match: if_match.clone(),
        if_none_match: if_none_match.clone(),
    };
    // The object row and the consumption of the upload are ONE transaction
    // (TD-053): it fails with NoSuchUpload, writing nothing, when an abort
    // (client, lifecycle rule or `arca fsck --repair`) got there first, so the
    // object can never point at parts that abort deleted, and an abort that
    // comes second finds no parts left to delete.
    let (old, version_id, old_parts) = match state
        .metadata
        .complete_multipart_object_tagged(&upload_id, &record, &write_pre, &inline_tags)
        .await
    {
        Ok(done) => (done.old, done.version_id, done.parts),
        Err(ArcaError::S3(e))
            if matches!(
                e.code,
                S3ErrorCode::PreconditionFailed
                    | S3ErrorCode::NoSuchKey
                    | S3ErrorCode::NoSuchUpload
            ) =>
        {
            // Discard only the just-assembled blob (and its sidecar), NOT a
            // cascading delete: after a refused precondition the still-
            // uploaded parts must survive for the client to retry, and after
            // an abort they are the abort's to delete. The upload record and
            // parts are untouched by this error.
            if let Err(del_err) = write_blob.delete_assembled(&record.blob_id).await {
                tracing::warn!(
                    error = %del_err,
                    "Failed to delete assembled blob after a refused CompleteMultipartUpload"
                );
            }
            // Arca evaluates the CAS once, at commit time, and maps every
            // refused precondition to 412 — never AWS's separate 409
            // ConditionalRequestConflict (no "conflict in flight" state here).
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
                tracing::warn!(error = %e, "Failed to delete old blob during multipart complete");
            }
        });
    }

    // The upload and its parts left the DB with the object row. Clean up the
    // part blobs in background; for composite blobs the part files are still
    // referenced by the final sidecar, so only the DB rows went away and the
    // blobs stay on disk.
    if !old_parts.is_empty() && !is_composite {
        let blob = state.blob.clone();
        tokio::spawn(async move {
            for part in &old_parts {
                if let Err(e) = blob.delete(&part.blob_id).await {
                    tracing::warn!(error = %e, part_number = part.part_number, "Failed to delete part blob");
                }
            }
        });
    }

    // Emit notification event
    state.emit_event(arca_core::s3::notification::S3Event {
        event_name: "s3:ObjectCreated:CompleteMultipartUpload".to_string(),
        bucket: bucket.clone(),
        key: key.clone(),
        size: record.size,
        etag: composite_etag.clone(),
        version_id: version_id.clone(),
        sequencer: uuid::Uuid::new_v4().simple().to_string(),
        user_identity: Some(owner.clone()),
        source_ip: None,
        request_id: None,
        timestamp: chrono::Utc::now(),
    });

    // Phase 28 — Replication. Treat a completed multipart upload as a Put.
    let replication_status = crate::replication::emit_and_stamp(
        &state,
        &request_headers,
        &bucket,
        &key,
        version_id.as_deref(),
        arca_core::store::replication::ReplicationEventType::Put,
        &inline_tags,
    )
    .await;

    let result_checksum = object_checksum.as_ref().map(|c| xml_types::ResultChecksum {
        algorithm: c.algorithm.name(),
        value: &c.value,
        kind: c.kind.as_str(),
    });
    let xml = xml_types::complete_multipart_upload_result(
        &bucket,
        &key,
        &composite_etag,
        result_checksum.as_ref(),
    );
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/xml");
    if let Some(ref vid) = version_id {
        builder = builder.header("x-amz-version-id", vid.as_str());
    }
    if let Some(status) = replication_status {
        builder = builder.header("x-amz-replication-status", status.as_header());
    }
    if record.encryption_algorithm.is_some() {
        builder = builder.header("x-amz-server-side-encryption", "AES256");
    }
    builder
        .body(Body::from(xml))
        .expect("build complete_multipart_upload response")
}

/// DELETE /{bucket}/{key}?uploadId=X — AbortMultipartUpload
pub async fn abort_multipart_upload(
    state: AppState,
    bucket: String,
    key: String,
    upload_id: String,
) -> Response {
    let resource = format!("/{bucket}/{key}");

    // Verify upload exists.
    match state.metadata.get_multipart_upload(&upload_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::new(S3ErrorCode::NoSuchUpload, &resource));
        }
        Err(e) => return internal_error_response(e, &resource),
    }

    // Delete upload + parts from DB.
    let parts = match state.metadata.delete_multipart_upload(&upload_id).await {
        Ok(p) => p,
        Err(e) => return internal_error_response(e, &resource),
    };

    // Clean up part blobs (log errors, don't fail).
    for part in &parts {
        if let Err(e) = state.blob.delete(&part.blob_id).await {
            tracing::warn!(error = %e, part_number = part.part_number, "Failed to delete part blob during abort");
        }
    }

    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(Body::empty())
        .expect("build abort_multipart_upload response")
}

/// Checks If-Match / If-None-Match conditionals on CompleteMultipartUpload.
async fn check_complete_conditionals(
    state: &AppState,
    bucket: &str,
    key: &str,
    if_match: &Option<String>,
    if_none_match: &Option<String>,
    resource: &str,
) -> Option<Response> {
    let pre = WritePrecondition {
        if_match: if_match.clone(),
        if_none_match: if_none_match.clone(),
    };
    if pre.is_empty() {
        return None;
    }

    let existing = match state.metadata.get_object(bucket, key).await {
        Ok(obj) => obj,
        Err(_) => return None,
    };

    // Same evaluate() the authoritative check inside put_object_if uses, so
    // this early reject and the commit-time decision cannot drift apart.
    pre.evaluate(existing.as_ref())
        .err()
        .map(|code| s3_error_response(S3Error::new(code, resource)))
}


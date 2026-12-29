//! Bucket operation handlers.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::response::Response;
use http::StatusCode;

use arca_core::error::ArcaError;
use arca_core::s3::xml_types;
use arca_core::s3::xml_types::{DeleteErrorEntry, DeletedEntry};
use arca_core::store::{BatchDeleteEntry, DeletePrecondition, VersionPosition};
use arca_core::types::{ListBucketResultParams, ListBucketV1ResultParams, ListEntry, ObjectRecord};
use arca_core::{validate_bucket_name, FailureClass, S3Error, S3ErrorCode};

use crate::handlers::admin_settings::effective_region;
use crate::handlers::delimited::{list_delimited, past_prefix, DelimitedPage, ListFrom, Listed, LIST_BATCH};
use crate::s3_operation::{BucketDelete, BucketGet, BucketPost, BucketPut};
use crate::state::AppState;
use crate::xml::error_response::{
    internal_error_response, not_implemented_response, s3_error_response,
};

use base64::Engine;
use futures_util::StreamExt;
use base64::engine::general_purpose::STANDARD as BASE64;

/// URL-encode a string for S3's encoding-type=url, preserving '/'.
///
/// S3 percent-encodes all characters except unreserved chars (RFC 3986:
/// `A-Z a-z 0-9 - _ . ~`) and the path separator `/`.
fn s3_url_encode(s: &str) -> String {
    s.split('/')
        .map(|seg| urlencoding::encode(seg).into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// GET / — ListBuckets
pub async fn list_buckets(
    State(state): State<AppState>,
    request: axum::extract::Request,
) -> Response {
    let resource = "/";
    let owner = crate::middleware::identity::requester_username(request.extensions());

    match state.metadata.list_buckets().await {
        Ok(buckets) => {
            let xml = xml_types::list_all_my_buckets_result(&buckets, &owner);
            Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "application/xml")
                .body(axum::body::Body::from(xml))
                .expect("build list buckets response")
        }
        Err(e) => internal_error_response(e, resource),
    }
}

/// GET /{bucket} — ListObjectsV2 (dispatched when `list-type=2`) or 501.
pub async fn get_bucket(
    State(state): State<AppState>,
    Path(bucket): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let resource = format!("/{bucket}");

    // Parse query string manually (S3 uses hyphenated param names).
    let query = request.uri().query().unwrap_or("");
    let params: Vec<(String, String)> = form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

    let get_param = |name: &str| -> Option<&str> {
        params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    // The operation the auth middleware authorized: dispatch on it, never on
    // a second reading of the query.
    let operation = BucketGet::classify(query);

    // GetBucketLocation: s3-tests and clients call ?location during setup.
    if operation == BucketGet::Location {
        // Check bucket exists first.
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {
                let region = effective_region(&state, Some(&bucket)).await;
                let xml = xml_types::location_constraint(&region);
                return Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", "application/xml")
                    .body(Body::from(xml))
                    .expect("build location response");
            }
            Ok(None) => {
                return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource));
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // GetBucketEncryption
    if operation == BucketGet::Encryption {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource));
            }
            Err(e) => return internal_error_response(e, &resource),
        }
        // Check per-bucket config, then fall back to global default.
        let algo = match state.metadata.get_bucket_config(&bucket, "encryption_algorithm").await {
            Ok(Some(v)) => Some(v),
            Ok(None) => {
                if state.encryption_enabled {
                    Some("AES256".to_string())
                } else {
                    None
                }
            }
            Err(e) => return internal_error_response(e, &resource),
        };
        return match algo {
            Some(algorithm) => {
                let xml = format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                    <ServerSideEncryptionConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                      <Rule>\
                        <ApplyServerSideEncryptionByDefault>\
                          <SSEAlgorithm>{algorithm}</SSEAlgorithm>\
                        </ApplyServerSideEncryptionByDefault>\
                        <BucketKeyEnabled>false</BucketKeyEnabled>\
                      </Rule>\
                    </ServerSideEncryptionConfiguration>"
                );
                Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", "application/xml")
                    .body(Body::from(xml))
                    .expect("build get_bucket_encryption response")
            }
            None => {
                s3_error_response(S3Error::new(
                    S3ErrorCode::ServerSideEncryptionConfigurationNotFoundError,
                    &resource,
                ))
            }
        };
    }

    // GetBucketCompression (Arca extension — parallels GetBucketEncryption)
    if operation == BucketGet::Compression {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource)),
            Err(e) => return internal_error_response(e, &resource),
        }
        match state.metadata.get_bucket_config(&bucket, "compression").await {
            Ok(Some(json_str)) => {
                let cfg: serde_json::Value = match serde_json::from_str(&json_str) {
                    Ok(c) => c,
                    Err(e) => {
                        return internal_error_response(
                            arca_core::error::ArcaError::Internal(e.to_string()),
                            &resource,
                        )
                    }
                };
                let algorithm_str = cfg
                    .get("algorithm")
                    .and_then(|v| v.as_str())
                    .unwrap_or("auto");
                let algorithm = if algorithm_str.is_empty() { "auto" } else { algorithm_str };
                let level_xml = cfg
                    .get("level")
                    .and_then(|v| v.as_i64())
                    .map(|l| format!("<Level>{l}</Level>"))
                    .unwrap_or_default();
                let xml = format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                    <CompressionConfiguration>\
                      <Algorithm>{algorithm}</Algorithm>\
                      {level_xml}\
                    </CompressionConfiguration>"
                );
                return Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", "application/xml")
                    .body(Body::from(xml))
                    .expect("build get_bucket_compression response");
            }
            Ok(None) => {
                return s3_error_response(S3Error::with_message(
                    S3ErrorCode::InvalidRequest,
                    "The compression configuration does not exist",
                    &resource,
                ));
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // GetBucketTagging
    if operation == BucketGet::Tagging {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource)),
            Err(e) => return internal_error_response(e, &resource),
        }
        match state.metadata.get_bucket_tags(&bucket).await {
            Ok(tags) => {
                if tags.is_empty() {
                    return s3_error_response(S3Error::new(S3ErrorCode::NoSuchTagSet, &resource));
                }
                let xml = arca_core::s3::xml_types::tagging_result(&tags);
                return Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", "application/xml")
                    .body(Body::from(xml))
                    .expect("build get_bucket_tagging response");
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // GetBucketLifecycleConfiguration
    if operation == BucketGet::Lifecycle {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource)),
            Err(e) => return internal_error_response(e, &resource),
        }
        match state.metadata.get_bucket_config(&bucket, "lifecycle_rules").await {
            Ok(Some(json_str)) => {
                match serde_json::from_str::<arca_core::s3::lifecycle::LifecycleConfiguration>(&json_str) {
                    Ok(config) => {
                        let xml = arca_core::s3::lifecycle::lifecycle_configuration_to_xml(&config);
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header("Content-Type", "application/xml")
                            .body(Body::from(xml))
                            .expect("build get_bucket_lifecycle response");
                    }
                    Err(e) => {
                        tracing::error!(error = %e, bucket = %bucket, "corrupted lifecycle config in DB");
                        return internal_error_response(
                            arca_core::error::ArcaError::Internal(e.to_string()),
                            &resource,
                        );
                    }
                }
            }
            Ok(None) => {
                return s3_error_response(S3Error::new(
                    S3ErrorCode::NoSuchLifecycleConfiguration,
                    &resource,
                ));
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // GetBucketReplication
    if operation == BucketGet::Replication {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource)),
            Err(e) => return internal_error_response(e, &resource),
        }
        match state
            .metadata
            .get_bucket_config(&bucket, "replication_configuration")
            .await
        {
            Ok(Some(json_str)) => {
                match serde_json::from_str::<arca_core::s3::replication::ReplicationConfiguration>(
                    &json_str,
                ) {
                    Ok(config) => {
                        let xml = arca_core::s3::replication::replication_configuration_to_xml(
                            &config,
                        );
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header("Content-Type", "application/xml")
                            .body(Body::from(xml))
                            .expect("build get_bucket_replication response");
                    }
                    Err(e) => {
                        tracing::error!(error = %e, bucket = %bucket, "corrupted replication config in DB");
                        return internal_error_response(
                            arca_core::error::ArcaError::Internal(e.to_string()),
                            &resource,
                        );
                    }
                }
            }
            Ok(None) => {
                return s3_error_response(S3Error::new(
                    S3ErrorCode::ReplicationConfigurationNotFoundError,
                    &resource,
                ));
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // GetObjectLockConfiguration
    if operation == BucketGet::ObjectLock {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource)),
            Err(e) => return internal_error_response(e, &resource),
        }
        match state.metadata.get_bucket_config(&bucket, "object_lock").await {
            Ok(Some(json_str)) => {
                match serde_json::from_str::<arca_core::s3::object_lock::ObjectLockConfiguration>(&json_str) {
                    Ok(config) => {
                        let xml = arca_core::s3::object_lock::object_lock_configuration_to_xml(&config);
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header("Content-Type", "application/xml")
                            .body(Body::from(xml))
                            .expect("build get_object_lock response");
                    }
                    Err(e) => {
                        tracing::error!(error = %e, bucket = %bucket, "corrupted object lock config in DB");
                        return internal_error_response(
                            arca_core::error::ArcaError::Internal(e.to_string()),
                            &resource,
                        );
                    }
                }
            }
            Ok(None) => {
                return s3_error_response(S3Error::new(
                    S3ErrorCode::NoSuchObjectLockConfiguration,
                    &resource,
                ));
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // GetBucketNotificationConfiguration
    if operation == BucketGet::Notification {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource)),
            Err(e) => return internal_error_response(e, &resource),
        }
        match state.metadata.get_bucket_config(&bucket, "notification_configuration").await {
            Ok(Some(json_str)) => {
                match serde_json::from_str::<arca_core::s3::notification::NotificationConfiguration>(&json_str) {
                    Ok(config) => {
                        let xml = arca_core::s3::notification::notification_configuration_to_xml(&config);
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header("Content-Type", "application/xml")
                            .body(Body::from(xml))
                            .expect("build get_bucket_notification response");
                    }
                    Err(e) => {
                        tracing::error!(error = %e, bucket = %bucket, "corrupted notification config in DB");
                        return internal_error_response(
                            arca_core::error::ArcaError::Internal(e.to_string()),
                            &resource,
                        );
                    }
                }
            }
            Ok(None) => {
                // S3 returns empty config (not 404) when no notification config exists.
                let xml = arca_core::s3::notification::notification_configuration_to_xml(
                    &arca_core::s3::notification::NotificationConfiguration::default(),
                );
                return Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", "application/xml")
                    .body(Body::from(xml))
                    .expect("build empty notification response");
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // TECHDEBT(TD-007): Unimplemented GET bucket operations return 501.
    if operation == BucketGet::Unimplemented {
        return not_implemented_response(&resource);
    }

    // GetBucketVersioning
    if operation == BucketGet::Versioning {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource));
            }
            Err(e) => return internal_error_response(e, &resource),
        }
        let status = match state.metadata.get_bucket_config(&bucket, "versioning").await {
            Ok(Some(v)) => Some(v),
            Ok(None) => None,
            Err(e) => return internal_error_response(e, &resource),
        };
        let xml = xml_types::versioning_configuration_result(status.as_deref());
        return Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/xml")
            .body(Body::from(xml))
            .expect("build versioning response");
    }

    // ListMultipartUploads: GET /{bucket}?uploads
    if operation == BucketGet::ListMultipartUploads {
        return list_multipart_uploads(state, &bucket, &resource, &params).await;
    }

    // ListObjectVersions
    if operation == BucketGet::ListObjectVersions {
        return list_object_versions(state, &bucket, &resource, &params).await;
    }

    // ListObjects: the only operation left.
    debug_assert_eq!(operation, BucketGet::ListObjects);
    match get_param("list-type") {
        Some("2") => list_objects_v2(state, &bucket, &resource, &params).await,
        Some(_) => not_implemented_response(&resource),
        // No list-type: ListObjects V1 (used by older SDKs and s3-tests).
        None => list_objects_v1(state, &bucket, &resource, &params).await,
    }
}

/// Handles ListObjectsV2 requests.
async fn list_objects_v2(
    state: AppState,
    bucket: &str,
    resource: &str,
    params: &[(String, String)],
) -> Response {
    let get_param = |name: &str| -> Option<&str> {
        params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };

    // Check bucket exists.
    match state.metadata.head_bucket(bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, resource));
        }
        Err(e) => return internal_error_response(e, resource),
    }

    let prefix = get_param("prefix");
    let delimiter = get_param("delimiter").filter(|d| !d.is_empty());
    let start_after = get_param("start-after");
    let continuation_token = get_param("continuation-token");
    let encoding_type = get_param("encoding-type");
    let fetch_owner = get_param("fetch-owner") == Some("true");

    let max_keys: u32 = match get_param("max-keys") {
        Some(s) => match s.parse() {
            Ok(n) if n <= 1000 => n,
            Ok(_) => 1000,
            Err(_) => {
                return s3_error_response(S3Error::with_message(
                    S3ErrorCode::InvalidArgument,
                    "Invalid value for max-keys",
                    resource,
                ));
            }
        },
        None => 1000,
    };

    // max-keys=0: return empty results with IsTruncated=false.
    if max_keys == 0 {
        let xml_params = ListBucketResultParams {
            name: bucket,
            prefix,
            delimiter,
            max_keys,
            is_truncated: false,
            key_count: 0,
            contents: &[],
            common_prefixes: &[],
            continuation_token,
            next_continuation_token: None,
            start_after,
            encoding_type,
            fetch_owner,
        };
        let xml = xml_types::list_bucket_result(&xml_params);
        return Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/xml")
            .body(Body::from(xml))
            .expect("build list_objects_v2 response");
    }

    // Decode continuation token → use as start_after.
    let decoded_token: Option<String> = match continuation_token {
        Some(token) => match BASE64.decode(token) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(s) => Some(s),
                Err(_) => {
                    return s3_error_response(S3Error::with_message(
                        S3ErrorCode::InvalidArgument,
                        "Invalid continuation token",
                        resource,
                    ));
                }
            },
            Err(_) => {
                return s3_error_response(S3Error::with_message(
                    S3ErrorCode::InvalidArgument,
                    "Invalid continuation token",
                    resource,
                ));
            }
        },
        None => None,
    };

    // Effective start_after: continuation token takes priority over start-after.
    let effective_start_after = decoded_token.as_deref().or(start_after);

    // With a delimiter the keys collapse into CommonPrefixes: see
    // `delimited` for the grouping and the paging across groups.
    let (contents, common_prefixes, is_truncated, next_token) = if let Some(delim) = delimiter {
        let page = match list_objects_delimited(&state, bucket, prefix, delim, effective_start_after, max_keys).await {
            Ok(page) => page,
            Err(e) => return internal_error_response(e, resource),
        };
        let token = page
            .truncated
            .then(|| page.items.last().map(|item| BASE64.encode(listed_key(item).as_bytes())))
            .flatten();
        let (contents, prefixes) = split_listed(page.items, fetch_owner);
        (contents, prefixes, page.truncated, token)
    } else {
        // No delimiter: simple fetch.
        let fetch_limit = max_keys + 1;
        let records = match state
            .metadata
            .list_objects(bucket, prefix, effective_start_after, fetch_limit)
            .await
        {
            Ok(r) => r,
            Err(e) => return internal_error_response(e, resource),
        };
        let is_truncated = records.len() as u32 > max_keys;
        let records = if is_truncated {
            &records[..max_keys as usize]
        } else {
            &records[..]
        };
        let contents: Vec<ListEntry> = records.iter().map(|r| record_to_list_entry(r, fetch_owner)).collect();
        let next_token = if is_truncated {
            records.last().map(|r| BASE64.encode(r.key.as_bytes()))
        } else {
            None
        };
        (contents, vec![], is_truncated, next_token)
    };

    let key_count = (contents.len() + common_prefixes.len()) as u32;

    // Apply URL encoding if requested. S3 encodes special characters but
    // preserves '/' (the path separator) in keys and CommonPrefixes.
    let (contents, common_prefixes) = if encoding_type == Some("url") {
        let enc_contents: Vec<ListEntry> = contents
            .into_iter()
            .map(|mut e| {
                e.key = s3_url_encode(&e.key);
                e
            })
            .collect();
        let enc_prefixes: Vec<String> = common_prefixes
            .into_iter()
            .map(|p| s3_url_encode(&p))
            .collect();
        (enc_contents, enc_prefixes)
    } else {
        (contents, common_prefixes)
    };

    let xml_params = ListBucketResultParams {
        name: bucket,
        prefix,
        delimiter,
        max_keys,
        is_truncated,
        key_count,
        contents: &contents,
        common_prefixes: &common_prefixes,
        continuation_token,
        next_continuation_token: next_token.as_deref(),
        start_after,
        encoding_type,
        fetch_owner,
    };

    let xml = xml_types::list_bucket_result(&xml_params);
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/xml")
        .body(Body::from(xml))
        .expect("build list_objects_v2 response")
}

/// Handles ListObjects V1 requests.
///
/// V1 uses `Marker`/`NextMarker` instead of `ContinuationToken`/`NextContinuationToken`.
async fn list_objects_v1(
    state: AppState,
    bucket: &str,
    resource: &str,
    params: &[(String, String)],
) -> Response {
    let get_param = |name: &str| -> Option<&str> {
        params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };

    // Check bucket exists.
    match state.metadata.head_bucket(bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, resource));
        }
        Err(e) => return internal_error_response(e, resource),
    }

    let prefix = get_param("prefix");
    let delimiter = get_param("delimiter").filter(|d| !d.is_empty());
    let marker = get_param("marker");
    let encoding_type = get_param("encoding-type");

    let max_keys: u32 = match get_param("max-keys") {
        Some(s) => match s.parse() {
            Ok(n) if n <= 1000 => n,
            Ok(_) => 1000,
            Err(_) => {
                return s3_error_response(S3Error::with_message(
                    S3ErrorCode::InvalidArgument,
                    "Invalid value for max-keys",
                    resource,
                ));
            }
        },
        None => 1000,
    };

    // max-keys=0: return empty results with IsTruncated=false.
    if max_keys == 0 {
        let xml_params = ListBucketV1ResultParams {
            name: bucket,
            prefix,
            delimiter,
            marker,
            next_marker: None,
            max_keys,
            is_truncated: false,
            contents: &[],
            common_prefixes: &[],
            encoding_type,
        };
        let xml = xml_types::list_bucket_v1_result(&xml_params);
        return Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/xml")
            .body(Body::from(xml))
            .expect("build list_objects_v1 response");
    }

    // Delimiter-aware fetch: see `delimited`.
    let (contents, common_prefixes, is_truncated, next_marker_owned) = if let Some(delim) =
        delimiter
    {
        let page = match list_objects_delimited(&state, bucket, prefix, delim, marker, max_keys).await {
            Ok(page) => page,
            Err(e) => return internal_error_response(e, resource),
        };
        let nm = page
            .truncated
            .then(|| page.items.last().map(|item| listed_key(item).to_string()))
            .flatten();
        let (contents, prefixes) = split_listed(page.items, true);
        (contents, prefixes, page.truncated, nm)
    } else {
        // No delimiter: simple fetch.
        let fetch_limit = max_keys + 1;
        let records = match state
            .metadata
            .list_objects(bucket, prefix, marker, fetch_limit)
            .await
        {
            Ok(r) => r,
            Err(e) => return internal_error_response(e, resource),
        };
        let is_truncated = records.len() as u32 > max_keys;
        let records = if is_truncated {
            &records[..max_keys as usize]
        } else {
            &records[..]
        };
        let contents: Vec<ListEntry> = records.iter().map(|r| record_to_list_entry(r, true)).collect();
        let nm = if is_truncated {
            records.last().map(|r| r.key.clone())
        } else {
            None
        };
        (contents, vec![], is_truncated, nm)
    };

    let next_marker = next_marker_owned.as_deref();

    // Apply URL encoding if requested.
    let (contents, common_prefixes) = if encoding_type == Some("url") {
        let enc_contents: Vec<ListEntry> = contents
            .into_iter()
            .map(|mut e| {
                e.key = s3_url_encode(&e.key);
                e
            })
            .collect();
        let enc_prefixes: Vec<String> = common_prefixes
            .into_iter()
            .map(|p| s3_url_encode(&p))
            .collect();
        (enc_contents, enc_prefixes)
    } else {
        (contents, common_prefixes)
    };

    let xml_params = ListBucketV1ResultParams {
        name: bucket,
        prefix,
        delimiter,
        marker,
        next_marker,
        max_keys,
        is_truncated,
        contents: &contents,
        common_prefixes: &common_prefixes,
        encoding_type,
    };

    let xml = xml_types::list_bucket_v1_result(&xml_params);
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/xml")
        .body(Body::from(xml))
        .expect("build list_objects_v1 response")
}

/// Handles ListObjectVersions requests.
///
/// Returns all object versions and delete markers with real version IDs.
async fn list_object_versions(
    state: AppState,
    bucket: &str,
    resource: &str,
    params: &[(String, String)],
) -> Response {
    let get_param = |name: &str| -> Option<&str> {
        params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };

    // Check bucket exists.
    match state.metadata.head_bucket(bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, resource));
        }
        Err(e) => return internal_error_response(e, resource),
    }

    let prefix = get_param("prefix");
    let delimiter = get_param("delimiter").filter(|d| !d.is_empty());
    let key_marker = get_param("key-marker");
    let version_id_marker = get_param("version-id-marker");

    let max_keys: u32 = match get_param("max-keys") {
        Some(s) => match s.parse() {
            Ok(n) if n <= 1000 => n,
            Ok(_) => 1000,
            Err(_) => {
                return s3_error_response(S3Error::with_message(
                    S3ErrorCode::InvalidArgument,
                    "Invalid value for max-keys",
                    resource,
                ));
            }
        },
        None => 1000,
    };

    let page = match delimiter {
        Some(delim) => {
            list_versions_grouped(&state, bucket, prefix, delim, key_marker, version_id_marker, max_keys)
                .await
        }
        None => list_versions_flat(&state, bucket, prefix, key_marker, version_id_marker, max_keys).await,
    };
    let page = match page {
        Ok(page) => page,
        Err(e) => return internal_error_response(e, resource),
    };

    let (next_key_marker, next_version_id_marker) = match &page.next {
        Some(VersionsMarker::Version { key, version_id }) => (Some(key.as_str()), Some(version_id.as_str())),
        Some(VersionsMarker::Prefix(prefix)) => (Some(prefix.as_str()), None),
        None => (None, None),
    };
    let xml = xml_types::list_versions_result(
        bucket,
        prefix,
        delimiter,
        key_marker,
        version_id_marker,
        max_keys,
        page.next.is_some(),
        &page.entries,
        &page.common_prefixes,
        next_key_marker,
        next_version_id_marker,
    );
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/xml")
        .body(Body::from(xml))
        .expect("build list_object_versions response")
}

/// One page of ListObjectVersions.
struct VersionsPage {
    entries: Vec<ObjectRecord>,
    common_prefixes: Vec<String>,
    /// Where the next page starts; `None` when the listing is complete.
    next: Option<VersionsMarker>,
}

/// The NextKeyMarker / NextVersionIdMarker of a truncated page.
enum VersionsMarker {
    /// The page ended on a version: `"null"` names the null version.
    Version { key: String, version_id: String },
    /// The page ended on a common prefix: the next page starts after every
    /// key under it, so there is no version id.
    Prefix(String),
}

impl VersionsMarker {
    fn after(record: &ObjectRecord) -> Self {
        VersionsMarker::Version {
            key: record.key.clone(),
            version_id: record.version_id.clone().unwrap_or_else(|| "null".to_string()),
        }
    }
}

/// ListObjectVersions without a delimiter: `max_keys + 1` versions tell
/// whether the page is truncated.
async fn list_versions_flat(
    state: &AppState,
    bucket: &str,
    prefix: Option<&str>,
    key_marker: Option<&str>,
    version_id_marker: Option<&str>,
    max_keys: u32,
) -> Result<VersionsPage, ArcaError> {
    let mut entries = state
        .metadata
        .list_object_versions(bucket, prefix, key_marker, version_id_marker, max_keys + 1)
        .await?;
    let next = if entries.len() as u32 > max_keys {
        entries.truncate(max_keys as usize);
        entries.last().map(VersionsMarker::after)
    } else {
        None
    };
    Ok(VersionsPage { entries, common_prefixes: Vec::new(), next })
}

/// ListObjectVersions with a delimiter: the versions of every key that has
/// `delim` after `prefix` roll up into one common prefix, as in ListObjects
/// (see `delimited`). A page that ends on a common prefix hands it out as the
/// next key marker, with no version id marker.
async fn list_versions_grouped(
    state: &AppState,
    bucket: &str,
    prefix: Option<&str>,
    delim: &str,
    key_marker: Option<&str>,
    version_id_marker: Option<&str>,
    max_keys: u32,
) -> Result<VersionsPage, ArcaError> {
    let listed = list_delimited(prefix.unwrap_or(""), delim, key_marker, max_keys, |from| async move {
        match from {
            ListFrom::Start => {
                state
                    .metadata
                    .list_object_versions(bucket, prefix, key_marker, version_id_marker, LIST_BATCH)
                    .await
            }
            ListFrom::After(last) => {
                let position = VersionPosition::of(&last);
                state
                    .metadata
                    .list_object_versions_from(bucket, prefix, Some(&last.key), Some(&position), LIST_BATCH)
                    .await
            }
            ListFrom::PastPrefix(cp) => {
                state
                    .metadata
                    .list_object_versions_from(bucket, prefix, Some(&past_prefix(&cp)), None, LIST_BATCH)
                    .await
            }
        }
    })
    .await?;

    let next = if listed.truncated {
        listed.items.last().map(|item| match item {
            Listed::Record(record) => VersionsMarker::after(record),
            Listed::Prefix(cp) => VersionsMarker::Prefix(cp.clone()),
        })
    } else {
        None
    };
    let mut page = VersionsPage { entries: Vec::new(), common_prefixes: Vec::new(), next };
    for item in listed.items {
        match item {
            Listed::Record(record) => page.entries.push(record),
            Listed::Prefix(cp) => page.common_prefixes.push(cp),
        }
    }
    Ok(page)
}

/// ListObjects (V1 and V2) with a delimiter, grouped by `delimited`.
async fn list_objects_delimited(
    state: &AppState,
    bucket: &str,
    prefix: Option<&str>,
    delim: &str,
    start_after: Option<&str>,
    max_keys: u32,
) -> Result<DelimitedPage, ArcaError> {
    list_delimited(prefix.unwrap_or(""), delim, start_after, max_keys, |from| {
        let cursor = match from {
            ListFrom::Start => start_after.map(str::to_string),
            ListFrom::After(last) => Some(last.key),
            ListFrom::PastPrefix(cp) => Some(past_prefix(&cp)),
        };
        async move { state.metadata.list_objects(bucket, prefix, cursor.as_deref(), LIST_BATCH).await }
    })
    .await
}

/// The key or common prefix of a listed item: what the next page resumes after.
fn listed_key(item: &Listed) -> &str {
    match item {
        Listed::Record(record) => &record.key,
        Listed::Prefix(cp) => cp,
    }
}

/// Splits listed items into the `Contents` and `CommonPrefixes` of a
/// ListObjects response, each in key order.
fn split_listed(items: Vec<Listed>, fetch_owner: bool) -> (Vec<ListEntry>, Vec<String>) {
    let mut contents = Vec::new();
    let mut prefixes = Vec::new();
    for item in items {
        match item {
            Listed::Record(record) => contents.push(record_to_list_entry(&record, fetch_owner)),
            Listed::Prefix(cp) => prefixes.push(cp),
        }
    }
    (contents, prefixes)
}

/// Handles ListMultipartUploads requests (`GET /{bucket}?uploads`).
async fn list_multipart_uploads(
    state: AppState,
    bucket: &str,
    resource: &str,
    params: &[(String, String)],
) -> Response {
    let get_param = |name: &str| -> Option<&str> {
        params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };

    // Check bucket exists.
    match state.metadata.head_bucket(bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, resource));
        }
        Err(e) => return internal_error_response(e, resource),
    }

    let prefix = get_param("prefix");
    let key_marker = get_param("key-marker");
    let upload_id_marker = get_param("upload-id-marker");

    let max_uploads: u32 = match get_param("max-uploads") {
        Some(s) => match s.parse() {
            Ok(n) if n <= 1000 => n,
            Ok(_) => 1000,
            Err(_) => {
                return s3_error_response(S3Error::with_message(
                    S3ErrorCode::InvalidArgument,
                    "Invalid value for max-uploads",
                    resource,
                ));
            }
        },
        None => 1000,
    };

    let fetch_limit = max_uploads + 1;
    let uploads = match state
        .metadata
        .list_multipart_uploads(bucket, prefix, key_marker, upload_id_marker, fetch_limit)
        .await
    {
        Ok(r) => r,
        Err(e) => return internal_error_response(e, resource),
    };

    let is_truncated = uploads.len() as u32 > max_uploads;
    let uploads = if is_truncated {
        &uploads[..max_uploads as usize]
    } else {
        &uploads[..]
    };

    let (next_key_marker, next_upload_id_marker) = if is_truncated {
        uploads.last().map(|u| (u.key.as_str(), u.upload_id.as_str())).unzip()
    } else {
        (None, None)
    };

    let xml = xml_types::list_multipart_uploads_result(
        bucket,
        prefix,
        key_marker,
        upload_id_marker,
        max_uploads,
        is_truncated,
        uploads,
        next_key_marker,
        next_upload_id_marker,
    );
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/xml")
        .body(Body::from(xml))
        .expect("build list_multipart_uploads response")
}

/// Handles PutBucketEncryption requests.
async fn put_bucket_encryption(
    state: AppState,
    bucket: &str,
    resource: &str,
    request: axum::extract::Request,
) -> Response {
    // Reject if no encryption key is configured on the server.
    if state.plain_blob.is_none() {
        return s3_error_response(S3Error::with_message(
            S3ErrorCode::InvalidArgument,
            "Server-side encryption is not available: no master key configured in [encryption] section",
            resource,
        ));
    }

    // Check bucket exists.
    match state.metadata.head_bucket(bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, resource));
        }
        Err(e) => return internal_error_response(e, resource),
    }

    // Read and parse XML body.
    let body_bytes = match axum::body::to_bytes(request.into_body(), 65_536).await {
        Ok(b) => b,
        Err(_) => {
            return s3_error_response(S3Error::with_message(
                S3ErrorCode::InvalidArgument,
                "Request body too large or invalid",
                resource,
            ));
        }
    };
    let body_str = match std::str::from_utf8(&body_bytes) {
        Ok(s) => s,
        Err(_) => {
            return s3_error_response(S3Error::with_message(
                S3ErrorCode::InvalidArgument,
                "Request body is not valid UTF-8",
                resource,
            ));
        }
    };

    // Parse <SSEAlgorithm> from the XML body.
    // We accept only AES256 (the only algorithm Arca supports).
    let algorithm = parse_sse_algorithm(body_str);
    let algorithm = match algorithm {
        Some(algo) if algo == "AES256" => algo,
        Some(algo) => {
            return s3_error_response(S3Error::with_message(
                S3ErrorCode::InvalidArgument,
                &format!("Unsupported SSE algorithm: {algo}"),
                resource,
            ));
        }
        None => {
            return s3_error_response(S3Error::with_message(
                S3ErrorCode::MalformedXML,
                "Missing SSEAlgorithm element",
                resource,
            ));
        }
    };

    match state
        .metadata
        .set_bucket_config(bucket, "encryption_algorithm", &algorithm)
        .await
    {
        Ok(()) => {
            state.invalidate_bucket_encryption_cache(bucket);
            Response::builder()
                .status(StatusCode::OK)
                .body(Body::empty())
                .expect("build put_bucket_encryption response")
        }
        Err(e) => internal_error_response(e, resource),
    }
}

/// Handles PutBucketCompression (Arca extension).
///
/// Expected XML body:
/// ```xml
/// <CompressionConfiguration>
///   <Algorithm>zstd</Algorithm>
///   <Level>3</Level>  <!-- optional -->
/// </CompressionConfiguration>
/// ```
///
/// Presence of the configuration = compression enabled for the bucket.
/// To disable, call `DELETE /{bucket}?compression`.
async fn put_bucket_compression(
    state: AppState,
    bucket: &str,
    resource: &str,
    request: axum::extract::Request,
) -> Response {
    match state.metadata.head_bucket(bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, resource)),
        Err(e) => return internal_error_response(e, resource),
    }

    let body_bytes = match axum::body::to_bytes(request.into_body(), 65_536).await {
        Ok(b) => b,
        Err(_) => {
            return s3_error_response(S3Error::with_message(
                S3ErrorCode::InvalidArgument,
                "Request body too large or invalid",
                resource,
            ));
        }
    };
    let body_str = match std::str::from_utf8(&body_bytes) {
        Ok(s) => s,
        Err(_) => {
            return s3_error_response(S3Error::with_message(
                S3ErrorCode::InvalidArgument,
                "Request body is not valid UTF-8",
                resource,
            ));
        }
    };

    let algorithm = extract_xml_leaf(body_str, "Algorithm")
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "auto".to_string());
    let level = extract_xml_leaf(body_str, "Level").and_then(|v| v.trim().parse::<i32>().ok());

    // Validate algorithm name.
    if !matches!(
        algorithm.as_str(),
        "auto" | "zstd" | "lz4" | "snappy" | "gzip" | "brotli" | "xz"
    ) {
        return s3_error_response(S3Error::with_message(
            S3ErrorCode::InvalidArgument,
            &format!("Unsupported compression algorithm: {algorithm}"),
            resource,
        ));
    }

    let json = serde_json::json!({
        "algorithm": algorithm,
        "level": level,
    });

    match state
        .metadata
        .set_bucket_config(bucket, "compression", &json.to_string())
        .await
    {
        Ok(()) => {
            state.invalidate_bucket_compression_cache(bucket);
            Response::builder()
                .status(StatusCode::OK)
                .body(Body::empty())
                .expect("build put_bucket_compression response")
        }
        Err(e) => internal_error_response(e, resource),
    }
}

/// Minimal leaf-element extractor: returns the text between the first
/// matching `<Tag>...</Tag>` pair (case-sensitive). Good enough for the
/// tiny, fixed schema we expose.
fn extract_xml_leaf(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let rest = &xml[start..];
    let end_rel = rest.find(&close)?;
    Some(rest[..end_rel].to_string())
}

/// Handles `PUT /{bucket}?versioning`.
///
/// Parses the `<VersioningConfiguration><Status>...</Status></VersioningConfiguration>`
/// XML body and stores the versioning state in bucket_config.
async fn put_bucket_versioning(
    state: AppState,
    bucket: &str,
    resource: &str,
    request: axum::extract::Request,
) -> Response {
    // Check bucket exists.
    match state.metadata.head_bucket(bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, resource));
        }
        Err(e) => return internal_error_response(e, resource),
    }

    // Read and parse XML body.
    let body_bytes = match axum::body::to_bytes(request.into_body(), 65_536).await {
        Ok(b) => b,
        Err(_) => {
            return s3_error_response(S3Error::with_message(
                S3ErrorCode::InvalidArgument,
                "Request body too large or invalid",
                resource,
            ));
        }
    };
    let body_str = match std::str::from_utf8(&body_bytes) {
        Ok(s) => s,
        Err(_) => {
            return s3_error_response(S3Error::with_message(
                S3ErrorCode::InvalidArgument,
                "Request body is not valid UTF-8",
                resource,
            ));
        }
    };

    // Parse <Status> from the XML body.
    let status = parse_versioning_status(body_str);
    match status.as_deref() {
        Some("Enabled") | Some("Suspended") => {
            // Object Lock prevents versioning suspension
            if status.as_deref() == Some("Suspended") {
                if let Ok(Some(_)) = state.metadata.get_bucket_config(bucket, "object_lock").await {
                    return s3_error_response(S3Error::with_message(
                        S3ErrorCode::InvalidBucketState,
                        "Cannot suspend versioning on a bucket with Object Lock enabled",
                        resource,
                    ));
                }
            }
            match state
                .metadata
                .set_bucket_config(bucket, "versioning", status.as_deref().unwrap())
                .await
            {
                Ok(()) => {
                    state.invalidate_bucket_versioning_cache(bucket);
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(Body::empty())
                        .expect("build put_bucket_versioning response")
                }
                Err(e) => internal_error_response(e, resource),
            }
        }
        _ => s3_error_response(S3Error::with_message(
            S3ErrorCode::MalformedXML,
            "Invalid or missing Status element (expected Enabled or Suspended)",
            resource,
        )),
    }
}

/// Parses the Status value from a PutBucketVersioning XML body.
fn parse_versioning_status(xml: &str) -> Option<String> {
    let start_tag = "<Status>";
    let end_tag = "</Status>";
    let start = xml.find(start_tag)? + start_tag.len();
    let end = xml[start..].find(end_tag)? + start;
    Some(xml[start..end].trim().to_string())
}

/// Parses the SSEAlgorithm value from a PutBucketEncryption XML body.
fn parse_sse_algorithm(xml: &str) -> Option<String> {
    // Simple extraction — look for <SSEAlgorithm>...</SSEAlgorithm>.
    let start_tag = "<SSEAlgorithm>";
    let end_tag = "</SSEAlgorithm>";
    let start = xml.find(start_tag)? + start_tag.len();
    let end = xml[start..].find(end_tag)? + start;
    Some(xml[start..end].trim().to_string())
}

/// Converts an `ObjectRecord` to a `ListEntry` for XML output.
fn record_to_list_entry(record: &ObjectRecord, fetch_owner: bool) -> ListEntry {
    let owner = if record.owner.is_empty() { "root" } else { &record.owner };
    ListEntry {
        key: record.key.clone(),
        last_modified: record.last_modified,
        etag: record.etag.clone(),
        size: record.size,
        storage_class: record.storage_class.clone(),
        owner_id: if fetch_owner { Some(owner.to_string()) } else { None },
        owner_display_name: if fetch_owner { Some(owner.to_string()) } else { None },
    }
}

/// HEAD /{bucket} — HeadBucket
pub async fn head_bucket(
    State(state): State<AppState>,
    Path(bucket): Path<String>,
) -> Response {
    let resource = format!("/{bucket}");
    match state.metadata.head_bucket(&bucket).await {
        Ok(Some(_)) => {
            let region = effective_region(&state, Some(&bucket)).await;
            Response::builder()
                .status(StatusCode::OK)
                .header("x-amz-bucket-region", region)
                .body(axum::body::Body::empty())
                .expect("build head bucket response")
        }
        Ok(None) => {
            let err = S3Error::new(S3ErrorCode::NoSuchBucket, &resource);
            s3_error_response(err)
        }
        Err(e) => internal_error_response(e, &resource),
    }
}

/// PUT /{bucket} — CreateBucket or other bucket-level PUT operations.
///
/// S3 overloads `PUT /{bucket}` with query parameters for versioning,
/// logging, lifecycle, etc. We dispatch unimplemented operations to 501.
pub async fn create_bucket(
    State(state): State<AppState>,
    Path(bucket): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let resource = format!("/{bucket}");
    let owner = crate::middleware::identity::requester_username(request.extensions());
    let operation = BucketPut::classify(request.uri().query().unwrap_or(""));

    // PutBucketEncryption
    if operation == BucketPut::Encryption {
        return put_bucket_encryption(state, &bucket, &resource, request).await;
    }

    // PutBucketCompression (Arca extension)
    if operation == BucketPut::Compression {
        return put_bucket_compression(state, &bucket, &resource, request).await;
    }

    // PutBucketVersioning
    if operation == BucketPut::Versioning {
        return put_bucket_versioning(state, &bucket, &resource, request).await;
    }

    // PutBucketTagging
    if operation == BucketPut::Tagging {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource)),
            Err(e) => return internal_error_response(e, &resource),
        }
        let body_bytes = match axum::body::to_bytes(request.into_body(), 64 * 1024).await {
            Ok(b) => b,
            Err(_) => return s3_error_response(S3Error::new(S3ErrorCode::InvalidRequest, &resource)),
        };
        let xml_str = String::from_utf8_lossy(&body_bytes);
        let tags = match arca_core::s3::xml_types::parse_tagging_xml(&xml_str) {
            Ok(t) => t,
            Err(e) => return s3_error_response(e),
        };
        match state.metadata.put_bucket_tags(&bucket, &tags).await {
            Ok(()) => {
                return Response::builder()
                    .status(StatusCode::OK)
                    .body(Body::empty())
                    .expect("build put_bucket_tagging response");
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // PutBucketReplication
    if operation == BucketPut::Replication {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource)),
            Err(e) => return internal_error_response(e, &resource),
        }

        // Source bucket MUST have versioning Enabled (mirrors AWS CRR semantics).
        let versioning = match state.metadata.get_bucket_config(&bucket, "versioning").await {
            Ok(v) => v,
            Err(e) => return internal_error_response(e, &resource),
        };
        if versioning.as_deref() != Some("Enabled") {
            return s3_error_response(S3Error::with_message(
                S3ErrorCode::InvalidRequest,
                "Replication requires versioning to be Enabled on the source bucket",
                &resource,
            ));
        }

        let body_bytes = match axum::body::to_bytes(request.into_body(), 64 * 1024).await {
            Ok(b) => b,
            Err(_) => return s3_error_response(S3Error::new(S3ErrorCode::InvalidRequest, &resource)),
        };
        let xml_str = String::from_utf8_lossy(&body_bytes);
        let config = match arca_core::s3::replication::parse_replication_configuration_xml(&xml_str) {
            Ok(c) => c,
            Err(e) => return s3_error_response(e),
        };
        let json_str = match serde_json::to_string(&config) {
            Ok(s) => s,
            Err(e) => {
                return internal_error_response(
                    arca_core::error::ArcaError::Internal(e.to_string()),
                    &resource,
                );
            }
        };
        match state
            .metadata
            .set_bucket_config(&bucket, "replication_configuration", &json_str)
            .await
        {
            Ok(()) => {
                state.invalidate_bucket_replication_cache(&bucket);
                return Response::builder()
                    .status(StatusCode::OK)
                    .body(Body::empty())
                    .expect("build put_bucket_replication response");
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // PutBucketLifecycleConfiguration
    if operation == BucketPut::Lifecycle {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource)),
            Err(e) => return internal_error_response(e, &resource),
        }
        let body_bytes = match axum::body::to_bytes(request.into_body(), 64 * 1024).await {
            Ok(b) => b,
            Err(_) => return s3_error_response(S3Error::new(S3ErrorCode::InvalidRequest, &resource)),
        };
        let xml_str = String::from_utf8_lossy(&body_bytes);
        let config = match arca_core::s3::lifecycle::parse_lifecycle_configuration_xml(&xml_str) {
            Ok(c) => c,
            Err(e) => return s3_error_response(e),
        };
        let json_str = match serde_json::to_string(&config) {
            Ok(s) => s,
            Err(e) => {
                return internal_error_response(
                    arca_core::error::ArcaError::Internal(e.to_string()),
                    &resource,
                );
            }
        };
        match state.metadata.set_bucket_config(&bucket, "lifecycle_rules", &json_str).await {
            Ok(()) => {
                return Response::builder()
                    .status(StatusCode::OK)
                    .body(Body::empty())
                    .expect("build put_bucket_lifecycle response");
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // PutObjectLockConfiguration
    if operation == BucketPut::ObjectLock {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource)),
            Err(e) => return internal_error_response(e, &resource),
        }
        // Object Lock is normally enabled at bucket creation. As a pragmatic
        // relaxation, we also allow it on existing buckets that are still empty:
        // without any objects there is nothing a late enable could weaken.
        let existing_lock = state.metadata.get_bucket_config(&bucket, "object_lock").await.unwrap_or(None);
        if existing_lock.is_none() {
            let empty = match state.metadata.bucket_is_empty(&bucket).await {
                Ok(v) => v,
                Err(e) => return internal_error_response(e, &resource),
            };
            if !empty {
                return s3_error_response(S3Error::with_message(
                    S3ErrorCode::InvalidBucketState,
                    "Object Lock configuration can only be enabled on empty buckets or at bucket creation",
                    &resource,
                ));
            }
        }

        let body_bytes = match axum::body::to_bytes(request.into_body(), 64 * 1024).await {
            Ok(b) => b,
            Err(_) => return s3_error_response(S3Error::new(S3ErrorCode::InvalidRequest, &resource)),
        };
        let xml_str = String::from_utf8_lossy(&body_bytes);
        let config = match arca_core::s3::object_lock::parse_object_lock_configuration_xml(&xml_str) {
            Ok(c) => c,
            Err(e) => return s3_error_response(e),
        };
        // Once Object Lock is enabled, it cannot be disabled
        // (but the default retention can be changed)
        let json_str = match serde_json::to_string(&config) {
            Ok(s) => s,
            Err(e) => {
                return internal_error_response(
                    arca_core::error::ArcaError::Internal(e.to_string()),
                    &resource,
                );
            }
        };
        // Auto-enable versioning if not already enabled
        let versioning = state.metadata.get_bucket_config(&bucket, "versioning").await.unwrap_or(None);
        if versioning.as_deref() != Some("Enabled") {
            if let Err(e) = state.metadata.set_bucket_config(&bucket, "versioning", "Enabled").await {
                return internal_error_response(e, &resource);
            }
            state.invalidate_bucket_versioning_cache(&bucket);
        }
        match state.metadata.set_bucket_config(&bucket, "object_lock", &json_str).await {
            Ok(()) => {
                return Response::builder()
                    .status(StatusCode::OK)
                    .body(Body::empty())
                    .expect("build put_object_lock response");
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // PutBucketNotificationConfiguration
    if operation == BucketPut::Notification {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource)),
            Err(e) => return internal_error_response(e, &resource),
        }
        let body_bytes = match axum::body::to_bytes(request.into_body(), 64 * 1024).await {
            Ok(b) => b,
            Err(_) => return s3_error_response(S3Error::new(S3ErrorCode::InvalidRequest, &resource)),
        };
        let xml_str = String::from_utf8_lossy(&body_bytes);
        let config = match arca_core::s3::notification::parse_notification_configuration_xml(&xml_str) {
            Ok(c) => c,
            Err(e) => return s3_error_response(e),
        };
        // Empty PUT removes the notification configuration (S3 has no Delete operation for this).
        if config.is_empty() {
            if let Err(e) =
                state.metadata.delete_bucket_config(&bucket, "notification_configuration").await
            {
                return internal_error_response(e, &resource);
            }
            return Response::builder()
                .status(StatusCode::OK)
                .body(Body::empty())
                .expect("build put_bucket_notification response");
        }
        let json_str = match serde_json::to_string(&config) {
            Ok(s) => s,
            Err(e) => {
                return internal_error_response(
                    arca_core::error::ArcaError::Internal(e.to_string()),
                    &resource,
                );
            }
        };
        match state.metadata.set_bucket_config(&bucket, "notification_configuration", &json_str).await {
            Ok(()) => {
                return Response::builder()
                    .status(StatusCode::OK)
                    .body(Body::empty())
                    .expect("build put_bucket_notification response");
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // TECHDEBT(TD-007): Unimplemented bucket-level PUT operations return 501.
    if operation == BucketPut::Unimplemented {
        return not_implemented_response(&resource);
    }

    debug_assert_eq!(operation, BucketPut::CreateBucket);
    // Validate bucket name
    if let Err(e) = validate_bucket_name(&bucket) {
        return s3_error_response(e);
    }

    match state.metadata.create_bucket_owned(&bucket, &owner).await {
        Ok(()) => {
            // If x-amz-bucket-object-lock-enabled: true, enable Object Lock + versioning
            let lock_enabled = request
                .headers()
                .get("x-amz-bucket-object-lock-enabled")
                .and_then(|v| v.to_str().ok())
                .map(|v| v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
            if lock_enabled {
                let lock_config = arca_core::s3::object_lock::ObjectLockConfiguration {
                    enabled: true,
                    default_retention: None,
                };
                // A bucket asked for with Object Lock must never exist without
                // it: if either setting cannot be stored, undo the creation
                // (best effort, the bucket is still empty) and fail.
                let configured = match serde_json::to_string(&lock_config) {
                    Ok(json) => {
                        match state.metadata.set_bucket_config(&bucket, "object_lock", &json).await {
                            Ok(()) => state
                                .metadata
                                .set_bucket_config(&bucket, "versioning", "Enabled")
                                .await,
                            Err(e) => Err(e),
                        }
                    }
                    Err(e) => Err(ArcaError::Internal(e.to_string())),
                };
                if let Err(e) = configured {
                    if let Err(undo) = state.metadata.delete_bucket(&bucket).await {
                        tracing::error!(
                            bucket = %bucket, error = %undo,
                            "could not remove a bucket created without its Object Lock settings"
                        );
                    }
                    return internal_error_response(e, &resource);
                }
                state.invalidate_bucket_versioning_cache(&bucket);
            }
            Response::builder()
                .status(StatusCode::OK)
                .header("Location", format!("/{bucket}"))
                .body(axum::body::Body::empty())
                .expect("build create bucket response")
        }
        Err(arca_core::ArcaError::S3(ref s3err))
            if s3err.code == S3ErrorCode::BucketAlreadyOwnedByYou =>
        {
            // Idempotent: re-creating a bucket you own returns 200 (not 409).
            Response::builder()
                .status(StatusCode::OK)
                .header("Location", format!("/{bucket}"))
                .body(axum::body::Body::empty())
                .expect("build create bucket response")
        }
        Err(e) => internal_error_response(e, &resource),
    }
}

/// DELETE /{bucket} — DeleteBucket, DeleteBucketEncryption, or DeleteBucketTagging.
pub async fn delete_bucket(
    State(state): State<AppState>,
    Path(bucket): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let resource = format!("/{bucket}");
    let operation = BucketDelete::classify(request.uri().query().unwrap_or(""));

    // DeleteBucketTagging
    if operation == BucketDelete::Tagging {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource)),
            Err(e) => return internal_error_response(e, &resource),
        }
        match state.metadata.delete_bucket_tags(&bucket).await {
            Ok(_) => {
                return Response::builder()
                    .status(StatusCode::NO_CONTENT)
                    .body(Body::empty())
                    .expect("build delete_bucket_tagging response");
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // DeleteBucketCompression (Arca extension)
    if operation == BucketDelete::Compression {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource)),
            Err(e) => return internal_error_response(e, &resource),
        }
        match state.metadata.delete_bucket_config(&bucket, "compression").await {
            Ok(_) => {
                state.invalidate_bucket_compression_cache(&bucket);
                return Response::builder()
                    .status(StatusCode::NO_CONTENT)
                    .body(Body::empty())
                    .expect("build delete_bucket_compression response");
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // DeleteBucketEncryption
    if operation == BucketDelete::Encryption {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource));
            }
            Err(e) => return internal_error_response(e, &resource),
        }
        match state.metadata.delete_bucket_config(&bucket, "encryption_algorithm").await {
            Ok(_) => {
                state.invalidate_bucket_encryption_cache(&bucket);
                return Response::builder()
                    .status(StatusCode::NO_CONTENT)
                    .body(Body::empty())
                    .expect("build delete_bucket_encryption response");
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // DeleteBucketReplication
    if operation == BucketDelete::Replication {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource)),
            Err(e) => return internal_error_response(e, &resource),
        }
        match state
            .metadata
            .delete_bucket_config(&bucket, "replication_configuration")
            .await
        {
            Ok(_) => {
                state.invalidate_bucket_replication_cache(&bucket);
                return Response::builder()
                    .status(StatusCode::NO_CONTENT)
                    .body(Body::empty())
                    .expect("build delete_bucket_replication response");
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // DeleteBucketLifecycleConfiguration
    if operation == BucketDelete::Lifecycle {
        match state.metadata.head_bucket(&bucket).await {
            Ok(Some(_)) => {}
            Ok(None) => return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource)),
            Err(e) => return internal_error_response(e, &resource),
        }
        match state.metadata.delete_bucket_config(&bucket, "lifecycle_rules").await {
            Ok(_) => {
                return Response::builder()
                    .status(StatusCode::NO_CONTENT)
                    .body(Body::empty())
                    .expect("build delete_bucket_lifecycle response");
            }
            Err(e) => return internal_error_response(e, &resource),
        }
    }

    // TECHDEBT(TD-007): a subresource Arca does not implement must not fall
    // through to DeleteBucket (`DELETE ?cors` would delete an empty bucket).
    if operation == BucketDelete::Unimplemented {
        return not_implemented_response(&resource);
    }
    debug_assert_eq!(operation, BucketDelete::DeleteBucket);

    // Check bucket exists.
    match state.metadata.head_bucket(&bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource));
        }
        Err(e) => return internal_error_response(e, &resource),
    }

    // Check bucket is empty (in a cluster, on every eligible peer too).
    match state.metadata.bucket_is_empty(&bucket).await {
        Ok(true) => {}
        Ok(false) => {
            return s3_error_response(S3Error::new(S3ErrorCode::BucketNotEmpty, &resource));
        }
        Err(e) => return internal_error_response(e, &resource),
    }

    if let Err(e) = abort_bucket_uploads(&state, &bucket).await {
        return internal_error_response(e, &resource);
    }

    match state.metadata.delete_bucket(&bucket).await {
        Ok(true) => {
            // A bucket recreated right away must not see the old settings.
            state.invalidate_bucket_encryption_cache(&bucket);
            state.invalidate_bucket_replication_cache(&bucket);
            state.invalidate_bucket_compression_cache(&bucket);
            state.invalidate_bucket_versioning_cache(&bucket);
            Response::builder()
                .status(StatusCode::NO_CONTENT)
                .body(axum::body::Body::empty())
                .expect("build delete bucket response")
        }
        Ok(false) => {
            let err = S3Error::new(S3ErrorCode::NoSuchBucket, &resource);
            s3_error_response(err)
        }
        Err(e) => internal_error_response(e, &resource),
    }
}

/// Aborts the unfinished multipart uploads of a bucket about to be deleted, as
/// AbortMultipartUpload does: deleting only their rows would leave the part
/// blobs on disk. Each upload is taken atomically, so a concurrent Complete
/// either finds it gone or has already consumed it.
async fn abort_bucket_uploads(state: &AppState, bucket: &str) -> Result<(), ArcaError> {
    loop {
        let uploads = state
            .metadata
            .list_multipart_uploads(bucket, None, None, None, 1000)
            .await?;
        if uploads.is_empty() {
            return Ok(());
        }
        for upload in &uploads {
            for part in state.metadata.delete_multipart_upload(&upload.upload_id).await? {
                if let Err(e) = state.blob.delete(&part.blob_id).await {
                    tracing::warn!(error = %e, blob_id = %part.blob_id, "Failed to delete part blob of a deleted bucket");
                }
            }
        }
    }
}

/// POST /{bucket} — DeleteObjects (dispatched when `?delete` is present).
pub async fn post_bucket(
    State(state): State<AppState>,
    Path(bucket): Path<String>,
    request: axum::extract::Request,
) -> Response {
    match BucketPost::classify(request.uri().query().unwrap_or("")) {
        BucketPost::DeleteObjects => delete_objects(state, bucket, request).await,
        BucketPost::Unimplemented => not_implemented_response(&format!("/{bucket}")),
    }
}

/// Builds the per-key `DeletePrecondition` for a `DeleteObjects` batch entry.
///
/// `Err(())` means a given field was present but failed to parse (bad date,
/// non-numeric size) — the old inline check treated that as an unconditional
/// precondition failure rather than silently ignoring it, preserved here.
/// Orphaned blobs a `DeleteObjects` request removes at the same time.
const BLOB_DELETE_CONCURRENCY: usize = 16;

fn build_batch_delete_precondition(obj: &xml_types::DeleteObject) -> Result<DeletePrecondition, ()> {
    // boto3 sends RFC 2822 format: "Sun, 09 Mar 2025 16:58:47 GMT".
    let if_match_last_modified = match &obj.last_modified_time {
        Some(s) => {
            let parsed = chrono::DateTime::parse_from_rfc2822(s)
                .or_else(|_| chrono::DateTime::parse_from_rfc3339(s));
            match parsed {
                Ok(dt) => Some(dt.with_timezone(&chrono::Utc)),
                Err(_) => return Err(()),
            }
        }
        None => None,
    };
    let if_match_size = match &obj.size {
        Some(s) => match s.parse::<u64>() {
            Ok(n) => Some(n),
            Err(_) => return Err(()),
        },
        None => None,
    };
    Ok(DeletePrecondition {
        if_match: obj.etag.clone(),
        if_match_last_modified,
        if_match_size,
        if_match_blob_id: None,
    })
}

/// Handles the DeleteObjects (`POST /{bucket}?delete`) operation.
async fn delete_objects(
    state: AppState,
    bucket: String,
    request: axum::extract::Request,
) -> Response {
    let resource = format!("/{bucket}");
    let marker_owner = crate::middleware::identity::requester_username(request.extensions());
    let (parts, body) = request.into_parts();

    // Read and parse XML body (1 MB limit).
    let body_bytes = match axum::body::to_bytes(body, 1_048_576).await {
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

    let delete_body = match xml_types::parse_delete_objects(body_str) {
        Ok(b) => b,
        Err(_) => {
            return s3_error_response(S3Error::with_message(
                S3ErrorCode::InvalidArgument,
                "Invalid Delete XML",
                &resource,
            ));
        }
    };

    // S3 limits DeleteObjects to 1 to 1000 keys.
    if delete_body.objects.is_empty() || delete_body.objects.len() > 1000 {
        return s3_error_response(S3Error::with_message(
            S3ErrorCode::MalformedXML,
            "The delete request must contain between 1 and 1000 objects",
            &resource,
        ));
    }

    // The auth middleware leaves this operation to us: `s3:DeleteObject` is
    // checked per key, as AWS does (`s3:DeleteObjectVersion` for an entry
    // naming a version). A caller who may delete none of the keys is refused
    // outright, before learning whether the bucket exists.
    let deletable: Vec<bool> = delete_body
        .objects
        .iter()
        .map(|obj| {
            use arca_core::policy::actions::{S3_DELETE_OBJECT, S3_DELETE_OBJECT_VERSION};
            let action =
                if obj.version_id.is_some() { S3_DELETE_OBJECT_VERSION } else { S3_DELETE_OBJECT };
            crate::authorize::is_authorized(
                &parts.extensions,
                action,
                &crate::authorize::object_arn(&bucket, &obj.key),
            )
        })
        .collect();
    if !deletable.contains(&true) {
        return s3_error_response(S3Error::new(S3ErrorCode::AccessDenied, &resource));
    }

    // Check bucket exists.
    match state.metadata.head_bucket(&bucket).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return s3_error_response(S3Error::new(S3ErrorCode::NoSuchBucket, &resource));
        }
        Err(e) => return internal_error_response(e, &resource),
    }

    // A cluster that refuses writes refuses the whole request, as
    // DeleteObject does: the service is unavailable, not each key. Answering
    // 200 with one error per key would hide the cause from clients that only
    // look at the status, and keep them from retrying.
    if let Some(cluster) = &state.cluster {
        if let Err(e) = cluster.check_write_gate() {
            return internal_error_response(e, &resource);
        }
    }

    let quiet = delete_body.quiet;

    /// What became of one key of the request, in request order.
    enum Outcome {
        Failed(DeleteErrorEntry),
        /// In the batch: its result comes from there, in the same order.
        Batched,
    }
    let precondition_failed = |obj: &xml_types::DeleteObject| DeleteErrorEntry {
        key: obj.key.clone(),
        version_id: obj.version_id.clone(),
        code: S3ErrorCode::PreconditionFailed.as_str().to_string(),
        message: "At least one of the pre-conditions you specified did not hold.".to_string(),
    };

    // Checks that need no write first, then every delete in one batch, which
    // the metadata backend applies in one transaction.
    let mut outcomes = Vec::with_capacity(delete_body.objects.len());
    let mut batch = Vec::new();
    for (obj, deletable) in delete_body.objects.iter().zip(deletable) {
        if !deletable {
            outcomes.push(Outcome::Failed(DeleteErrorEntry {
                key: obj.key.clone(),
                version_id: obj.version_id.clone(),
                code: S3ErrorCode::AccessDenied.as_str().to_string(),
                message: "Access Denied".to_string(),
            }));
            continue;
        }
        // Per-key conditional checks (ETag, LastModifiedTime, IfMatchSize),
        // evaluated authoritatively inside the batch below — no early
        // pre-filter, so a version-specific delete is checked against that
        // exact version rather than the bucket's current latest object.
        let Ok(pre) = build_batch_delete_precondition(obj) else {
            outcomes.push(Outcome::Failed(precondition_failed(obj)));
            continue;
        };
        // Object Lock enforcement: a locked version is never hard-deleted.
        if let Some(ref vid) = obj.version_id {
            if let Ok(Some(lock_record)) = state.metadata.get_object_version(&bucket, &obj.key, vid).await {
                if !lock_record.is_delete_marker {
                    if let Err(lock_err) = super::object::check_object_lock_allows_delete_batch(&lock_record) {
                        outcomes.push(Outcome::Failed(DeleteErrorEntry {
                            key: obj.key.clone(),
                            version_id: obj.version_id.clone(),
                            code: lock_err.code.as_str().to_string(),
                            message: lock_err.message,
                        }));
                        continue;
                    }
                }
            }
        }
        outcomes.push(Outcome::Batched);
        batch.push(BatchDeleteEntry {
            key: obj.key.clone(),
            version_id: obj.version_id.clone(),
            pre,
        });
    }
    let mut results = state
        .metadata
        .delete_objects_if(&bucket, &batch, &marker_owner)
        .await
        .into_iter();

    let mut deleted = Vec::new();
    let mut errors = Vec::new();
    let mut orphaned_blobs = Vec::new();
    for (obj, outcome) in delete_body.objects.iter().zip(outcomes) {
        let result = match outcome {
            Outcome::Failed(entry) => {
                errors.push(entry);
                continue;
            }
            Outcome::Batched => results.next().expect("one result per batch entry"),
        };
        match result {
            Ok(old) => {
                // The removed version's blob is now orphaned; a delete marker
                // (the record a versioned delete returns) has none.
                if let Some(ref old_record) = old {
                    if !old_record.is_delete_marker && !old_record.blob_id.0.is_empty() {
                        orphaned_blobs.push((obj.key.clone(), old_record.blob_id.clone()));
                    }
                }
                let is_dm = old.as_ref().map_or(false, |r| r.is_delete_marker);
                let entry = match obj.version_id {
                    // Version-specific delete: hard-removed that exact version.
                    Some(ref vid) => DeletedEntry {
                        key: obj.key.clone(),
                        version_id: Some(vid.clone()),
                        delete_marker: is_dm,
                        delete_marker_version_id: if is_dm { Some(vid.clone()) } else { None },
                    },
                    // In versioned buckets, the delete returns the new delete marker.
                    None => DeletedEntry {
                        key: obj.key.clone(),
                        version_id: old.as_ref().and_then(|r| r.version_id.clone()),
                        delete_marker: is_dm,
                        delete_marker_version_id: if is_dm {
                            old.as_ref().and_then(|r| r.version_id.clone())
                        } else {
                            None
                        },
                    },
                };
                deleted.push(entry);
            }
            Err(ArcaError::S3(e)) if e.code == S3ErrorCode::PreconditionFailed => {
                errors.push(precondition_failed(obj));
            }
            // An S3 error keeps its code and message (e.g. the cluster losing
            // its write quorum during the batch); a deliberate refusal is not
            // a fault, its cause is logged by its owner.
            Err(ArcaError::S3(e)) => {
                if e.failure_class == FailureClass::Expected {
                    tracing::debug!(error = %e, key = %obj.key, "Object not deleted");
                } else {
                    tracing::error!(error = %e, key = %obj.key, "Error deleting object");
                }
                errors.push(DeleteErrorEntry {
                    key: obj.key.clone(),
                    version_id: obj.version_id.clone(),
                    code: e.code.as_str().to_string(),
                    message: e.message,
                });
            }
            Err(e) => {
                tracing::error!(error = %e, key = %obj.key, "Error deleting object");
                errors.push(DeleteErrorEntry {
                    key: obj.key.clone(),
                    version_id: obj.version_id.clone(),
                    code: S3ErrorCode::InternalError.as_str().to_string(),
                    message: "We encountered an internal error. Please try again.".to_string(),
                });
            }
        }
    }

    // The metadata is committed: remove the orphaned blobs, a few at a time.
    // A failure leaves an orphan for `arca gc`, never a client error.
    futures_util::stream::iter(orphaned_blobs)
        .for_each_concurrent(BLOB_DELETE_CONCURRENCY, |(key, blob_id)| {
            let state = &state;
            async move {
                if let Err(e) = state.blob.delete(&blob_id).await {
                    tracing::warn!(error = %e, key = %key, "Failed to delete blob for deleted object");
                    if let Some(ref m) = state.metrics_registry {
                        m.record_blob_delete_failure();
                    }
                }
            }
        })
        .await;

    // Emit notification events for each successfully deleted object
    for entry in &deleted {
        let event_name = if entry.delete_marker {
            "s3:ObjectRemoved:DeleteMarkerCreated"
        } else {
            "s3:ObjectRemoved:Delete"
        };
        state.emit_event(arca_core::s3::notification::S3Event {
            event_name: event_name.to_string(),
            bucket: bucket.clone(),
            key: entry.key.clone(),
            size: 0,
            etag: String::new(),
            version_id: entry.version_id.clone(),
            sequencer: uuid::Uuid::new_v4().simple().to_string(),
            user_identity: Some(marker_owner.clone()),
            source_ip: None,
            request_id: None,
            timestamp: chrono::Utc::now(),
        });
    }

    let xml = xml_types::delete_objects_result(&deleted, &errors, quiet);
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/xml")
        .body(Body::from(xml))
        .expect("build delete_objects response")
}


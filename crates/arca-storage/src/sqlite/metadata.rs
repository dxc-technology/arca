//! `MetadataStore` implementation for `SqliteStore`.

use arca_core::error::{ArcaError, S3Error, S3ErrorCode};
use arca_core::store::{
    BatchDeleteEntry, CompletedUpload, DeletePrecondition, MetadataStore, NoncurrentExpiry, VersionPosition, WritePrecondition,
};
use arca_core::types::{
    BlobId, BucketInfo, MultipartUploadRecord, ObjectPart, ObjectRecord, ObjectTagSet, PartRecord, StorageStats,
    VersioningState,
};
use std::collections::HashMap;
use chrono::DateTime;
use rusqlite::{params, Connection, OptionalExtension};

use super::{CachedSql, SqliteStore, TrError, WriteError};

/// Error type for the CAS-checked write closures (`put_object_if`,
/// `delete_object_if`, `delete_object_version_if`): distinguishes a refused
/// precondition (mapped to the matching S3 error, with nothing written: the
/// write's savepoint is rolled back) from any other database error (mapped
/// to `ArcaError::Internal`).
#[derive(Debug)]
enum CasError {
    // Only ever consumed via the `{other:?}` Debug format in `map_cas_result`.
    #[allow(dead_code)]
    Db(rusqlite::Error),
    Precondition(S3ErrorCode),
}

impl From<rusqlite::Error> for CasError {
    fn from(e: rusqlite::Error) -> Self {
        CasError::Db(e)
    }
}

/// Converts the result of a CAS-checked grouped write into `ArcaError`,
/// turning a refused precondition into the matching `S3Error` and anything
/// else into `ArcaError::Internal`.
fn map_cas_result<T>(
    result: Result<T, WriteError<CasError>>,
    op: &str,
    resource: &str,
) -> Result<T, ArcaError> {
    result.map_err(|e| match e {
        WriteError::Write(e) => cas_error(e, op, resource),
        WriteError::Group(msg) => ArcaError::Internal(format!("{op}: {msg}")),
    })
}

fn cas_error(e: CasError, op: &str, resource: &str) -> ArcaError {
    match e {
        CasError::Precondition(code) => ArcaError::S3(S3Error::new(code, resource)),
        CasError::Db(e) => ArcaError::Internal(format!("{op}: {e:?}")),
    }
}

/// Reads the bucket versioning state from `bucket_config`.
/// Called inside a synchronous `rusqlite::Connection` context.
fn get_versioning_state(conn: &Connection, bucket: &str) -> VersioningState {
    match conn.query_row_cached(
        "SELECT config_value FROM bucket_config WHERE bucket = ?1 AND config_key = 'versioning'",
        params![bucket],
        |row| row.get::<_, String>(0),
    ) {
        Ok(ref v) if v == "Enabled" => VersioningState::Enabled,
        Ok(ref v) if v == "Suspended" => VersioningState::Suspended,
        _ => VersioningState::Unversioned,
    }
}

/// Column list of the object SELECT queries that serve S3 requests: every
/// column except `parts`, the part layout of a multipart object, which can be
/// 10,000 entries and is read on demand (`get_object_parts`).
macro_rules! object_columns {
    () => {
        "bucket, key, blob_id, size, etag, content_type, last_modified, metadata, encryption_algorithm, encryption_key_id, owner, version_id, is_latest, is_delete_marker, retention_mode, retain_until_date, legal_hold_status, storage_class, checksum_algorithm, checksum_value, replication_status, is_tombstone, lock_updated_at, content_updated_at"
    };
}
const OBJECT_COLUMNS: &str = object_columns!();

/// [`OBJECT_COLUMNS`] plus the part layout and the tags, for the queries that read a row to
/// write it back or to hand it to a peer (`apply_remote_object`, the
/// replication manifest): leaving the layout out there would lose it.
const OBJECT_COLUMNS_FULL: &str = concat!(
    object_columns!(),
    ", parts, tags_updated_at, \
     (SELECT json_group_array(json_array(t.tag_key, t.tag_value)) FROM object_tags t \
      WHERE t.bucket = objects.bucket AND t.key = objects.key \
      AND t.version_id = COALESCE(objects.version_id, '')) AS tags"
);

/// The number of tags of the row's version, selected right after
/// [`OBJECT_COLUMNS`] (at [`TAG_COUNT_INDEX`]) so a GET or a HEAD gets its
/// `x-amz-tagging-count` from the object query itself, not from a second one.
const TAG_COUNT_COLUMN: &str = "(SELECT COUNT(*) FROM object_tags t \
     WHERE t.bucket = objects.bucket AND t.key = objects.key \
     AND t.version_id = COALESCE(objects.version_id, ''))";
const TAG_COUNT_INDEX: usize = 24;

/// Maps a row of `SELECT {OBJECT_COLUMNS}, {TAG_COUNT_COLUMN}`.
fn row_to_tagged_object(row: &rusqlite::Row) -> Result<(ObjectRecord, usize), rusqlite::Error> {
    let count: i64 = row.get(TAG_COUNT_INDEX)?;
    Ok((row_to_object_record(row)?, count as usize))
}

/// Deletes an upload and its parts inside `tx` and returns the parts that
/// were deleted (none when the upload is already gone).
fn take_upload(
    tx: &Connection,
    upload_id: &str,
) -> Result<Vec<PartRecord>, rusqlite::Error> {
    let parts = {
        let mut stmt = tx.prepare_cached(
            "SELECT upload_id, part_number, blob_id, size, etag, checksum_value, last_modified
             FROM parts WHERE upload_id = ?1",
        )?;
        let rows = stmt.query_map(params![upload_id], |row| Ok(row_to_part_record(row)))?;
        let mut parts = Vec::new();
        for row in rows {
            parts.push(row??);
        }
        parts
    };
    tx.execute_cached("DELETE FROM parts WHERE upload_id = ?1", params![upload_id])?;
    tx.execute_cached(
        "DELETE FROM multipart_uploads WHERE upload_id = ?1",
        params![upload_id],
    )?;
    Ok(parts)
}

/// Replaces the tags of one object version inside `tx`: `put_object_tags`,
/// and the tags a write gives its new version (`put_object_tagged_if`,
/// `complete_multipart_object_tagged`), in the same transaction as the row.
fn write_object_tags(
    tx: &Connection,
    bucket: &str,
    key: &str,
    version_id: &str,
    tags: &[(String, String)],
) -> Result<(), rusqlite::Error> {
    tx.execute_cached(
        "DELETE FROM object_tags WHERE bucket = ?1 AND key = ?2 AND version_id = ?3",
        params![bucket, key, version_id],
    )?;
    for (k, v) in tags {
        tx.execute_cached(
            "INSERT INTO object_tags (bucket, key, version_id, tag_key, tag_value)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![bucket, key, version_id, k, v],
        )?;
    }
    Ok(())
}

/// Changes the tags of an existing version inside `tx` and stamps its row, with
/// a fresh seq, so the change reaches the peers that miss the fan-out.
/// `received_at` is the time of a change made on another node, which is
/// ignored when this node's tags are as recent or it lacks the version.
fn change_object_tags(
    tx: &Connection,
    bucket: &str,
    key: &str,
    version_id: &str,
    tags: &[(String, String)],
    received_at: Option<DateTime<chrono::Utc>>,
) -> Result<(), rusqlite::Error> {
    let current = match tx.query_row_cached(
        "SELECT tags_updated_at FROM objects \
         WHERE bucket = ?1 AND key = ?2 AND version_id IS NULLIF(?3, '') AND is_tombstone = 0",
        params![bucket, key, version_id],
        |row| row.get::<_, Option<String>>(0),
    ) {
        Ok(at) => Some(at.as_deref().and_then(parse_utc)),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(e),
    };
    let updated_at = match (received_at, current) {
        (Some(_), None) => return Ok(()),
        (Some(at), Some(current)) if Some(at) <= current => return Ok(()),
        (Some(at), Some(_)) => at,
        (None, current) => ObjectTagSet::next_change(current.flatten()),
    };
    if current.is_some() {
        let seq = next_object_seq(tx)?;
        tx.execute_cached(
            "UPDATE objects SET tags_updated_at = ?4, seq = ?5 \
             WHERE bucket = ?1 AND key = ?2 AND version_id IS NULLIF(?3, '')",
            params![bucket, key, version_id, updated_at.to_rfc3339(), seq],
        )?;
    }
    write_object_tags(tx, bucket, key, version_id, tags)
}

/// Installs `record` as the new current version inside `tx`: the
/// authoritative CAS check, the versioning rules, the row and the `is_latest`
/// finalisation. Does not commit, so a caller can add statements that must
/// stand or fall with the object row (`complete_multipart_object`). Returns
/// the overwritten object, whose blob the caller must delete after the commit.
fn install_object(
    tx: &Connection,
    record: &mut ObjectRecord,
    pre: &WritePrecondition,
) -> Result<Option<ObjectRecord>, CasError> {
    // Authoritative CAS check, evaluated inside this transaction
    // so no concurrent writer can commit between the check and
    // the read. The handler's early check stays as a cheap early
    // reject; this check is authoritative.
    if !pre.is_empty() {
        let current = fetch_current_object(tx, &record.bucket, &record.key)?;
        if let Err(code) = pre.evaluate(current.as_ref()) {
            return Err(CasError::Precondition(code));
        }
    }

    let versioning = get_versioning_state(tx, &record.bucket);

    let metadata_json = serde_json::to_string(&record.metadata)
        .unwrap_or_else(|_| "{}".to_string());

    let old = match versioning {
        VersioningState::Unversioned => {
            // Find old, DELETE + INSERT. Tombstones of versions stay: the
            // bucket may be the recreation of a versioned one, and they are
            // what stops a returning node from re-inserting those versions.
            let old = fetch_latest_object(tx, &record.bucket, &record.key)?;
            tx.execute_cached(
                "DELETE FROM objects WHERE bucket = ?1 AND key = ?2
                 AND NOT (is_tombstone = 1 AND version_id IS NOT NULL)",
                params![record.bucket, record.key],
            )?;
            // Clean up tags from overwritten object
            tx.execute_cached(
                "DELETE FROM object_tags WHERE bucket = ?1 AND key = ?2",
                params![record.bucket, record.key],
            )?;
            record.version_id = None;
            record.is_latest = true;
            record.is_delete_marker = false;
            insert_object_row(tx, &record, &metadata_json)?;
            // The DELETE above removed every row of the key that can be
            // latest, so the new row already is: exactly what
            // recompute_is_latest would pick (it keeps the origin and the
            // cluster replicas agreeing, Phase 29 Risk #1), unless the row
            // is a tombstone, which never is latest.
            if record.is_tombstone {
                recompute_is_latest(tx, &record.bucket, &record.key)?;
            }
            old // old blob to clean up
        }
        VersioningState::Enabled => {
            // Mark current latest as not-latest.
            tx.execute_cached(
                "UPDATE objects SET is_latest = 0 WHERE bucket = ?1 AND key = ?2 AND is_latest = 1",
                params![record.bucket, record.key],
            )?;
            // Insert the new row with the version ID the caller proposed (the
            // one it already wrote in the sidecar), or a fresh one.
            record.version_id
                .get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
            record.is_latest = true;
            record.is_delete_marker = false;
            insert_object_row(tx, &record, &metadata_json)?;
            // Finalize is_latest deterministically (see Risk #1 above).
            recompute_is_latest(tx, &record.bucket, &record.key)?;
            None // keep old versions, no cleanup
        }
        VersioningState::Suspended => {
            // Delete existing null-version (if any) for cleanup.
            let old_null = fetch_null_version(tx, &record.bucket, &record.key)?;
            tx.execute_cached(
                "DELETE FROM objects WHERE bucket = ?1 AND key = ?2 AND version_id IS NULL",
                params![record.bucket, record.key],
            )?;
            // Clean up tags from old null-version
            tx.execute_cached(
                "DELETE FROM object_tags WHERE bucket = ?1 AND key = ?2 AND version_id = ''",
                params![record.bucket, record.key],
            )?;
            // Mark any remaining latest as not-latest.
            tx.execute_cached(
                "UPDATE objects SET is_latest = 0 WHERE bucket = ?1 AND key = ?2 AND is_latest = 1",
                params![record.bucket, record.key],
            )?;
            // Insert with NULL version_id.
            record.version_id = None;
            record.is_latest = true;
            record.is_delete_marker = false;
            insert_object_row(tx, &record, &metadata_json)?;
            // Finalize is_latest deterministically (see Risk #1 above).
            recompute_is_latest(tx, &record.bucket, &record.key)?;
            old_null // clean up old null-version blob
        }
    };

    Ok(old)
}

#[async_trait::async_trait]
impl MetadataStore for SqliteStore {
    async fn get_stats(&self) -> Result<StorageStats, ArcaError> {
        self.read_conn()
            .call(move |conn| {
                let stats = conn.query_row_cached(
                    "SELECT
                        (SELECT COUNT(*) FROM buckets),
                        (SELECT COUNT(*) FROM objects WHERE is_latest = 1 AND is_delete_marker = 0),
                        (SELECT COALESCE(SUM(size), 0) FROM objects WHERE is_latest = 1 AND is_delete_marker = 0)",
                    [],
                    |row| {
                        Ok(StorageStats {
                            bucket_count: row.get::<_, i64>(0)? as u64,
                            object_count: row.get::<_, i64>(1)? as u64,
                            total_size_bytes: row.get::<_, i64>(2)? as u64,
                        })
                    },
                )?;
                Ok(stats)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("get_stats: {e}")))
    }

    // -- Bucket operations --

    async fn list_buckets(&self) -> Result<Vec<BucketInfo>, ArcaError> {
        self.read_conn()
            .call(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT name, created_at, owner FROM buckets ORDER BY name",
                )?;
                let rows = stmt.query_map([], |row| Ok(row_to_bucket_info(row)))?;
                let mut buckets = Vec::new();
                for row in rows {
                    buckets.push(row??);
                }
                Ok(buckets)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("list_buckets: {e}")))
    }

    async fn create_bucket_owned(&self, name: &str, owner: &str) -> Result<(), ArcaError> {
        let name = name.to_string();
        let owner = owner.to_string();
        let name_for_err = name.clone();
        self.conn
            .call(move |conn| {
                conn.execute_cached(
                    "INSERT INTO buckets (name, created_at, owner) VALUES (?1, ?2, ?3)",
                    params![name, chrono::Utc::now().to_rfc3339(), owner],
                )?;
                Ok(())
            })
            .await
            .map_err(|e: TrError| {
                let msg = e.to_string();
                if msg.contains("UNIQUE constraint failed") {
                    ArcaError::S3(arca_core::S3Error::new(
                        arca_core::S3ErrorCode::BucketAlreadyOwnedByYou,
                        format!("/{name_for_err}"),
                    ))
                } else {
                    ArcaError::Internal(format!("create_bucket: {e}"))
                }
            })
    }

    async fn head_bucket(&self, name: &str) -> Result<Option<BucketInfo>, ArcaError> {
        let name = name.to_string();
        self.read_conn()
            .call(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT name, created_at, owner FROM buckets WHERE name = ?1",
                )?;
                let result = stmt.query_row(params![name], |row| Ok(row_to_bucket_info(row)));
                match result {
                    Ok(bucket) => Ok(Some(bucket?)),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(e) => Err(e.into()),
                }
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("head_bucket: {e}")))
    }

    // Everything that belongs to the bucket goes with it, so a bucket recreated
    // with the same name starts clean. Object tombstones stay (see
    // `bucket_is_empty`).
    async fn delete_bucket(&self, name: &str) -> Result<bool, ArcaError> {
        let name = name.to_string();
        self.write(move |tx| {
            for sql in [
                "DELETE FROM bucket_tags WHERE bucket = ?1",
                "DELETE FROM object_tags WHERE bucket = ?1",
                "DELETE FROM bucket_config WHERE bucket = ?1",
                "DELETE FROM parts WHERE upload_id IN
                     (SELECT upload_id FROM multipart_uploads WHERE bucket = ?1)",
                "DELETE FROM multipart_uploads WHERE bucket = ?1",
            ] {
                tx.execute_cached(sql, params![name])?;
            }
            let affected =
                tx.execute_cached("DELETE FROM buckets WHERE name = ?1", params![name])?;
            Ok(affected > 0)
        })
        .await
        .map_err(|e: WriteError<rusqlite::Error>| ArcaError::Internal(format!("delete_bucket: {e}")))
    }

    async fn bucket_is_empty(&self, name: &str) -> Result<bool, ArcaError> {
        let name = name.to_string();
        self.read_conn()
            .call(move |conn| {
                // EXISTS stops at the first row; COUNT(*) would read them all.
                // Cluster delete tombstones do not count: they are not objects, and
                // they stay until tombstone GC (the whole grace, longer while the
                // liveness guard holds), so counting them kept an emptied cluster
                // bucket from being deleted. DeleteBucket must leave them in place:
                // they are what stops a returning node's stale live copy from being
                // re-inserted by apply_remote_object, which would resurrect the object
                // if the bucket is recreated. Delete markers are objects and count.
                let any: bool = conn.query_row_cached(
                    "SELECT EXISTS(SELECT 1 FROM objects WHERE bucket = ?1 AND is_tombstone = 0)",
                    params![name],
                    |row| row.get(0),
                )?;
                Ok(!any)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("bucket_is_empty: {e}")))
    }

    // -- Object operations --

    async fn put_object_if(
        &self,
        record: &ObjectRecord,
        pre: &WritePrecondition,
    ) -> Result<(Option<ObjectRecord>, Option<String>), ArcaError> {
        self.put_object_tagged_if(record, pre, &[]).await
    }

    async fn put_object_tagged_if(
        &self,
        record: &ObjectRecord,
        pre: &WritePrecondition,
        tags: &[(String, String)],
    ) -> Result<(Option<ObjectRecord>, Option<String>), ArcaError> {
        let mut record = record.clone();
        let pre = pre.clone();
        let tags = tags.to_vec();
        let resource = format!("/{}/{}", record.bucket, record.key);
        let result = self
            .write(move |tx| -> Result<_, CasError> {
                record.tags = Some(ObjectTagSet::of_new_version(record.last_modified, &tags));
                let old = install_object(tx, &mut record, &pre)?;
                if !tags.is_empty() {
                    let version_id = record.version_id.as_deref().unwrap_or("");
                    write_object_tags(tx, &record.bucket, &record.key, version_id, &tags)?;
                }
                Ok((old, record.version_id.clone()))
            })
            .await;
        map_cas_result(result, "put_object_if", &resource)
    }

    async fn get_object(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Option<ObjectRecord>, ArcaError> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        self.read_conn()
            .call(move |conn| {
                let sql = format!(
                    "SELECT {OBJECT_COLUMNS} FROM objects WHERE bucket = ?1 AND key = ?2 AND is_latest = 1 AND is_delete_marker = 0"
                );
                let mut stmt = conn.prepare_cached(&sql)?;
                let result = stmt.query_row(
                    params![bucket, key],
                    |row| Ok(row_to_object_record(row)),
                );
                match result {
                    Ok(rec) => Ok(Some(rec?)),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(e) => Err(e.into()),
                }
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("get_object: {e}")))
    }

    async fn get_latest_object(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Option<ObjectRecord>, ArcaError> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        self.read_conn()
            .call(move |conn| {
                let sql = format!(
                    "SELECT {OBJECT_COLUMNS} FROM objects WHERE bucket = ?1 AND key = ?2 AND is_latest = 1"
                );
                let mut stmt = conn.prepare_cached(&sql)?;
                let result = stmt.query_row(
                    params![bucket, key],
                    |row| Ok(row_to_object_record(row)),
                );
                match result {
                    Ok(rec) => Ok(Some(rec?)),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(e) => Err(e.into()),
                }
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("get_latest_object: {e}")))
    }

    async fn list_objects(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        start_after: Option<&str>,
        max_keys: u32,
    ) -> Result<Vec<ObjectRecord>, ArcaError> {
        let bucket = bucket.to_string();
        let prefix = prefix.map(|s| s.to_string());
        let start_after = start_after.map(|s| s.to_string());
        self.read_conn()
            .call(move |conn| {
                // Build dynamic SQL — only latest non-delete-marker objects.
                let mut sql = format!(
                    "SELECT {OBJECT_COLUMNS} FROM objects WHERE bucket = ?1 AND is_latest = 1 AND is_delete_marker = 0"
                );
                let mut param_idx = 2u32;

                let prefix_params = prefix
                    .as_deref()
                    .map(|p| push_prefix_filter(&mut sql, &mut param_idx, p))
                    .unwrap_or_default();

                if start_after.is_some() {
                    let idx = param_idx;
                    #[allow(unused_assignments)]
                    { param_idx += 1; }
                    sql.push_str(&format!(" AND key > ?{idx}"));
                }

                sql.push_str(" ORDER BY key");

                // Bind parameters dynamically.
                let mut params_vec: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
                params_vec.push(Box::new(bucket));
                for value in &prefix_params {
                    params_vec.push(Box::new(value.clone()));
                }
                if let Some(ref sa) = start_after {
                    params_vec.push(Box::new(sa.clone()));
                }
                push_limit(&mut sql, &mut params_vec, max_keys);

                let mut stmt = conn.prepare_cached(&sql)?;

                let params_refs: Vec<&dyn rusqlite::types::ToSql> =
                    params_vec.iter().map(|p| p.as_ref()).collect();

                let rows = stmt.query_map(params_refs.as_slice(), |row| {
                    Ok(row_to_object_record(row))
                })?;

                let mut records = Vec::new();
                for row in rows {
                    records.push(row??);
                }
                Ok(records)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("list_objects: {e}")))
    }

    async fn delete_object_if(
        &self,
        bucket: &str,
        key: &str,
        pre: &DeletePrecondition,
        marker_owner: &str,
    ) -> Result<Option<ObjectRecord>, ArcaError> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        let pre = pre.clone();
        let marker_owner = marker_owner.to_string();
        let cluster_mode = self.cluster_mode();
        let resource = format!("/{bucket}/{key}");
        let result = self
            .write(move |tx| -> Result<_, CasError> {
                delete_latest_in_tx(tx, &bucket, &key, &pre, &marker_owner, cluster_mode)
            })
            .await;
        map_cas_result(result, "delete_object_if", &resource)
    }

    // -- Versioned object operations --

    async fn get_object_parts(
        &self,
        bucket: &str,
        key: &str,
        version_id: Option<&str>,
    ) -> Result<Option<Vec<ObjectPart>>, ArcaError> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        let version_id = version_id.map(str::to_string);
        self.read_conn()
            .call(move |conn| {
                // `IS` matches the null version (no version id) as well as a named one.
                let stored = conn.query_row_cached(
                    "SELECT parts FROM objects \
                     WHERE bucket = ?1 AND key = ?2 AND version_id IS ?3 AND is_tombstone = 0",
                    params![bucket, key, version_id],
                    |row| row.get::<_, Option<String>>(0),
                );
                match stored {
                    Ok(json) => Ok(json.and_then(|j| serde_json::from_str(&j).ok())),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(e) => Err(e.into()),
                }
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("get_object_parts: {e}")))
    }

    async fn get_object_with_tag_count(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Option<(ObjectRecord, usize)>, ArcaError> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        self.read_conn()
            .call(move |conn| {
                let sql = format!(
                    "SELECT {OBJECT_COLUMNS}, {TAG_COUNT_COLUMN} FROM objects \
                     WHERE bucket = ?1 AND key = ?2 AND is_latest = 1 AND is_delete_marker = 0"
                );
                Ok(conn
                    .prepare_cached(&sql)?
                    .query_row(params![bucket, key], row_to_tagged_object)
                    .optional()?)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("get_object_with_tag_count: {e}")))
    }

    async fn get_object_version_with_tag_count(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<Option<(ObjectRecord, usize)>, ArcaError> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        let version_id = version_id.to_string();
        self.read_conn()
            .call(move |conn| {
                let found = if version_id == "null" {
                    let sql = format!(
                        "SELECT {OBJECT_COLUMNS}, {TAG_COUNT_COLUMN} FROM objects \
                         WHERE bucket = ?1 AND key = ?2 AND version_id IS NULL AND is_tombstone = 0"
                    );
                    conn.prepare_cached(&sql)?
                        .query_row(params![bucket, key], row_to_tagged_object)
                        .optional()?
                } else {
                    let sql = format!(
                        "SELECT {OBJECT_COLUMNS}, {TAG_COUNT_COLUMN} FROM objects \
                         WHERE bucket = ?1 AND key = ?2 AND version_id = ?3 AND is_tombstone = 0"
                    );
                    conn.prepare_cached(&sql)?
                        .query_row(params![bucket, key, version_id], row_to_tagged_object)
                        .optional()?
                };
                Ok(found)
            })
            .await
            .map_err(|e: TrError| {
                ArcaError::Internal(format!("get_object_version_with_tag_count: {e}"))
            })
    }

    async fn get_object_version(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<Option<ObjectRecord>, ArcaError> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        let version_id = version_id.to_string();
        self.read_conn()
            .call(move |conn| {
                let sql = if version_id == "null" {
                    format!("SELECT {OBJECT_COLUMNS} FROM objects WHERE bucket = ?1 AND key = ?2 AND version_id IS NULL AND is_tombstone = 0")
                } else {
                    format!("SELECT {OBJECT_COLUMNS} FROM objects WHERE bucket = ?1 AND key = ?2 AND version_id = ?3 AND is_tombstone = 0")
                };
                let mut stmt = conn.prepare_cached(&sql)?;
                let result = if version_id == "null" {
                    stmt.query_row(params![bucket, key], |row| Ok(row_to_object_record(row)))
                } else {
                    stmt.query_row(params![bucket, key, version_id], |row| {
                        Ok(row_to_object_record(row))
                    })
                };
                match result {
                    Ok(rec) => Ok(Some(rec?)),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(e) => Err(e.into()),
                }
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("get_object_version: {e}")))
    }

    /// One grouped write for the whole batch, so `DeleteObjects` costs at most
    /// one commit (one WAL fsync with `[storage] fsync = true`) instead of one
    /// per key. Each entry runs under its own nested savepoint: an entry that
    /// fails rolls back alone and the others still commit.
    async fn delete_objects_if(
        &self,
        bucket: &str,
        entries: &[BatchDeleteEntry],
        marker_owner: &str,
    ) -> Vec<Result<Option<ObjectRecord>, ArcaError>> {
        let owned_bucket = bucket.to_string();
        let owned_entries = entries.to_vec();
        let marker_owner = marker_owner.to_string();
        let cluster_mode = self.cluster_mode();
        let outcome = self
            .write(move |tx| -> Result<_, rusqlite::Error> {
                let mut results = Vec::with_capacity(owned_entries.len());
                for entry in &owned_entries {
                    // Dropped without commit, a savepoint rolls back.
                    let sp = tx.savepoint()?;
                    let result = match entry.version_id {
                        Some(ref version_id) => delete_version_in_tx(
                            &sp, &owned_bucket, &entry.key, version_id, &entry.pre, cluster_mode,
                        ),
                        None => delete_latest_in_tx(
                            &sp, &owned_bucket, &entry.key, &entry.pre, &marker_owner, cluster_mode,
                        ),
                    };
                    if result.is_ok() {
                        sp.commit()?;
                    }
                    results.push(result);
                }
                Ok(results)
            })
            .await;
        match outcome {
            Ok(results) => results
                .into_iter()
                .zip(entries)
                .map(|(result, entry)| {
                    result.map_err(|e| {
                        let resource = match entry.version_id {
                            Some(ref v) => format!("/{bucket}/{}?versionId={v}", entry.key),
                            None => format!("/{bucket}/{}", entry.key),
                        };
                        cas_error(e, "delete_objects_if", &resource)
                    })
                })
                .collect(),
            // Nothing committed: every entry failed.
            Err(e) => entries
                .iter()
                .map(|_| Err(ArcaError::Internal(format!("delete_objects_if: {e}"))))
                .collect(),
        }
    }

    async fn delete_object_version_if(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        pre: &DeletePrecondition,
    ) -> Result<Option<ObjectRecord>, ArcaError> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        let version_id = version_id.to_string();
        let pre = pre.clone();
        let cluster_mode = self.cluster_mode();
        let resource = format!("/{bucket}/{key}?versionId={version_id}");
        let result = self
            .write(move |tx| -> Result<_, CasError> {
                delete_version_in_tx(tx, &bucket, &key, &version_id, &pre, cluster_mode)
            })
            .await;
        map_cas_result(result, "delete_object_version_if", &resource)
    }

    async fn apply_remote_object(&self, record: &ObjectRecord) -> Result<(), ArcaError> {
        let record = record.clone();
        self.conn
            .call(move |conn| {
                let tx = conn.transaction()?;

                // Fetch the local row for this exact version (null-version rows
                // form a single LWW register per (bucket, key); versioned rows
                // are keyed by version_id). The write decision is centralized in
                // ObjectRecord::resolve_replicated: strictly newer last_modified
                // replaces the whole row; on a tie the lock register
                // (lock_updated_at) and the content register (content_updated_at)
                // are merged independently so a re-encryption and a lock change
                // never clobber each other (lock-state ordering + Phase 30 WORM safety),
                // and an identical redelivery is skipped without a rewrite so two
                // caught-up nodes don't redeliver forever.
                let (select_sql, delete_sql) = match &record.version_id {
                    Some(_) => (
                        format!("SELECT {OBJECT_COLUMNS_FULL} FROM objects WHERE bucket = ?1 AND key = ?2 AND version_id = ?3"),
                        "DELETE FROM objects WHERE bucket = ?1 AND key = ?2 AND version_id = ?3",
                    ),
                    None => (
                        format!("SELECT {OBJECT_COLUMNS_FULL} FROM objects WHERE bucket = ?1 AND key = ?2 AND version_id IS NULL"),
                        "DELETE FROM objects WHERE bucket = ?1 AND key = ?2 AND version_id IS NULL",
                    ),
                };

                let existing: Option<ObjectRecord> = match &record.version_id {
                    Some(vid) => match tx.query_row_cached(
                        &select_sql,
                        params![record.bucket, record.key, vid],
                        |row| Ok(row_to_object_record(row)),
                    ) {
                        Ok(rec) => Some(rec?),
                        Err(rusqlite::Error::QueryReturnedNoRows) => None,
                        Err(e) => return Err(e.into()),
                    },
                    None => match tx.query_row_cached(
                        &select_sql,
                        params![record.bucket, record.key],
                        |row| Ok(row_to_object_record(row)),
                    ) {
                        Ok(rec) => Some(rec?),
                        Err(rusqlite::Error::QueryReturnedNoRows) => None,
                        Err(e) => return Err(e.into()),
                    },
                };

                let to_write = match &existing {
                    None => Some(record.clone()),
                    Some(ex) => record.resolve_replicated(ex),
                };

                if let Some(row) = to_write {
                    let metadata_json =
                        serde_json::to_string(&row.metadata).unwrap_or_else(|_| "{}".to_string());
                    match &record.version_id {
                        Some(vid) => tx.execute_cached(delete_sql, params![record.bucket, record.key, vid])?,
                        None => tx.execute_cached(delete_sql, params![record.bucket, record.key])?,
                    };
                    insert_replicated_row(&tx, &row, &metadata_json)?;
                    if let Some(set) = &row.tags {
                        let version_id = row.version_id.as_deref().unwrap_or("");
                        write_object_tags(&tx, &row.bucket, &row.key, version_id, &set.tags)?;
                    }
                }

                recompute_is_latest(&tx, &record.bucket, &record.key)?;
                tx.commit()?;
                Ok(())
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("apply_remote_object: {e}")))
    }

    async fn apply_remote_version_delete(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<(), ArcaError> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        let version_id = version_id.to_string();
        self.conn
            .call(move |conn| {
                let tx = conn.transaction()?;
                // Tombstone the version rather than removing it, so this node's
                // own manifest carries the deletion onward (transitive
                // convergence) and anti-entropy can't resurrect it. The
                // `is_tombstone = 0` guard makes re-delivery a true no-op (no
                // fresh seq, no re-propagation churn). Absent row → no-op; the
                // origin's tombstone still reaches this node via anti-entropy.
                let seq = next_object_seq(&tx)?;
                let now = chrono::Utc::now().to_rfc3339();
                if version_id == "null" {
                    tx.execute_cached(
                        "UPDATE objects SET is_tombstone = 1, is_delete_marker = 0, blob_id = '', \
                         size = 0, last_modified = ?3, seq = ?4 \
                         WHERE bucket = ?1 AND key = ?2 AND version_id IS NULL AND is_tombstone = 0",
                        params![bucket, key, now, seq],
                    )?;
                    tx.execute_cached(
                        "DELETE FROM object_tags WHERE bucket = ?1 AND key = ?2 AND version_id = ''",
                        params![bucket, key],
                    )?;
                } else {
                    tx.execute_cached(
                        "UPDATE objects SET is_tombstone = 1, is_delete_marker = 0, blob_id = '', \
                         size = 0, last_modified = ?4, seq = ?5 \
                         WHERE bucket = ?1 AND key = ?2 AND version_id = ?3 AND is_tombstone = 0",
                        params![bucket, key, version_id, now, seq],
                    )?;
                    tx.execute_cached(
                        "DELETE FROM object_tags WHERE bucket = ?1 AND key = ?2 AND version_id = ?3",
                        params![bucket, key, version_id],
                    )?;
                }
                recompute_is_latest(&tx, &bucket, &key)?;
                tx.commit()?;
                Ok(())
            })
            .await
            .map_err(|e: TrError| {
                ArcaError::Internal(format!("apply_remote_version_delete: {e}"))
            })
    }

    async fn apply_remote_bucket(&self, info: &BucketInfo) -> Result<(), ArcaError> {
        let name = info.name.clone();
        let created_at = info.created_at.to_rfc3339();
        let owner = info.owner.clone();
        self.conn
            .call(move |conn| {
                // ON CONFLICT DO UPDATE (not INSERT OR REPLACE) so we never
                // delete-and-reinsert the row, which could cascade to dependents.
                conn.execute_cached(
                    "INSERT INTO buckets (name, created_at, owner) VALUES (?1, ?2, ?3) \
                     ON CONFLICT(name) DO UPDATE SET created_at = excluded.created_at, owner = excluded.owner",
                    params![name, created_at, owner],
                )?;
                Ok(())
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("apply_remote_bucket: {e}")))
    }

    async fn apply_remote_multipart_upload(
        &self,
        record: &MultipartUploadRecord,
    ) -> Result<(), ArcaError> {
        let record = record.clone();
        self.conn
            .call(move |conn| {
                let metadata_json =
                    serde_json::to_string(&record.metadata).unwrap_or_else(|_| "{}".to_string());
                // A multipart upload is immutable once created (upload_id is the
                // key), so a re-delivered op is a no-op rather than an error.
                conn.execute_cached(
                    "INSERT INTO multipart_uploads (upload_id, bucket, key, content_type, initiated_at, metadata, checksum_algorithm, initiator, checksum_type)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(upload_id) DO NOTHING",
                    params![
                        record.upload_id,
                        record.bucket,
                        record.key,
                        record.content_type,
                        record.initiated_at.to_rfc3339(),
                        metadata_json,
                        record.checksum_algorithm,
                        record.initiator,
                        record.checksum_type,
                    ],
                )?;
                Ok(())
            })
            .await
            .map_err(|e: TrError| {
                ArcaError::Internal(format!("apply_remote_multipart_upload: {e}"))
            })
    }

    async fn list_rows_changed_since(
        &self,
        since: u64,
        limit: u32,
    ) -> Result<Vec<(u64, ObjectRecord)>, ArcaError> {
        self.read_conn()
            .call(move |conn| {
                let sql = format!(
                    "SELECT {OBJECT_COLUMNS_FULL}, seq FROM objects \
                     WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2"
                );
                let mut stmt = conn.prepare_cached(&sql)?;
                let rows = stmt.query_map(params![since as i64, limit], |row| {
                    let record = row_to_object_record(row)?;
                    let seq: i64 = row.get("seq")?;
                    Ok((seq as u64, record))
                })?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r?);
                }
                Ok(out)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("list_rows_changed_since: {e}")))
    }

    async fn purge_tombstones(
        &self,
        before: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, ArcaError> {
        let before_str = before.to_rfc3339();
        self.conn
            .call(move |conn| {
                let n = conn.execute_cached(
                    "DELETE FROM objects WHERE is_tombstone = 1 AND last_modified < ?1",
                    params![before_str],
                )?;
                Ok(n as u64)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("purge_tombstones: {e}")))
    }

    async fn current_object_seq(&self) -> Result<u64, ArcaError> {
        // The counter, not MAX(seq) over rows: purged tombstones make the row
        // maximum go backwards, which would false-alarm cursor rewind detection.
        self.read_conn()
            .call(move |conn| {
                let v: i64 = conn.query_row_cached("SELECT value FROM object_seq", [], |row| row.get(0))?;
                Ok(v as u64)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("current_object_seq: {e}")))
    }

    async fn seed_object_seq_to_max(&self) -> Result<u64, ArcaError> {
        // Bump the counter UP to MAX(seq) over the rows when it lags; never
        // rewind it (a rewind would trip peer cursor rewind detection). Both the
        // read and the conditional update run on the write connection in one
        // call so no concurrent write races between them (this tool runs with
        // the server stopped, but keep it correct regardless).
        self.conn
            .call(move |conn| {
                let max_seq: i64 = conn
                    .query_row_cached("SELECT COALESCE(MAX(seq), 0) FROM objects", [], |row| {
                        row.get(0)
                    })?;
                conn.execute_cached(
                    "UPDATE object_seq SET value = ?1 WHERE value < ?1",
                    params![max_seq],
                )?;
                let v: i64 = conn.query_row_cached("SELECT value FROM object_seq", [], |row| row.get(0))?;
                Ok(v as u64)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("seed_object_seq_to_max: {e}")))
    }

    async fn list_referenced_blob_ids(&self) -> Result<Vec<BlobId>, ArcaError> {
        self.read_conn()
            .call(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT blob_id FROM objects WHERE is_tombstone = 0 AND blob_id != ''
                     UNION
                     SELECT blob_id FROM parts",
                )?;
                let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(BlobId(row?));
                }
                Ok(out)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("list_referenced_blob_ids: {e}")))
    }

    async fn list_object_versions_from(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        key_marker: Option<&str>,
        after: Option<&VersionPosition>,
        max_keys: u32,
    ) -> Result<Vec<ObjectRecord>, ArcaError> {
        let bucket = bucket.to_string();
        let prefix = prefix.map(|s| s.to_string());
        let key_marker = key_marker.filter(|km| !km.is_empty()).map(|s| s.to_string());
        let resume_at: Option<(String, String)> =
            after.map(|p| (p.last_modified.to_rfc3339(), p.version_id.clone()));
        self.read_conn()
            .call(move |conn| {
                let mut sql = format!(
                    "SELECT {OBJECT_COLUMNS} FROM objects WHERE bucket = ?1 AND is_tombstone = 0"
                );
                let mut params_vec: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(bucket)];

                if let Some(ref p) = prefix {
                    let mut idx = params_vec.len() as u32 + 1;
                    for value in push_prefix_filter(&mut sql, &mut idx, p) {
                        params_vec.push(Box::new(value));
                    }
                }

                if let Some(km) = key_marker {
                    params_vec.push(Box::new(km));
                    let k = params_vec.len();
                    match resume_at {
                        Some((lm, vid)) => {
                            params_vec.push(Box::new(lm));
                            params_vec.push(Box::new(vid));
                            let (l, v) = (k + 1, k + 2);
                            sql.push_str(&format!(
                                " AND (key > ?{k} OR (key = ?{k} AND (last_modified < ?{l}
                                   OR (last_modified = ?{l} AND COALESCE(version_id, '') < ?{v}))))"
                            ));
                        }
                        None => sql.push_str(&format!(" AND key > ?{k}")),
                    }
                }

                // The version tie-break makes the order total, so a page
                // boundary between two versions sharing a timestamp neither
                // skips nor repeats one.
                sql.push_str(" ORDER BY key ASC, last_modified DESC, COALESCE(version_id, '') DESC");
                push_limit(&mut sql, &mut params_vec, max_keys);

                let mut stmt = conn.prepare_cached(&sql)?;

                let params_refs: Vec<&dyn rusqlite::types::ToSql> =
                    params_vec.iter().map(|p| p.as_ref()).collect();

                let rows = stmt.query_map(params_refs.as_slice(), |row| {
                    Ok(row_to_object_record(row))
                })?;

                let mut records = Vec::new();
                for row in rows {
                    records.push(row??);
                }
                Ok(records)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("list_object_versions_from: {e}")))
    }

    // -- Bucket config operations --

    async fn get_bucket_config(
        &self,
        bucket: &str,
        config_key: &str,
    ) -> Result<Option<String>, ArcaError> {
        let bucket = bucket.to_string();
        let config_key = config_key.to_string();
        self.read_conn()
            .call(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT config_value FROM bucket_config WHERE bucket = ?1 AND config_key = ?2",
                )?;
                let result = stmt.query_row(params![bucket, config_key], |row| row.get(0));
                match result {
                    Ok(val) => Ok(Some(val)),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(e) => Err(e.into()),
                }
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("get_bucket_config: {e}")))
    }

    async fn set_bucket_config(
        &self,
        bucket: &str,
        config_key: &str,
        config_value: &str,
    ) -> Result<(), ArcaError> {
        let bucket = bucket.to_string();
        let config_key = config_key.to_string();
        let config_value = config_value.to_string();
        self.conn
            .call(move |conn| {
                conn.execute_cached(
                    "INSERT INTO bucket_config (bucket, config_key, config_value, updated_at)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(bucket, config_key) DO UPDATE SET config_value = ?3, updated_at = ?4",
                    params![bucket, config_key, config_value, chrono::Utc::now().to_rfc3339()],
                )?;
                Ok(())
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("set_bucket_config: {e}")))
    }

    async fn delete_bucket_config(
        &self,
        bucket: &str,
        config_key: &str,
    ) -> Result<bool, ArcaError> {
        let bucket = bucket.to_string();
        let config_key = config_key.to_string();
        self.conn
            .call(move |conn| {
                let affected = conn.execute_cached(
                    "DELETE FROM bucket_config WHERE bucket = ?1 AND config_key = ?2",
                    params![bucket, config_key],
                )?;
                Ok(affected > 0)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("delete_bucket_config: {e}")))
    }

    async fn apply_bucket_config_at(
        &self,
        bucket: &str,
        config_key: &str,
        config_value: &str,
        updated_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), ArcaError> {
        // Like set_bucket_config, but preserving the source's updated_at (the
        // control reconcile LWW key) instead of stamping now().
        let bucket = bucket.to_string();
        let config_key = config_key.to_string();
        let config_value = config_value.to_string();
        let ts = updated_at.to_rfc3339();
        self.conn
            .call(move |conn| {
                conn.execute_cached(
                    "INSERT INTO bucket_config (bucket, config_key, config_value, updated_at)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(bucket, config_key) DO UPDATE SET config_value = ?3, updated_at = ?4",
                    params![bucket, config_key, config_value, ts],
                )?;
                Ok(())
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("apply_bucket_config_at: {e}")))
    }

    async fn apply_bucket_tags_at(
        &self,
        bucket: &str,
        tags: &[(String, String)],
        updated_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), ArcaError> {
        // Like put_bucket_tags, but preserving the source's updated_at.
        let bucket = bucket.to_string();
        let tags = tags.to_vec();
        let ts = updated_at.to_rfc3339();
        self.conn
            .call(move |conn| {
                let tx = conn.transaction()?;
                tx.execute_cached("DELETE FROM bucket_tags WHERE bucket = ?1", params![bucket])?;
                for (k, v) in &tags {
                    tx.execute_cached(
                        "INSERT INTO bucket_tags (bucket, tag_key, tag_value, updated_at) VALUES (?1, ?2, ?3, ?4)",
                        params![bucket, k, v, ts],
                    )?;
                }
                tx.commit()?;
                Ok(())
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("apply_bucket_tags_at: {e}")))
    }

    // -- Tag operations --

    async fn get_bucket_tags(
        &self,
        bucket: &str,
    ) -> Result<Vec<(String, String)>, ArcaError> {
        let bucket = bucket.to_string();
        self.read_conn()
            .call(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT tag_key, tag_value FROM bucket_tags WHERE bucket = ?1 ORDER BY tag_key",
                )?;
                let tags = stmt
                    .query_map(params![bucket], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(tags)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("get_bucket_tags: {e}")))
    }

    async fn put_bucket_tags(
        &self,
        bucket: &str,
        tags: &[(String, String)],
    ) -> Result<(), ArcaError> {
        let bucket = bucket.to_string();
        let tags = tags.to_vec();
        self.conn
            .call(move |conn| {
                let tx = conn.transaction()?;
                tx.execute_cached("DELETE FROM bucket_tags WHERE bucket = ?1", params![bucket])?;
                // One timestamp for the whole set: the control reconcile
                // treats a bucket's tags as a single LWW entity (replace-all
                // semantics), keyed by MAX(updated_at) — equal here by design.
                let now = chrono::Utc::now().to_rfc3339();
                for (k, v) in &tags {
                    tx.execute_cached(
                        "INSERT INTO bucket_tags (bucket, tag_key, tag_value, updated_at) VALUES (?1, ?2, ?3, ?4)",
                        params![bucket, k, v, now],
                    )?;
                }
                tx.commit()?;
                Ok(())
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("put_bucket_tags: {e}")))
    }

    async fn delete_bucket_tags(
        &self,
        bucket: &str,
    ) -> Result<bool, ArcaError> {
        let bucket = bucket.to_string();
        self.conn
            .call(move |conn| {
                let affected = conn.execute_cached(
                    "DELETE FROM bucket_tags WHERE bucket = ?1",
                    params![bucket],
                )?;
                Ok(affected > 0)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("delete_bucket_tags: {e}")))
    }

    async fn get_object_tags(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<Vec<(String, String)>, ArcaError> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        let version_id = version_id.to_string();
        self.read_conn()
            .call(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT tag_key, tag_value FROM object_tags
                     WHERE bucket = ?1 AND key = ?2 AND version_id = ?3
                     ORDER BY tag_key",
                )?;
                let tags = stmt
                    .query_map(params![bucket, key, version_id], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(tags)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("get_object_tags: {e}")))
    }

    async fn put_object_tags(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        tags: &[(String, String)],
    ) -> Result<(), ArcaError> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        let version_id = version_id.to_string();
        let tags = tags.to_vec();
        self.write(move |tx| change_object_tags(tx, &bucket, &key, &version_id, &tags, None))
            .await
            .map_err(|e: WriteError<rusqlite::Error>| ArcaError::Internal(format!("put_object_tags: {e}")))
    }

    async fn get_object_tag_set(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<Option<ObjectTagSet>, ArcaError> {
        let (bucket, key, version_id) = (bucket.to_string(), key.to_string(), version_id.to_string());
        self.read_conn()
            .call(move |conn| {
                let sql = format!(
                    "SELECT {OBJECT_COLUMNS_FULL} FROM objects \
                     WHERE bucket = ?1 AND key = ?2 AND version_id IS NULLIF(?3, '') AND is_tombstone = 0"
                );
                match conn.query_row_cached(&sql, params![bucket, key, version_id], row_to_object_record) {
                    Ok(record) => Ok(record.tags),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(e) => Err(e.into()),
                }
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("get_object_tag_set: {e}")))
    }

    async fn apply_remote_object_tags(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        tags: &[(String, String)],
        updated_at: DateTime<chrono::Utc>,
    ) -> Result<(), ArcaError> {
        let (bucket, key, version_id) = (bucket.to_string(), key.to_string(), version_id.to_string());
        let tags = tags.to_vec();
        self.write(move |tx| change_object_tags(tx, &bucket, &key, &version_id, &tags, Some(updated_at)))
            .await
            .map_err(|e: WriteError<rusqlite::Error>| ArcaError::Internal(format!("apply_remote_object_tags: {e}")))
    }

    async fn delete_object_tags(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<bool, ArcaError> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        let version_id = version_id.to_string();
        self.write(move |tx| {
                let tagged: bool = tx.query_row_cached(
                    "SELECT EXISTS(SELECT 1 FROM object_tags WHERE bucket = ?1 AND key = ?2 AND version_id = ?3)",
                    params![bucket, key, version_id],
                    |row| row.get(0),
                )?;
                if tagged {
                    change_object_tags(tx, &bucket, &key, &version_id, &[], None)?;
                }
                Ok(tagged)
            })
            .await
            .map_err(|e: WriteError<rusqlite::Error>| ArcaError::Internal(format!("delete_object_tags: {e}")))
    }

    // -- Multipart upload operations --

    async fn create_multipart_upload(
        &self,
        record: &MultipartUploadRecord,
    ) -> Result<(), ArcaError> {
        let record = record.clone();
        self.write(move |tx| {
                let metadata_json = serde_json::to_string(&record.metadata)
                    .unwrap_or_else(|_| "{}".to_string());
                tx.execute_cached(
                    "INSERT INTO multipart_uploads (upload_id, bucket, key, content_type, initiated_at, metadata, checksum_algorithm, initiator, checksum_type)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        record.upload_id,
                        record.bucket,
                        record.key,
                        record.content_type,
                        record.initiated_at.to_rfc3339(),
                        metadata_json,
                        record.checksum_algorithm,
                        record.initiator,
                        record.checksum_type,
                    ],
                )?;
                Ok(())
            })
            .await
            .map_err(|e: WriteError<rusqlite::Error>| ArcaError::Internal(format!("create_multipart_upload: {e}")))
    }

    async fn get_multipart_upload(
        &self,
        upload_id: &str,
    ) -> Result<Option<MultipartUploadRecord>, ArcaError> {
        let upload_id = upload_id.to_string();
        self.read_conn()
            .call(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT upload_id, bucket, key, content_type, initiated_at, metadata, checksum_algorithm, initiator, checksum_type
                     FROM multipart_uploads WHERE upload_id = ?1",
                )?;
                let result = stmt.query_row(params![upload_id], |row| {
                    Ok(row_to_multipart_upload_record(row))
                });
                match result {
                    Ok(rec) => Ok(Some(rec?)),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(e) => Err(e.into()),
                }
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("get_multipart_upload: {e}")))
    }

    async fn put_part(&self, part: &PartRecord) -> Result<Option<PartRecord>, ArcaError> {
        let part = part.clone();
        self.write(move |tx| {
                // Check for existing part to return for cleanup.
                let old = {
                    let mut stmt = tx.prepare_cached(
                        "SELECT upload_id, part_number, blob_id, size, etag, checksum_value, last_modified
                         FROM parts WHERE upload_id = ?1 AND part_number = ?2",
                    )?;
                    let result = stmt.query_row(
                        params![part.upload_id, part.part_number],
                        |row| Ok(row_to_part_record(row)),
                    );
                    match result {
                        Ok(rec) => Some(rec?),
                        Err(rusqlite::Error::QueryReturnedNoRows) => None,
                        Err(e) => return Err(e),
                    }
                };

                // Delete old part if exists, then insert new.
                tx.execute_cached(
                    "DELETE FROM parts WHERE upload_id = ?1 AND part_number = ?2",
                    params![part.upload_id, part.part_number],
                )?;
                let last_modified_str = part.last_modified.map(|dt| dt.to_rfc3339());
                tx.execute_cached(
                    "INSERT INTO parts (upload_id, part_number, blob_id, size, etag, checksum_value, last_modified)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        part.upload_id,
                        part.part_number,
                        part.blob_id.0,
                        part.size as i64,
                        part.etag,
                        part.checksum_value,
                        last_modified_str,
                    ],
                )?;
                Ok(old)
            })
            .await
            .map_err(|e: WriteError<rusqlite::Error>| ArcaError::Internal(format!("put_part: {e}")))
    }

    async fn list_parts(&self, upload_id: &str) -> Result<Vec<PartRecord>, ArcaError> {
        let upload_id = upload_id.to_string();
        self.read_conn()
            .call(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT upload_id, part_number, blob_id, size, etag, checksum_value, last_modified
                     FROM parts WHERE upload_id = ?1 ORDER BY part_number",
                )?;
                let rows = stmt.query_map(params![upload_id], |row| {
                    Ok(row_to_part_record(row))
                })?;
                let mut parts = Vec::new();
                for row in rows {
                    parts.push(row??);
                }
                Ok(parts)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("list_parts: {e}")))
    }

    async fn complete_multipart_object(
        &self,
        upload_id: &str,
        record: &ObjectRecord,
        pre: &WritePrecondition,
    ) -> Result<CompletedUpload, ArcaError> {
        self.complete_multipart_object_tagged(upload_id, record, pre, &[]).await
    }

    async fn complete_multipart_object_tagged(
        &self,
        upload_id: &str,
        record: &ObjectRecord,
        pre: &WritePrecondition,
        tags: &[(String, String)],
    ) -> Result<CompletedUpload, ArcaError> {
        let upload_id = upload_id.to_string();
        let mut record = record.clone();
        let pre = pre.clone();
        let tags = tags.to_vec();
        let resource = format!("/{}/{}", record.bucket, record.key);
        let result = self
            .write(move |tx| -> Result<_, CasError> {
                // The upload must still exist: an abort that committed first
                // deleted its parts, and an object installed now would point
                // at them. All writes go through this one connection, so the
                // check and the commit below cannot interleave with an abort.
                let exists: bool = tx.query_row_cached(
                    "SELECT EXISTS(SELECT 1 FROM multipart_uploads WHERE upload_id = ?1)",
                    params![upload_id],
                    |row| row.get(0),
                )?;
                if !exists {
                    return Err(CasError::Precondition(S3ErrorCode::NoSuchUpload));
                }

                record.tags = Some(ObjectTagSet::of_new_version(record.last_modified, &tags));
                let old = install_object(tx, &mut record, &pre)?;
                if !tags.is_empty() {
                    let version_id = record.version_id.as_deref().unwrap_or("");
                    write_object_tags(tx, &record.bucket, &record.key, version_id, &tags)?;
                }
                let parts = take_upload(tx, &upload_id)?;
                Ok(CompletedUpload {
                    old,
                    version_id: record.version_id.clone(),
                    parts,
                })
            })
            .await;
        map_cas_result(result, "complete_multipart_object", &resource)
    }

    async fn delete_multipart_upload(
        &self,
        upload_id: &str,
    ) -> Result<Vec<PartRecord>, ArcaError> {
        let upload_id = upload_id.to_string();
        self.write(move |tx| take_upload(tx, &upload_id))
            .await
            .map_err(|e: WriteError<rusqlite::Error>| ArcaError::Internal(format!("delete_multipart_upload: {e}")))
    }

    async fn list_multipart_uploads(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        key_marker: Option<&str>,
        upload_id_marker: Option<&str>,
        max_uploads: u32,
    ) -> Result<Vec<MultipartUploadRecord>, ArcaError> {
        let bucket = bucket.to_string();
        let prefix = prefix.map(|s| s.to_string());
        let key_marker = key_marker.map(|s| s.to_string());
        let upload_id_marker = upload_id_marker.map(|s| s.to_string());
        self.read_conn()
            .call(move |conn| {
                let mut sql = String::from(
                    "SELECT upload_id, bucket, key, content_type, initiated_at, metadata, checksum_algorithm, initiator, checksum_type
                     FROM multipart_uploads WHERE bucket = ?1",
                );
                let mut param_idx = 2u32;

                let prefix_params = prefix
                    .as_deref()
                    .map(|p| push_prefix_filter(&mut sql, &mut param_idx, p))
                    .unwrap_or_default();

                // Pagination: key_marker + upload_id_marker
                if let Some(ref km) = key_marker {
                    if let Some(ref uim) = upload_id_marker {
                        if !uim.is_empty() {
                            let kid = param_idx;
                            param_idx += 1;
                            let uid = param_idx;
                            #[allow(unused_assignments)]
                            { param_idx += 1; }
                            sql.push_str(&format!(
                                " AND (key > ?{kid} OR (key = ?{kid} AND upload_id > ?{uid}))"
                            ));
                            // We'll bind km twice and uim once — handled below.
                        } else if !km.is_empty() {
                            let idx = param_idx;
                            #[allow(unused_assignments)]
                            { param_idx += 1; }
                            sql.push_str(&format!(" AND key > ?{idx}"));
                        }
                    } else if !km.is_empty() {
                        let idx = param_idx;
                        #[allow(unused_assignments)]
                        { param_idx += 1; }
                        sql.push_str(&format!(" AND key > ?{idx}"));
                    }
                }

                sql.push_str(" ORDER BY key, upload_id");

                let mut params_vec: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
                params_vec.push(Box::new(bucket));
                for value in &prefix_params {
                    params_vec.push(Box::new(value.clone()));
                }
                if let Some(ref km) = key_marker {
                    if let Some(ref uim) = upload_id_marker {
                        if !uim.is_empty() {
                            params_vec.push(Box::new(km.clone()));
                            params_vec.push(Box::new(uim.clone()));
                        } else if !km.is_empty() {
                            params_vec.push(Box::new(km.clone()));
                        }
                    } else if !km.is_empty() {
                        params_vec.push(Box::new(km.clone()));
                    }
                }
                push_limit(&mut sql, &mut params_vec, max_uploads);

                let mut stmt = conn.prepare_cached(&sql)?;

                let params_refs: Vec<&dyn rusqlite::types::ToSql> =
                    params_vec.iter().map(|p| p.as_ref()).collect();

                let rows = stmt.query_map(params_refs.as_slice(), |row| {
                    Ok(row_to_multipart_upload_record(row))
                })?;

                let mut records = Vec::new();
                for row in rows {
                    records.push(row??);
                }
                Ok(records)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("list_multipart_uploads: {e}")))
    }

    async fn set_object_retention(
        &self,
        bucket: &str,
        key: &str,
        version_id: Option<&str>,
        retention_mode: Option<&str>,
        retain_until_date: Option<&str>,
    ) -> Result<bool, ArcaError> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        let version_id = version_id.map(|s| s.to_string());
        let retention_mode = retention_mode.map(|s| s.to_string());
        let retain_until_date = retain_until_date.map(|s| s.to_string());

        self.conn
            .call(move |conn| {
                let tx = conn.transaction()?;
                // Fresh seq so the lock change travels via the changed-since
                // manifest to peers that miss the real-time fan-out. Taken
                // before the row UPDATE per the next_object_seq lock-order rule.
                // lock_updated_at orders the lock state across nodes: the
                // row's last_modified does not change here, so without it a
                // stale equal-timestamp copy applied later would clobber this.
                let seq = next_object_seq(&tx)?;
                let lock_updated_at = chrono::Utc::now().to_rfc3339();
                let rows = if let Some(ref vid) = version_id {
                    tx.execute_cached(
                        "UPDATE objects SET retention_mode = ?1, retain_until_date = ?2, seq = ?3, lock_updated_at = ?4 \
                         WHERE bucket = ?5 AND key = ?6 AND version_id = ?7",
                        params![retention_mode, retain_until_date, seq, lock_updated_at, bucket, key, vid],
                    )?
                } else {
                    tx.execute_cached(
                        "UPDATE objects SET retention_mode = ?1, retain_until_date = ?2, seq = ?3, lock_updated_at = ?4 \
                         WHERE bucket = ?5 AND key = ?6 AND is_latest = 1",
                        params![retention_mode, retain_until_date, seq, lock_updated_at, bucket, key],
                    )?
                };
                tx.commit()?;
                Ok(rows > 0)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("set_object_retention: {e}")))
    }

    async fn set_object_legal_hold(
        &self,
        bucket: &str,
        key: &str,
        version_id: Option<&str>,
        status: Option<&str>,
    ) -> Result<bool, ArcaError> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        let version_id = version_id.map(|s| s.to_string());
        let status = status.map(|s| s.to_string());

        self.conn
            .call(move |conn| {
                let tx = conn.transaction()?;
                // Fresh seq for manifest visibility and lock_updated_at
                // for the lock-state LWW — see set_object_retention.
                let seq = next_object_seq(&tx)?;
                let lock_updated_at = chrono::Utc::now().to_rfc3339();
                let rows = if let Some(ref vid) = version_id {
                    tx.execute_cached(
                        "UPDATE objects SET legal_hold_status = ?1, seq = ?2, lock_updated_at = ?3 \
                         WHERE bucket = ?4 AND key = ?5 AND version_id = ?6",
                        params![status, seq, lock_updated_at, bucket, key, vid],
                    )?
                } else {
                    tx.execute_cached(
                        "UPDATE objects SET legal_hold_status = ?1, seq = ?2, lock_updated_at = ?3 \
                         WHERE bucket = ?4 AND key = ?5 AND is_latest = 1",
                        params![status, seq, lock_updated_at, bucket, key],
                    )?
                };
                tx.commit()?;
                Ok(rows > 0)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("set_object_legal_hold: {e}")))
    }

    async fn update_object_encryption(
        &self,
        bucket: &str,
        key: &str,
        version_id: Option<&str>,
        algorithm: Option<&str>,
        key_id: Option<&str>,
    ) -> Result<bool, ArcaError> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        let version_id = version_id.map(|s| s.to_string());
        let algorithm = algorithm.map(|s| s.to_string());
        let key_id = key_id.map(|s| s.to_string());

        self.conn
            .call(move |conn| {
                let tx = conn.transaction()?;
                // Fresh seq so the re-encryption travels to peers via the
                // changed-since manifest; last_modified/ETag are untouched (the
                // logical object is unchanged). A fresh content_updated_at is the
                // cluster LWW convergence dimension for the CONTENT column group
                // (blob_id + encryption): re-encryption is an in-place row change
                // that does NOT bump last_modified, so peers adopt it via
                // content_updated_at. It is deliberately SEPARATE from
                // lock_updated_at — the two dimensions order disjoint column
                // groups, so a re-encryption never clobbers a peer's newer lock
                // state and vice versa (see apply_remote_object's per-group
                // merge). Seq taken before the row UPDATE per the
                // next_object_seq lock-order rule.
                let seq = next_object_seq(&tx)?;
                let content_updated_at = chrono::Utc::now().to_rfc3339();
                let rows = if let Some(ref vid) = version_id {
                    tx.execute_cached(
                        "UPDATE objects SET encryption_algorithm = ?1, encryption_key_id = ?2, seq = ?3, content_updated_at = ?4 \
                         WHERE bucket = ?5 AND key = ?6 AND version_id = ?7",
                        params![algorithm, key_id, seq, content_updated_at, bucket, key, vid],
                    )?
                } else {
                    tx.execute_cached(
                        "UPDATE objects SET encryption_algorithm = ?1, encryption_key_id = ?2, seq = ?3, content_updated_at = ?4 \
                         WHERE bucket = ?5 AND key = ?6 AND is_latest = 1",
                        params![algorithm, key_id, seq, content_updated_at, bucket, key],
                    )?
                };
                tx.commit()?;
                Ok(rows > 0)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("update_object_encryption: {e}")))
    }

    async fn update_object_encryption_cas(
        &self,
        bucket: &str,
        key: &str,
        version_id: Option<&str>,
        old_blob_id: &BlobId,
        new_blob_id: &BlobId,
        algorithm: Option<&str>,
        key_id: Option<&str>,
    ) -> Result<bool, ArcaError> {
        let bucket = bucket.to_string();
        let key = key.to_string();
        let version_id = version_id.map(|s| s.to_string());
        let old_blob_id = old_blob_id.0.clone();
        let new_blob_id = new_blob_id.0.clone();
        let algorithm = algorithm.map(|s| s.to_string());
        let key_id = key_id.map(|s| s.to_string());

        self.conn
            .call(move |conn| {
                let tx = conn.transaction()?;
                // CAS guard on blob_id: a concurrent client overwrite already
                // swapped the blob, in which case 0 rows match and the caller
                // discards the freshly written blob. A fresh content_updated_at
                // is the cluster LWW convergence dimension for the content group
                // (see update_object_encryption); it is independent of
                // lock_updated_at so the swap never disturbs lock state.
                let seq = next_object_seq(&tx)?;
                let content_updated_at = chrono::Utc::now().to_rfc3339();
                let rows = if let Some(ref vid) = version_id {
                    tx.execute_cached(
                        "UPDATE objects SET blob_id = ?1, encryption_algorithm = ?2, encryption_key_id = ?3, seq = ?4, content_updated_at = ?5 \
                         WHERE bucket = ?6 AND key = ?7 AND version_id = ?8 AND blob_id = ?9",
                        params![new_blob_id, algorithm, key_id, seq, content_updated_at, bucket, key, vid, old_blob_id],
                    )?
                } else {
                    tx.execute_cached(
                        "UPDATE objects SET blob_id = ?1, encryption_algorithm = ?2, encryption_key_id = ?3, seq = ?4, content_updated_at = ?5 \
                         WHERE bucket = ?6 AND key = ?7 AND is_latest = 1 AND blob_id = ?8",
                        params![new_blob_id, algorithm, key_id, seq, content_updated_at, bucket, key, old_blob_id],
                    )?
                };
                tx.commit()?;
                Ok(rows > 0)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("update_object_encryption_cas: {e}")))
    }

    async fn list_expired_objects(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        tags: &[(String, String)],
        cutoff: chrono::DateTime<chrono::Utc>,
        start_after: Option<&str>,
        max_keys: u32,
    ) -> Result<Vec<ObjectRecord>, ArcaError> {
        let bucket = bucket.to_string();
        let prefix = prefix.map(|s| s.to_string());
        let tags: Vec<(String, String)> = tags.to_vec();
        let cutoff_str = cutoff.to_rfc3339();
        let start_after = start_after.map(|s| s.to_string());

        self.read_conn()
            .call(move |conn| {
                let mut sql = format!(
                    "SELECT {OBJECT_COLUMNS} FROM objects \
                     WHERE bucket = ?1 AND is_latest = 1 AND is_delete_marker = 0 AND last_modified < ?2"
                );
                let mut param_idx = 3u32;

                let prefix_params = prefix
                    .as_deref()
                    .map(|p| push_prefix_filter(&mut sql, &mut param_idx, p))
                    .unwrap_or_default();

                let start_after_idx = start_after.as_ref().map(|_| {
                    let idx = param_idx;
                    param_idx += 1;
                    sql.push_str(&format!(" AND key > ?{idx}"));
                    idx
                });

                // Tag filter: each tag requires an EXISTS subquery
                let mut tag_indices = Vec::new();
                for _ in &tags {
                    let key_idx = param_idx;
                    param_idx += 1;
                    let val_idx = param_idx;
                    param_idx += 1;
                    sql.push_str(&format!(
                        " AND EXISTS (SELECT 1 FROM object_tags \
                         WHERE object_tags.bucket = objects.bucket \
                         AND object_tags.key = objects.key \
                         AND object_tags.version_id = COALESCE(objects.version_id, '') \
                         AND object_tags.tag_key = ?{key_idx} \
                         AND object_tags.tag_value = ?{val_idx})"
                    ));
                    tag_indices.push((key_idx, val_idx));
                }

                sql.push_str(" ORDER BY key");

                let mut params_vec: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
                params_vec.push(Box::new(bucket));
                params_vec.push(Box::new(cutoff_str));
                for value in &prefix_params {
                    params_vec.push(Box::new(value.clone()));
                }
                if let Some(_) = start_after_idx {
                    params_vec.push(Box::new(start_after.unwrap()));
                }
                for (i, (key, value)) in tags.iter().enumerate() {
                    let _ = tag_indices[i]; // indices match
                    params_vec.push(Box::new(key.clone()));
                    params_vec.push(Box::new(value.clone()));
                }
                push_limit(&mut sql, &mut params_vec, max_keys);

                let mut stmt = conn.prepare_cached(&sql)?;

                let params_refs: Vec<&dyn rusqlite::types::ToSql> =
                    params_vec.iter().map(|p| p.as_ref()).collect();

                let rows = stmt.query_map(params_refs.as_slice(), |row| {
                    Ok(row_to_object_record(row))
                })?;

                let mut records = Vec::new();
                for row in rows {
                    records.push(row??);
                }
                Ok(records)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("list_expired_objects: {e}")))
    }

    async fn list_noncurrent_expired_versions(
        &self,
        bucket: &str,
        rule: &NoncurrentExpiry<'_>,
        after: Option<(&str, &VersionPosition)>,
        max_keys: u32,
    ) -> Result<Vec<ObjectRecord>, ArcaError> {
        let bucket = bucket.to_string();
        let prefix = rule.prefix.map(|s| s.to_string());
        let tags = rule.tags.to_vec();
        let cutoff = rule.cutoff.to_rfc3339();
        let keep_newer = rule.keep_newer;
        let after = after.map(|(key, pos)| {
            (key.to_string(), pos.last_modified.to_rfc3339(), pos.version_id.clone())
        });

        self.read_conn()
            .call(move |conn| {
                // The windows run over every version of a key (delete markers
                // included), so the inner filters must keep whole keys:
                // `noncurrent_since` is the last_modified of the next newer
                // version, `noncurrent_rank` counts the noncurrent versions
                // (not delete markers) of the key, newest first.
                let mut inner = String::from(
                    "SELECT *, \
                     LAG(last_modified) OVER versions AS noncurrent_since, \
                     ROW_NUMBER() OVER (PARTITION BY key, is_latest, is_delete_marker \
                         ORDER BY last_modified DESC, COALESCE(version_id, '') DESC) AS noncurrent_rank \
                     FROM objects WHERE bucket = ?1 AND is_tombstone = 0",
                );
                let mut param_idx = 2u32;
                let prefix_params = prefix
                    .as_deref()
                    .map(|p| push_prefix_filter(&mut inner, &mut param_idx, p))
                    .unwrap_or_default();
                let key_idx = after.as_ref().map(|_| {
                    let idx = param_idx;
                    param_idx += 1;
                    inner.push_str(&format!(" AND key >= ?{idx}"));
                    idx
                });
                inner.push_str(
                    " WINDOW versions AS (PARTITION BY key \
                     ORDER BY last_modified DESC, COALESCE(version_id, '') DESC)",
                );

                let cutoff_idx = param_idx;
                param_idx += 1;
                let keep_idx = param_idx;
                param_idx += 1;
                let mut sql = format!(
                    "SELECT {OBJECT_COLUMNS} FROM ({inner}) AS v \
                     WHERE is_latest = 0 AND is_delete_marker = 0 \
                     AND noncurrent_since < ?{cutoff_idx} AND noncurrent_rank > ?{keep_idx}"
                );
                if let Some(k) = key_idx {
                    let (l, v) = (param_idx, param_idx + 1);
                    param_idx += 2;
                    sql.push_str(&format!(
                        " AND (key > ?{k} OR (key = ?{k} AND (last_modified < ?{l} \
                           OR (last_modified = ?{l} AND COALESCE(version_id, '') < ?{v}))))"
                    ));
                }
                for _ in &tags {
                    let (k, val) = (param_idx, param_idx + 1);
                    param_idx += 2;
                    sql.push_str(&format!(
                        " AND EXISTS (SELECT 1 FROM object_tags \
                         WHERE object_tags.bucket = v.bucket \
                         AND object_tags.key = v.key \
                         AND object_tags.version_id = COALESCE(v.version_id, '') \
                         AND object_tags.tag_key = ?{k} \
                         AND object_tags.tag_value = ?{val})"
                    ));
                }
                sql.push_str(" ORDER BY key ASC, last_modified DESC, COALESCE(version_id, '') DESC");

                let mut params_vec: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(bucket)];
                for value in prefix_params {
                    params_vec.push(Box::new(value));
                }
                if let Some((ref key, _, _)) = after {
                    params_vec.push(Box::new(key.clone()));
                }
                params_vec.push(Box::new(cutoff));
                params_vec.push(Box::new(keep_newer));
                if let Some((_, lm, vid)) = after {
                    params_vec.push(Box::new(lm));
                    params_vec.push(Box::new(vid));
                }
                for (k, v) in tags {
                    params_vec.push(Box::new(k));
                    params_vec.push(Box::new(v));
                }
                push_limit(&mut sql, &mut params_vec, max_keys);

                let mut stmt = conn.prepare_cached(&sql)?;
                let params_refs: Vec<&dyn rusqlite::types::ToSql> =
                    params_vec.iter().map(|p| p.as_ref()).collect();
                let rows = stmt.query_map(params_refs.as_slice(), |row| {
                    Ok(row_to_object_record(row))
                })?;
                let mut records = Vec::new();
                for row in rows {
                    records.push(row??);
                }
                Ok(records)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("list_noncurrent_expired_versions: {e}")))
    }

    async fn list_stale_multipart_uploads(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        cutoff: chrono::DateTime<chrono::Utc>,
        after: Option<(&str, &str)>,
        max_uploads: u32,
    ) -> Result<Vec<MultipartUploadRecord>, ArcaError> {
        let bucket = bucket.to_string();
        let prefix = prefix.map(|s| s.to_string());
        let cutoff_str = cutoff.to_rfc3339();
        let after = after.map(|(key, id)| (key.to_string(), id.to_string()));

        self.read_conn()
            .call(move |conn| {
                let mut sql = String::from(
                    "SELECT upload_id, bucket, key, content_type, initiated_at, metadata, checksum_algorithm, initiator, checksum_type \
                     FROM multipart_uploads \
                     WHERE bucket = ?1 AND initiated_at < ?2",
                );
                let mut param_idx = 3u32;
                let prefix_params = prefix
                    .as_deref()
                    .map(|p| push_prefix_filter(&mut sql, &mut param_idx, p))
                    .unwrap_or_default();
                if after.is_some() {
                    let (k, u) = (param_idx, param_idx + 1);
                    sql.push_str(&format!(" AND (key > ?{k} OR (key = ?{k} AND upload_id > ?{u}))"));
                }
                sql.push_str(" ORDER BY key, upload_id");

                let mut params_vec: Vec<Box<dyn rusqlite::types::ToSql>> =
                    vec![Box::new(bucket), Box::new(cutoff_str)];
                for value in prefix_params {
                    params_vec.push(Box::new(value));
                }
                if let Some((key, id)) = after {
                    params_vec.push(Box::new(key));
                    params_vec.push(Box::new(id));
                }
                push_limit(&mut sql, &mut params_vec, max_uploads);

                let mut stmt = conn.prepare_cached(&sql)?;
                let params_refs: Vec<&dyn rusqlite::types::ToSql> =
                    params_vec.iter().map(|p| p.as_ref()).collect();
                let rows = stmt.query_map(params_refs.as_slice(), |row| {
                    Ok(row_to_multipart_upload_record(row))
                })?;
                let mut uploads = Vec::new();
                for row in rows {
                    uploads.push(row??);
                }
                Ok(uploads)
            })
            .await
            .map_err(|e: TrError| ArcaError::Internal(format!("list_stale_multipart_uploads: {e}")))
    }
}

/// Fetches the latest object version (the row with `is_latest=1`) for a given bucket/key.
/// Used by `put_object` (unversioned) and `delete_object` (unversioned) to find the
/// record to return for blob cleanup.
fn fetch_latest_object(
    conn: &Connection,
    bucket: &str,
    key: &str,
) -> Result<Option<ObjectRecord>, rusqlite::Error> {
    let sql = format!(
        "SELECT {OBJECT_COLUMNS} FROM objects WHERE bucket = ?1 AND key = ?2 AND is_latest = 1"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let result = stmt.query_row(params![bucket, key], |row| Ok(row_to_object_record(row)));
    match result {
        Ok(rec) => Ok(Some(rec?)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Fetches the current object exactly as `MetadataStore::get_object` would
/// see it: the latest version, with delete markers filtered out. Used by
/// `put_object_if` to evaluate `WritePrecondition` against what the
/// handler-side early check already saw.
fn fetch_current_object(
    conn: &Connection,
    bucket: &str,
    key: &str,
) -> Result<Option<ObjectRecord>, rusqlite::Error> {
    let sql = format!(
        "SELECT {OBJECT_COLUMNS} FROM objects WHERE bucket = ?1 AND key = ?2 AND is_latest = 1 AND is_delete_marker = 0"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let result = stmt.query_row(params![bucket, key], |row| Ok(row_to_object_record(row)));
    match result {
        Ok(rec) => Ok(Some(rec?)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Fetches the null-version row (version_id IS NULL) for a given bucket/key.
/// Used in suspended-mode operations to find the record to clean up.
fn fetch_null_version(
    conn: &Connection,
    bucket: &str,
    key: &str,
) -> Result<Option<ObjectRecord>, rusqlite::Error> {
    let sql = format!(
        "SELECT {OBJECT_COLUMNS} FROM objects WHERE bucket = ?1 AND key = ?2 AND version_id IS NULL AND is_tombstone = 0"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let result = stmt.query_row(params![bucket, key], |row| Ok(row_to_object_record(row)));
    match result {
        Ok(rec) => Ok(Some(rec?)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Returns the next node-local monotonic `seq`, advancing the dedicated
/// `object_seq` counter. Stamped on every local write — including
/// `apply_remote_object` — so a peer's changed-since manifest pulls exactly the
/// rows this node wrote since its last visit.
///
/// A standalone counter, NOT `MAX(seq) + 1`: rewriting the highest-seq object
/// DELETEs then re-INSERTs it, which would drop `MAX(seq)` below a caught-up
/// peer's cursor and hide the rewrite. The counter only ever increases. Monotonic
/// without locking because the tokio-rusqlite connection serializes all writes
/// on one thread; the caller runs this inside its transaction.
fn next_object_seq(conn: &Connection) -> Result<i64, rusqlite::Error> {
    conn.execute_cached("UPDATE object_seq SET value = value + 1", [])?;
    conn.query_row_cached("SELECT value FROM object_seq", [], |row| row.get(0))
}

/// Inserts a new object row into the `objects` table.
fn insert_object_row(
    conn: &Connection,
    record: &ObjectRecord,
    metadata_json: &str,
) -> Result<(), rusqlite::Error> {
    let retain_until_str = record.retain_until_date.map(|dt| dt.to_rfc3339());
    let lock_updated_str = record.lock_updated_at.map(|dt| dt.to_rfc3339());
    let content_updated_str = record.content_updated_at.map(|dt| dt.to_rfc3339());
    let parts_json = parts_to_json(record);
    let tags_updated_str = record.tags.as_ref().and_then(|t| t.updated_at).map(|dt| dt.to_rfc3339());
    let seq = next_object_seq(conn)?;
    conn.execute_cached(
        "INSERT INTO objects (bucket, key, blob_id, size, etag, content_type, last_modified, metadata, encryption_algorithm, encryption_key_id, owner, version_id, is_latest, is_delete_marker, retention_mode, retain_until_date, legal_hold_status, storage_class, checksum_algorithm, checksum_value, seq, is_tombstone, lock_updated_at, content_updated_at, parts, tags_updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26)",
        params![
            record.bucket,
            record.key,
            record.blob_id.0,
            record.size as i64,
            record.etag,
            record.content_type,
            record.last_modified.to_rfc3339(),
            metadata_json,
            record.encryption_algorithm,
            record.encryption_key_id,
            record.owner,
            record.version_id,
            record.is_latest as i32,
            record.is_delete_marker as i32,
            record.retention_mode,
            retain_until_str,
            record.legal_hold_status,
            record.storage_class,
            record.checksum_algorithm,
            record.checksum_value,
            seq,
            record.is_tombstone as i32,
            lock_updated_str,
            content_updated_str,
            parts_json,
            tags_updated_str,
        ],
    )?;
    Ok(())
}

/// The part layout of `record` as the JSON text stored in `objects.parts`.
fn parts_to_json(record: &ObjectRecord) -> Option<String> {
    record
        .parts
        .as_ref()
        .and_then(|parts| serde_json::to_string(parts).ok())
}

/// [`MetadataStore::delete_object_if`] inside `tx`, without committing: the
/// authoritative CAS check, then the delete, tombstone or delete marker the
/// bucket's versioning calls for. Shared with the batch delete.
fn delete_latest_in_tx(
    tx: &Connection,
    bucket: &str,
    key: &str,
    pre: &DeletePrecondition,
    marker_owner: &str,
    cluster_mode: bool,
) -> Result<Option<ObjectRecord>, CasError> {
    // Authoritative CAS check against the object being deleted,
    // as `MetadataStore::get_latest_object` would see it
    // (includes a delete marker). An absent object is always
    // `Ok(())` — DeleteObject on a missing key is a no-op, never
    // a precondition failure (existing behaviour).
    if !pre.is_empty() {
        let current = fetch_latest_object(tx, bucket, key)?;
        if let Err(code) = pre.evaluate(current.as_ref()) {
            return Err(CasError::Precondition(code));
        }
    }

    let versioning = get_versioning_state(tx, bucket);

    let result = match versioning {
        VersioningState::Unversioned => {
            let old = fetch_latest_object(tx, bucket, key)?;
            if old.is_some() {
                // Clustered: leave a tombstone (blob cleared, fresh
                // seq) so the deletion propagates via the manifest
                // and anti-entropy can't resurrect it. Single-node:
                // remove the row outright.
                if cluster_mode {
                    let seq = next_object_seq(tx)?;
                    tx.execute_cached(
                        "UPDATE objects SET is_tombstone = 1, is_delete_marker = 0, \
                         blob_id = '', size = 0, last_modified = ?3, seq = ?4 \
                         WHERE bucket = ?1 AND key = ?2",
                        params![bucket, key, chrono::Utc::now().to_rfc3339(), seq],
                    )?;
                } else {
                    tx.execute_cached(
                        "DELETE FROM objects WHERE bucket = ?1 AND key = ?2",
                        params![bucket, key],
                    )?;
                }
                // Clean up tags either way.
                tx.execute_cached(
                    "DELETE FROM object_tags WHERE bucket = ?1 AND key = ?2",
                    params![bucket, key],
                )?;
                if cluster_mode {
                    recompute_is_latest(tx, bucket, key)?;
                }
            }
            old // blob to clean up
        }
        VersioningState::Enabled => {
            // Mark current latest as not-latest.
            tx.execute_cached(
                "UPDATE objects SET is_latest = 0 WHERE bucket = ?1 AND key = ?2 AND is_latest = 1",
                params![bucket, key],
            )?;
            // Insert a delete marker.
            let version_id = uuid::Uuid::new_v4().to_string();
            let now = chrono::Utc::now();
            let seq = next_object_seq(tx)?;
            tx.execute_cached(
                "INSERT INTO objects (bucket, key, blob_id, size, etag, content_type, last_modified, metadata, encryption_algorithm, encryption_key_id, owner, version_id, is_latest, is_delete_marker, retention_mode, retain_until_date, legal_hold_status, storage_class, checksum_algorithm, checksum_value, seq, is_tombstone)
                 VALUES (?1, ?2, '', 0, '', NULL, ?3, '{}', NULL, NULL, ?6, ?4, 1, 1, NULL, NULL, NULL, 'STANDARD', NULL, NULL, ?5, 0)",
                params![bucket, key, now.to_rfc3339(), version_id, seq, marker_owner],
            )?;
            // Return the delete marker so the handler can set response headers.
            Some(ObjectRecord {
                bucket: bucket.to_string(),
                key: key.to_string(),
                blob_id: BlobId(String::new()),
                size: 0,
                etag: String::new(),
                content_type: None,
                last_modified: now,
                metadata: HashMap::new(),
                encryption_algorithm: None,
                encryption_key_id: None,
                owner: marker_owner.to_string(),
                version_id: Some(version_id),
                is_latest: true,
                is_delete_marker: true,
                is_tombstone: false,
                retention_mode: None,
                retain_until_date: None,
                legal_hold_status: None,
                storage_class: "STANDARD".to_string(),
                checksum_algorithm: None,
                checksum_value: None,
                parts: None,
                replication_status: None,
                lock_updated_at: None,
                content_updated_at: None,
                tags: None,
            })
        }
        VersioningState::Suspended => {
            // Delete existing null-version for cleanup.
            let old_null = fetch_null_version(tx, bucket, key)?;
            tx.execute_cached(
                "DELETE FROM objects WHERE bucket = ?1 AND key = ?2 AND version_id IS NULL",
                params![bucket, key],
            )?;
            // Clean up tags from old null-version
            tx.execute_cached(
                "DELETE FROM object_tags WHERE bucket = ?1 AND key = ?2 AND version_id = ''",
                params![bucket, key],
            )?;
            // Mark any remaining latest as not-latest.
            tx.execute_cached(
                "UPDATE objects SET is_latest = 0 WHERE bucket = ?1 AND key = ?2 AND is_latest = 1",
                params![bucket, key],
            )?;
            // Insert delete marker with NULL version_id.
            let now = chrono::Utc::now();
            let seq = next_object_seq(tx)?;
            tx.execute_cached(
                "INSERT INTO objects (bucket, key, blob_id, size, etag, content_type, last_modified, metadata, encryption_algorithm, encryption_key_id, owner, version_id, is_latest, is_delete_marker, retention_mode, retain_until_date, legal_hold_status, storage_class, checksum_algorithm, checksum_value, seq, is_tombstone)
                 VALUES (?1, ?2, '', 0, '', NULL, ?3, '{}', NULL, NULL, ?5, NULL, 1, 1, NULL, NULL, NULL, 'STANDARD', NULL, NULL, ?4, 0)",
                params![bucket, key, now.to_rfc3339(), seq, marker_owner],
            )?;
            old_null // clean up old null-version blob (if any)
        }
    };


    Ok(result)
}

/// [`MetadataStore::delete_object_version_if`] inside `tx`, without
/// committing. Shared with the batch delete.
fn delete_version_in_tx(
    tx: &Connection,
    bucket: &str,
    key: &str,
    version_id: &str,
    pre: &DeletePrecondition,
    cluster_mode: bool,
) -> Result<Option<ObjectRecord>, CasError> {
    // Fetch the version to delete.
    let deleted = {
        let sql = if version_id == "null" {
            format!("SELECT {OBJECT_COLUMNS} FROM objects WHERE bucket = ?1 AND key = ?2 AND version_id IS NULL AND is_tombstone = 0")
        } else {
            format!("SELECT {OBJECT_COLUMNS} FROM objects WHERE bucket = ?1 AND key = ?2 AND version_id = ?3 AND is_tombstone = 0")
        };
        let mut stmt = tx.prepare_cached(&sql)?;
        let result = if version_id == "null" {
            stmt.query_row(params![bucket, key], |row| Ok(row_to_object_record(row)))
        } else {
            stmt.query_row(params![bucket, key, version_id], |row| {
                Ok(row_to_object_record(row))
            })
        };
        match result {
            Ok(rec) => Some(rec?),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(e.into()),
        }
    };

    // Per S3 semantics (and the existing single-version delete
    // handler), the precondition is skipped entirely — never
    // evaluated, never refused — when the targeted version is
    // itself a delete marker.
    if !pre.is_empty() {
        let applies = match &deleted {
            Some(rec) => !rec.is_delete_marker,
            None => true,
        };
        if applies {
            if let Err(code) = pre.evaluate(deleted.as_ref()) {
                return Err(CasError::Precondition(code));
            }
        }
    }

    if let Some(ref rec) = deleted {
        // Clustered: tombstone the version (blob cleared, fresh seq)
        // so the deletion propagates via the manifest and can't be
        // resurrected by anti-entropy. Single-node: remove the row.
        if cluster_mode {
            let seq = next_object_seq(tx)?;
            if version_id == "null" {
                tx.execute_cached(
                    "UPDATE objects SET is_tombstone = 1, is_delete_marker = 0, \
                     blob_id = '', size = 0, last_modified = ?3, seq = ?4 \
                     WHERE bucket = ?1 AND key = ?2 AND version_id IS NULL",
                    params![bucket, key, chrono::Utc::now().to_rfc3339(), seq],
                )?;
            } else {
                tx.execute_cached(
                    "UPDATE objects SET is_tombstone = 1, is_delete_marker = 0, \
                     blob_id = '', size = 0, last_modified = ?4, seq = ?5 \
                     WHERE bucket = ?1 AND key = ?2 AND version_id = ?3",
                    params![bucket, key, version_id, chrono::Utc::now().to_rfc3339(), seq],
                )?;
            }
        } else if version_id == "null" {
            tx.execute_cached(
                "DELETE FROM objects WHERE bucket = ?1 AND key = ?2 AND version_id IS NULL",
                params![bucket, key],
            )?;
        } else {
            tx.execute_cached(
                "DELETE FROM objects WHERE bucket = ?1 AND key = ?2 AND version_id = ?3",
                params![bucket, key, version_id],
            )?;
        }

        // Clean up tags for this version.
        let tag_vid = if version_id == "null" { String::new() } else { version_id.to_string() };
        tx.execute_cached(
            "DELETE FROM object_tags WHERE bucket = ?1 AND key = ?2 AND version_id = ?3",
            params![bucket, key, tag_vid],
        )?;

        // Recompute the latest version deterministically so the
        // single-node and cluster (apply_remote_*) paths agree on
        // the winner: (last_modified, version_id, blob_id) DESC.
        let _ = rec;
        recompute_is_latest(tx, bucket, key)?;
    }


    Ok(deleted)
}

/// Recomputes `is_latest` for a key deterministically: exactly the row with the
/// greatest `(last_modified, version_id, blob_id)` is marked latest, all others
/// not. Shared by the cluster apply paths and `delete_object_version` so every
/// node converges on the same current version without coordination. Respects
/// the unique index `idx_objects_latest` by zeroing all rows before setting the
/// single winner.
///
/// Tombstones (hard-deleted versions kept only for cluster convergence) are
/// EXCLUDED from the winner pick, so a tombstone is never `is_latest` and a
/// query filtering `is_latest = 1` transparently skips deleted rows. Deleting
/// the latest version thus promotes the next live version; deleting the only
/// version leaves no `is_latest` row (the key reads as absent).
fn recompute_is_latest(conn: &Connection, bucket: &str, key: &str) -> Result<(), rusqlite::Error> {
    // `AND is_latest = 1`: SQLite rewrites every row an UPDATE matches, so
    // without it every version of the key would be rewritten.
    conn.execute_cached(
        "UPDATE objects SET is_latest = 0 WHERE bucket = ?1 AND key = ?2 AND is_latest = 1",
        params![bucket, key],
    )?;
    conn.execute_cached(
        "UPDATE objects SET is_latest = 1 WHERE rowid = (
            SELECT rowid FROM objects WHERE bucket = ?1 AND key = ?2 AND is_tombstone = 0
            ORDER BY last_modified DESC, version_id DESC, blob_id DESC
            LIMIT 1
        )",
        params![bucket, key],
    )?;
    Ok(())
}

/// Inserts a replicated object row verbatim, including `replication_status`.
/// `is_latest` is forced to 0 on insert so the unique latest index is never
/// transiently violated; the caller then runs `recompute_is_latest`.
fn insert_replicated_row(
    conn: &Connection,
    record: &ObjectRecord,
    metadata_json: &str,
) -> Result<(), rusqlite::Error> {
    let retain_until_str = record.retain_until_date.map(|dt| dt.to_rfc3339());
    let lock_updated_str = record.lock_updated_at.map(|dt| dt.to_rfc3339());
    let content_updated_str = record.content_updated_at.map(|dt| dt.to_rfc3339());
    let parts_json = parts_to_json(record);
    let tags_updated_str = record.tags.as_ref().and_then(|t| t.updated_at).map(|dt| dt.to_rfc3339());
    let seq = next_object_seq(conn)?;
    conn.execute_cached(
        "INSERT INTO objects (bucket, key, blob_id, size, etag, content_type, last_modified, metadata, encryption_algorithm, encryption_key_id, owner, version_id, is_latest, is_delete_marker, retention_mode, retain_until_date, legal_hold_status, storage_class, checksum_algorithm, checksum_value, replication_status, seq, is_tombstone, lock_updated_at, content_updated_at, parts, tags_updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26)",
        params![
            record.bucket,
            record.key,
            record.blob_id.0,
            record.size as i64,
            record.etag,
            record.content_type,
            record.last_modified.to_rfc3339(),
            metadata_json,
            record.encryption_algorithm,
            record.encryption_key_id,
            record.owner,
            record.version_id,
            record.is_delete_marker as i32,
            record.retention_mode,
            retain_until_str,
            record.legal_hold_status,
            record.storage_class,
            record.checksum_algorithm,
            record.checksum_value,
            record.replication_status,
            seq,
            record.is_tombstone as i32,
            lock_updated_str,
            content_updated_str,
            parts_json,
            tags_updated_str,
        ],
    )?;
    Ok(())
}

/// Appends ` LIMIT ?N` to `sql`, binding `limit` as the last parameter.
///
/// Bound rather than written into the text, so a listing's SQL stays the same
/// whatever page size the client asks for and its prepared statement is reused.
fn push_limit(sql: &mut String, params: &mut Vec<Box<dyn rusqlite::types::ToSql>>, limit: u32) {
    params.push(Box::new(limit));
    sql.push_str(&format!(" LIMIT ?{}", params.len()));
}

/// Appends the filter selecting the keys that start with `prefix` to `sql`,
/// numbering its parameters from `*param_idx` (advanced past them), and
/// returns their values in order.
///
/// A range, not `LIKE 'prefix%'`: SQLite's LIKE ignores ASCII case, while an
/// S3 prefix matches exact bytes, and a range on `key` is an index seek.
fn push_prefix_filter(sql: &mut String, param_idx: &mut u32, prefix: &str) -> Vec<String> {
    let lower = *param_idx;
    *param_idx += 1;
    sql.push_str(&format!(" AND key >= ?{lower}"));
    let mut values = vec![prefix.to_string()];
    if let Some(bound) = prefix_upper_bound(prefix) {
        let upper = *param_idx;
        *param_idx += 1;
        sql.push_str(&format!(" AND key < ?{upper}"));
        values.push(bound);
    }
    values
}

/// The smallest string greater than every string that starts with `prefix`,
/// so `key >= prefix AND key < bound` selects exactly those keys: SQLite
/// compares TEXT bytewise, and the byte order of UTF-8 is code point order.
/// `None` when there is none (an empty prefix, or only `char::MAX`): the lower
/// bound alone is then exact.
fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        let next = match last {
            '\u{d7ff}' => Some('\u{e000}'),
            c => char::from_u32(c as u32 + 1),
        };
        if let Some(next) = next {
            chars.push(next);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

/// Converts a SQLite row to a `BucketInfo`.
///
/// Expects columns: name, created_at, owner.
fn row_to_bucket_info(row: &rusqlite::Row) -> Result<BucketInfo, rusqlite::Error> {
    let created_at_str: String = row.get(1)?;
    let created_at = DateTime::parse_from_rfc3339(&created_at_str)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                Box::new(e),
            )
        })?;

    Ok(BucketInfo {
        name: row.get(0)?,
        created_at,
        owner: row.get(2)?,
    })
}

/// Converts a SQLite row to a `MultipartUploadRecord`.
///
/// Expects columns: upload_id, bucket, key, content_type, initiated_at, metadata.
/// `pub(super)`: the control-snapshot builder reads these tables too (TD-016).
pub(super) fn row_to_multipart_upload_record(
    row: &rusqlite::Row,
) -> Result<MultipartUploadRecord, rusqlite::Error> {
    let initiated_at_str: String = row.get(4)?;
    let initiated_at = DateTime::parse_from_rfc3339(&initiated_at_str)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                4,
                rusqlite::types::Type::Text,
                Box::new(e),
            )
        })?;

    let metadata_json: String = row.get(5)?;
    let metadata: HashMap<String, String> =
        serde_json::from_str(&metadata_json).unwrap_or_default();

    let checksum_algorithm: Option<String> = row.get(6).unwrap_or(None);
    let initiator: String = row.get(7)?;
    let checksum_type: Option<String> = row.get(8).unwrap_or(None);

    Ok(MultipartUploadRecord {
        upload_id: row.get(0)?,
        bucket: row.get(1)?,
        key: row.get(2)?,
        content_type: row.get(3)?,
        initiated_at,
        metadata,
        checksum_algorithm,
        checksum_type,
        initiator,
    })
}

/// Converts a SQLite row to a `PartRecord`.
///
/// Expects columns: upload_id, part_number, blob_id, size, etag, checksum_value, last_modified.
/// `pub(super)`: the control-snapshot builder reads these tables too (TD-016).
pub(super) fn row_to_part_record(row: &rusqlite::Row) -> Result<PartRecord, rusqlite::Error> {
    let checksum_value: Option<String> = row.get(5).unwrap_or(None);
    let last_modified_str: Option<String> = row.get(6).unwrap_or(None);
    let last_modified = last_modified_str.and_then(|s| {
        DateTime::parse_from_rfc3339(&s)
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .ok()
    });
    Ok(PartRecord {
        upload_id: row.get(0)?,
        part_number: row.get(1)?,
        blob_id: BlobId(row.get(2)?),
        size: row.get::<_, i64>(3)? as u64,
        etag: row.get(4)?,
        checksum_value,
        last_modified,
    })
}

/// Converts a SQLite row to an `ObjectRecord`.
///
/// Expects columns: bucket, key, blob_id, size, etag, content_type, last_modified, metadata,
/// encryption_algorithm, encryption_key_id, owner, version_id, is_latest, is_delete_marker.
fn parse_utc(s: &str) -> Option<DateTime<chrono::Utc>> {
    DateTime::parse_from_rfc3339(s).map(|dt| dt.with_timezone(&chrono::Utc)).ok()
}

fn row_to_object_record(row: &rusqlite::Row) -> Result<ObjectRecord, rusqlite::Error> {
    let last_modified_str: String = row.get(6)?;
    let last_modified = DateTime::parse_from_rfc3339(&last_modified_str)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                6,
                rusqlite::types::Type::Text,
                Box::new(e),
            )
        })?;

    let metadata_json: String = row.get(7)?;
    let metadata: HashMap<String, String> =
        serde_json::from_str(&metadata_json).unwrap_or_default();

    let encryption_algorithm: Option<String> = row.get(8)?;
    let encryption_key_id: Option<String> = row.get(9)?;

    let owner: String = row.get(10).unwrap_or_else(|_| "root".to_string());

    let version_id: Option<String> = row.get(11)?;
    let is_latest: bool = row.get::<_, i32>(12).unwrap_or(1) != 0;
    let is_delete_marker: bool = row.get::<_, i32>(13).unwrap_or(0) != 0;

    let retention_mode: Option<String> = row.get(14).unwrap_or(None);
    let retain_until_date_str: Option<String> = row.get(15).unwrap_or(None);
    let retain_until_date = retain_until_date_str.and_then(|s| {
        DateTime::parse_from_rfc3339(&s)
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .ok()
    });
    let legal_hold_status: Option<String> = row.get(16).unwrap_or(None);
    let storage_class: String = row.get(17).unwrap_or_else(|_| "STANDARD".to_string());
    let checksum_algorithm: Option<String> = row.get(18).unwrap_or(None);
    let checksum_value: Option<String> = row.get(19).unwrap_or(None);
    let replication_status: Option<String> = row.get(20).unwrap_or(None);
    let is_tombstone: bool = row.get::<_, i32>(21).unwrap_or(0) != 0;
    let lock_updated_at_str: Option<String> = row.get(22).unwrap_or(None);
    let lock_updated_at = lock_updated_at_str.and_then(|s| {
        DateTime::parse_from_rfc3339(&s)
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .ok()
    });
    let content_updated_at_str: Option<String> = row.get(23).unwrap_or(None);
    let content_updated_at = content_updated_at_str.and_then(|s| {
        DateTime::parse_from_rfc3339(&s)
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .ok()
    });
    let parts: Option<Vec<ObjectPart>> = row
        .get::<_, Option<String>>(24)
        .unwrap_or(None)
        .and_then(|s| serde_json::from_str(&s).ok());
    // Only OBJECT_COLUMNS_FULL selects the tags.
    let tags = row
        .get::<_, String>(26)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .map(|tags| {
            let updated_at: Option<String> = row.get(25).unwrap_or(None);
            ObjectTagSet::new(updated_at.as_deref().and_then(parse_utc), tags)
        });

    Ok(ObjectRecord {
        bucket: row.get(0)?,
        key: row.get(1)?,
        blob_id: BlobId(row.get(2)?),
        size: row.get::<_, i64>(3)? as u64,
        etag: row.get(4)?,
        content_type: row.get(5)?,
        last_modified,
        metadata,
        encryption_algorithm,
        encryption_key_id,
        owner,
        version_id,
        is_latest,
        is_delete_marker,
        is_tombstone,
        retention_mode,
        retain_until_date,
        legal_hold_status,
        storage_class,
        checksum_algorithm,
        checksum_value,
        parts,
        replication_status,
        lock_updated_at,
        content_updated_at,
        tags,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_store() -> SqliteStore {
        SqliteStore::open_in_memory().await.unwrap()
    }

    #[test]
    fn push_limit_binds_the_limit_as_the_next_parameter() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (v INTEGER); INSERT INTO t VALUES (1), (2), (3), (4);")
            .unwrap();
        let mut sql = String::from("SELECT v FROM t WHERE v >= ?1 ORDER BY v");
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(2)];
        push_limit(&mut sql, &mut params, 2);

        assert_eq!(sql, "SELECT v FROM t WHERE v >= ?1 ORDER BY v LIMIT ?2");
        let refs: Vec<&dyn rusqlite::types::ToSql> = params.iter().map(|p| p.as_ref()).collect();
        let mut stmt = conn.prepare(&sql).unwrap();
        let got: Vec<i64> = stmt
            .query_map(refs.as_slice(), |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(got, vec![2, 3]);
    }

    fn make_record(bucket: &str, key: &str) -> ObjectRecord {
        ObjectRecord {
            bucket: bucket.to_string(),
            key: key.to_string(),
            blob_id: BlobId("test-blob-id".to_string()),
            size: 100,
            etag: "abc123".to_string(),
            content_type: Some("text/plain".to_string()),
            last_modified: chrono::Utc::now(),
            metadata: HashMap::new(),
            encryption_algorithm: None,
            encryption_key_id: None,
            owner: "root".to_string(),
            version_id: None,
            is_latest: true,
            is_delete_marker: false,
            is_tombstone: false,
            retention_mode: None,
            retain_until_date: None,
            legal_hold_status: None,
            storage_class: "STANDARD".to_string(),
            checksum_algorithm: None,
            checksum_value: None,
            parts: None,
            replication_status: None,
            lock_updated_at: None,
            content_updated_at: None,
            tags: None,
        }
    }

    /// A write transaction must wait out a WAL write lock held elsewhere for
    /// `busy_timeout`, not fail at once. A reader briefly takes that lock when
    /// it reads a wal-index header the writer is updating; a DEFERRED
    /// transaction that reads before it writes is already a read transaction
    /// when it asks for the lock, so SQLite skips the busy handler and the PUT
    /// failed with "database is locked" under a heavy read load.
    #[tokio::test]
    async fn put_waits_for_a_write_lock_held_by_another_connection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("arca.db");
        let store = SqliteStore::open(&path).await.unwrap();
        store.create_bucket("b").await.unwrap();

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
            conn.execute_batch("COMMIT").unwrap();
        });
        locked_rx.recv().unwrap();

        store.put_object(&make_record("b", "k")).await.unwrap();
        holder.join().unwrap();
        assert!(store.get_object("b", "k").await.unwrap().is_some());
    }

    // -- Group commit of the request-path writes --

    use crate::sqlite::test_support::{commits, count_commits, hold_writer};

    #[tokio::test]
    async fn concurrent_puts_share_one_commit() {
        let store = std::sync::Arc::new(test_store().await);
        store.create_bucket("b").await.unwrap();
        let count = count_commits(store.write_conn()).await;
        let held = hold_writer(store.write_conn()).await;
        let puts: Vec<_> = (0..10)
            .map(|i| {
                let store = store.clone();
                tokio::spawn(async move { store.put_object(&make_record("b", &format!("k{i}"))).await })
            })
            .collect();
        for put in puts {
            put.await.unwrap().unwrap();
        }
        held.await.unwrap();
        assert_eq!(commits(&count), 1);
        assert_eq!(store.list_objects("b", None, None, 100).await.unwrap().len(), 10);
    }

    #[tokio::test]
    async fn a_refused_precondition_fails_only_its_put_in_a_group() {
        let store = std::sync::Arc::new(test_store().await);
        store.create_bucket("b").await.unwrap();
        store.put_object(&make_record("b", "taken")).await.unwrap();
        let count = count_commits(store.write_conn()).await;
        let held = hold_writer(store.write_conn()).await;
        let put = |key: &'static str, pre: WritePrecondition| {
            let store = store.clone();
            tokio::spawn(async move { store.put_object_if(&make_record("b", key), &pre).await })
        };
        let first = put("k1", WritePrecondition::default());
        let refused = put("taken", if_none_match_star());
        let last = put("k2", WritePrecondition::default());
        first.await.unwrap().unwrap();
        expect_precondition_failed(&refused.await.unwrap().unwrap_err());
        last.await.unwrap().unwrap();
        held.await.unwrap();
        assert_eq!(commits(&count), 1);
        let keys: Vec<_> = store
            .list_objects("b", None, None, 100)
            .await
            .unwrap()
            .into_iter()
            .map(|o| o.key)
            .collect();
        assert_eq!(keys, ["k1", "k2", "taken"]);
    }

    #[tokio::test]
    async fn two_create_only_puts_of_one_key_in_a_group_let_exactly_one_win() {
        let store = std::sync::Arc::new(test_store().await);
        store.create_bucket("b").await.unwrap();
        let held = hold_writer(store.write_conn()).await;
        let put = |etag: &'static str| {
            let store = store.clone();
            tokio::spawn(async move {
                let mut record = make_record("b", "k");
                record.etag = etag.to_string();
                store.put_object_if(&record, &if_none_match_star()).await
            })
        };
        let a = put("etag-a");
        let b = put("etag-b");
        let a = a.await.unwrap();
        let b = b.await.unwrap();
        held.await.unwrap();
        assert!(a.is_ok());
        expect_precondition_failed(&b.unwrap_err());
        assert_eq!(store.get_object("b", "k").await.unwrap().unwrap().etag, "etag-a");
    }

    #[tokio::test]
    async fn cluster_seq_follows_the_order_of_a_group() {
        let store = std::sync::Arc::new(cluster_store().await);
        store.create_bucket("b").await.unwrap();
        let held = hold_writer(store.write_conn()).await;
        let puts: Vec<_> = (0..5)
            .map(|i| {
                let store = store.clone();
                tokio::spawn(async move { store.put_object(&make_record("b", &format!("k{i}"))).await })
            })
            .collect();
        for put in puts {
            put.await.unwrap().unwrap();
        }
        held.await.unwrap();
        let seqs: Vec<i64> = store
            .write_conn()
            .call(|c| {
                let mut stmt = c.prepare("SELECT seq FROM objects WHERE bucket = 'b' ORDER BY key")?;
                let seqs = stmt.query_map([], |r| r.get(0))?.collect::<Result<Vec<i64>, _>>()?;
                Ok::<_, rusqlite::Error>(seqs)
            })
            .await
            .unwrap();
        assert!(seqs.windows(2).all(|w| w[0] < w[1]), "seq in submission order: {seqs:?}");
    }

    /// Every request-path write goes through the group committer: submitted
    /// together, they all commit in one transaction.
    #[tokio::test]
    async fn every_request_path_write_joins_the_group() {
        let store = std::sync::Arc::new(test_store().await);
        upload_with_parts(&store).await;
        store.create_multipart_upload(&make_upload("up-2", "b", "key2")).await.unwrap();
        for key in ["del", "del-null", "batch", "tagged"] {
            store.put_object(&make_record("b", key)).await.unwrap();
        }
        store.put_object_tags("b", "tagged", "", &[("a".into(), "1".into())]).await.unwrap();
        let count = count_commits(store.write_conn()).await;
        let held = hold_writer(store.write_conn()).await;

        macro_rules! spawn {
            ($store:ident => $call:expr) => {{
                let $store = store.clone();
                tokio::spawn(async move { $call.await.map(|_| ()) })
            }};
        }
        let writes = vec![
            spawn!(s => s.put_object_tagged_if(&make_record("b", "new"), &WritePrecondition::default(), &[("t".into(), "v".into())])),
            spawn!(s => s.delete_object_if("b", "del", &DeletePrecondition::default(), "root")),
            spawn!(s => s.delete_object_version_if("b", "del-null", "null", &DeletePrecondition::default())),
            spawn!(s => async { s.delete_objects_if("b", &[batch_entry("batch", None, None)], "root").await.into_iter().collect::<Result<Vec<_>, _>>() }),
            spawn!(s => s.complete_multipart_object_tagged("up-1", &make_record("b", "key1"), &WritePrecondition::default(), &[])),
            spawn!(s => s.create_multipart_upload(&make_upload("up-3", "b", "key3"))),
            spawn!(s => s.put_part(&make_part("up-2", 1))),
            spawn!(s => s.delete_multipart_upload("up-2")),
            spawn!(s => s.put_object_tags("b", "new", "", &[("x".into(), "y".into())])),
            spawn!(s => s.delete_object_tags("b", "tagged", "")),
        ];
        for write in writes {
            write.await.unwrap().unwrap();
        }
        held.await.unwrap();
        assert_eq!(commits(&count), 1);
    }

    #[tokio::test]
    async fn list_referenced_blob_ids_excludes_tombstones_includes_parts() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();

        let mut r1 = make_record("b", "k1");
        r1.blob_id = BlobId("blob-1".to_string());
        let mut r2 = make_record("b", "k2");
        r2.blob_id = BlobId("blob-2".to_string());
        store.put_object(&r1).await.unwrap();
        store.put_object(&r2).await.unwrap();

        // An in-progress multipart part references its own blob (must NOT be GC'd).
        let mpu = MultipartUploadRecord {
            upload_id: "u1".to_string(),
            bucket: "b".to_string(),
            key: "big".to_string(),
            content_type: None,
            initiated_at: chrono::Utc::now(),
            metadata: HashMap::new(),
            checksum_algorithm: None,
            checksum_type: None,
            initiator: "root".to_string(),
        };
        store.create_multipart_upload(&mpu).await.unwrap();
        let part = PartRecord {
            upload_id: "u1".to_string(),
            part_number: 1,
            blob_id: BlobId("blob-part".to_string()),
            size: 5,
            etag: "e".to_string(),
            checksum_value: None,
            last_modified: None,
        };
        store.put_part(&part).await.unwrap();

        let refs: std::collections::HashSet<String> = store
            .list_referenced_blob_ids()
            .await
            .unwrap()
            .into_iter()
            .map(|b| b.0)
            .collect();
        assert!(refs.contains("blob-1"));
        assert!(refs.contains("blob-2"));
        assert!(refs.contains("blob-part"));

        // Tombstoning k1 (cluster mode) drops blob-1 from the referenced set, so
        // GC may reclaim its bytes — but blob-2 and the in-progress part stay.
        store.set_cluster_mode(true);
        store.delete_object("b", "k1").await.unwrap();
        let refs2: std::collections::HashSet<String> = store
            .list_referenced_blob_ids()
            .await
            .unwrap()
            .into_iter()
            .map(|b| b.0)
            .collect();
        assert!(
            !refs2.contains("blob-1"),
            "a tombstoned object's blob is no longer referenced"
        );
        assert!(refs2.contains("blob-2"));
        assert!(refs2.contains("blob-part"));
    }

    // -- Stats tests --

    #[tokio::test]
    async fn get_stats_empty() {
        let store = test_store().await;
        let stats = store.get_stats().await.unwrap();
        assert_eq!(stats.bucket_count, 0);
        assert_eq!(stats.object_count, 0);
        assert_eq!(stats.total_size_bytes, 0);
    }

    #[tokio::test]
    async fn get_stats_with_data() {
        let store = test_store().await;
        store.create_bucket("a").await.unwrap();
        store.create_bucket("b").await.unwrap();

        let mut r1 = make_record("a", "key1");
        r1.size = 100;
        store.put_object(&r1).await.unwrap();

        let mut r2 = make_record("a", "key2");
        r2.size = 250;
        r2.blob_id = BlobId("blob-2".to_string());
        store.put_object(&r2).await.unwrap();

        let stats = store.get_stats().await.unwrap();
        assert_eq!(stats.bucket_count, 2);
        assert_eq!(stats.object_count, 2);
        assert_eq!(stats.total_size_bytes, 350);
    }

    #[tokio::test]
    async fn get_stats_after_delete() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();

        let mut r1 = make_record("b", "key1");
        r1.size = 100;
        store.put_object(&r1).await.unwrap();

        store.delete_object("b", "key1").await.unwrap();

        let stats = store.get_stats().await.unwrap();
        assert_eq!(stats.bucket_count, 1);
        assert_eq!(stats.object_count, 0);
        assert_eq!(stats.total_size_bytes, 0);
    }

    // -- Bucket tests --

    #[tokio::test]
    async fn create_and_head_bucket() {
        let store = test_store().await;
        store.create_bucket("my-bucket").await.unwrap();

        let bucket = store
            .head_bucket("my-bucket")
            .await
            .unwrap()
            .expect("bucket should exist");

        assert_eq!(bucket.name, "my-bucket");
    }

    #[tokio::test]
    async fn apply_remote_bucket_upserts_and_is_idempotent() {
        let store = test_store().await;
        let info = BucketInfo {
            name: "replicated".to_string(),
            created_at: chrono::Utc::now(),
            owner: "alice".to_string(),
        };
        // Verbatim insert with no prior create_bucket.
        store.apply_remote_bucket(&info).await.unwrap();
        let got = store
            .head_bucket("replicated")
            .await
            .unwrap()
            .expect("bucket present");
        assert_eq!(got.name, "replicated");
        assert_eq!(got.owner, "alice");

        // Re-delivery with an updated owner overwrites in place, no error.
        let mut info2 = info.clone();
        info2.owner = "bob".to_string();
        store.apply_remote_bucket(&info2).await.unwrap();
        let got2 = store.head_bucket("replicated").await.unwrap().unwrap();
        assert_eq!(got2.owner, "bob");
    }

    #[tokio::test]
    async fn apply_remote_multipart_upload_inserts_and_is_idempotent() {
        let store = test_store().await;
        let record = MultipartUploadRecord {
            upload_id: "u-remote".to_string(),
            bucket: "b".to_string(),
            key: "k".to_string(),
            content_type: Some("text/plain".to_string()),
            initiated_at: chrono::Utc::now(),
            metadata: Default::default(),
            checksum_algorithm: None,
            checksum_type: None,
            initiator: "root".to_string(),
        };
        // Verbatim insert (no local create_multipart_upload first).
        store.apply_remote_multipart_upload(&record).await.unwrap();
        assert!(store.get_multipart_upload("u-remote").await.unwrap().is_some());
        // Re-delivery is a no-op (ON CONFLICT DO NOTHING), never an error.
        store.apply_remote_multipart_upload(&record).await.unwrap();
        assert!(store.get_multipart_upload("u-remote").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn create_duplicate_returns_error() {
        let store = test_store().await;
        store.create_bucket("my-bucket").await.unwrap();

        let result = store.create_bucket("my-bucket").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn head_nonexistent_returns_none() {
        let store = test_store().await;
        let result = store.head_bucket("no-such-bucket").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn list_empty() {
        let store = test_store().await;
        let buckets = store.list_buckets().await.unwrap();
        assert!(buckets.is_empty());
    }

    #[tokio::test]
    async fn list_ordered_by_name() {
        let store = test_store().await;
        store.create_bucket("charlie").await.unwrap();
        store.create_bucket("alpha").await.unwrap();
        store.create_bucket("bravo").await.unwrap();

        let buckets = store.list_buckets().await.unwrap();
        assert_eq!(buckets.len(), 3);
        assert_eq!(buckets[0].name, "alpha");
        assert_eq!(buckets[1].name, "bravo");
        assert_eq!(buckets[2].name, "charlie");
    }

    #[tokio::test]
    async fn delete_existing_bucket() {
        let store = test_store().await;
        store.create_bucket("to-delete").await.unwrap();

        let deleted = store.delete_bucket("to-delete").await.unwrap();
        assert!(deleted);

        let result = store.head_bucket("to-delete").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn delete_nonexistent_returns_false() {
        let store = test_store().await;
        let deleted = store.delete_bucket("no-such-bucket").await.unwrap();
        assert!(!deleted);
    }

    // -- Object tests --

    #[tokio::test]
    async fn put_new_object() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let record = make_record("b", "key1");

        let (old, _vid) = store.put_object(&record).await.unwrap();
        assert!(old.is_none());

        let got = store.get_object("b", "key1").await.unwrap().unwrap();
        assert_eq!(got.key, "key1");
        assert_eq!(got.size, 100);
    }

    #[tokio::test]
    async fn put_overwrite_returns_old() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();

        let mut r1 = make_record("b", "key1");
        r1.blob_id = BlobId("blob-1".to_string());
        r1.size = 100;
        store.put_object(&r1).await.unwrap();

        let mut r2 = make_record("b", "key1");
        r2.blob_id = BlobId("blob-2".to_string());
        r2.size = 200;
        let (old, _vid) = store.put_object(&r2).await.unwrap();
        let old = old.unwrap();

        assert_eq!(old.blob_id.0, "blob-1");
        assert_eq!(old.size, 100);

        let got = store.get_object("b", "key1").await.unwrap().unwrap();
        assert_eq!(got.blob_id.0, "blob-2");
        assert_eq!(got.size, 200);
    }

    #[tokio::test]
    async fn get_nonexistent_object() {
        let store = test_store().await;
        let got = store.get_object("b", "nope").await.unwrap();
        assert!(got.is_none());
    }

    #[tokio::test]
    async fn delete_object_returns_old() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let record = make_record("b", "key1");
        store.put_object(&record).await.unwrap();

        let old = store.delete_object("b", "key1").await.unwrap().unwrap();
        assert_eq!(old.key, "key1");

        let got = store.get_object("b", "key1").await.unwrap();
        assert!(got.is_none());
    }

    #[tokio::test]
    async fn delete_nonexistent_object_returns_none() {
        let store = test_store().await;
        let old = store.delete_object("b", "nope").await.unwrap();
        assert!(old.is_none());
    }

    #[tokio::test]
    async fn bucket_is_empty_true() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        assert!(store.bucket_is_empty("b").await.unwrap());
    }

    #[tokio::test]
    async fn bucket_is_empty_false() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let record = make_record("b", "key1");
        store.put_object(&record).await.unwrap();
        assert!(!store.bucket_is_empty("b").await.unwrap());
    }

    // -- list_objects tests --

    #[tokio::test]
    async fn list_objects_empty_bucket() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let records = store.list_objects("b", None, None, 1000).await.unwrap();
        assert!(records.is_empty());
    }

    #[tokio::test]
    async fn list_objects_all() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        for key in ["c", "a", "b"] {
            let r = make_record("b", key);
            store.put_object(&r).await.unwrap();
        }
        let records = store.list_objects("b", None, None, 1000).await.unwrap();
        assert_eq!(records.len(), 3);
        // Should be sorted by key
        assert_eq!(records[0].key, "a");
        assert_eq!(records[1].key, "b");
        assert_eq!(records[2].key, "c");
    }

    #[tokio::test]
    async fn list_objects_prefix_filter() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        for key in ["photos/a.jpg", "photos/b.jpg", "videos/c.mp4"] {
            let r = make_record("b", key);
            store.put_object(&r).await.unwrap();
        }
        let records = store.list_objects("b", Some("photos/"), None, 1000).await.unwrap();
        assert_eq!(records.len(), 2);
        assert!(records.iter().all(|r| r.key.starts_with("photos/")));
    }

    #[tokio::test]
    async fn list_objects_start_after() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        for key in ["a", "b", "c", "d"] {
            let r = make_record("b", key);
            store.put_object(&r).await.unwrap();
        }
        let records = store.list_objects("b", None, Some("b"), 1000).await.unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].key, "c");
        assert_eq!(records[1].key, "d");
    }

    #[tokio::test]
    async fn list_objects_max_keys() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        for key in ["a", "b", "c", "d"] {
            let r = make_record("b", key);
            store.put_object(&r).await.unwrap();
        }
        let records = store.list_objects("b", None, None, 2).await.unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].key, "a");
        assert_eq!(records[1].key, "b");
    }

    #[tokio::test]
    async fn list_objects_combined() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        for key in ["photos/a", "photos/b", "photos/c", "videos/d"] {
            let r = make_record("b", key);
            store.put_object(&r).await.unwrap();
        }
        let records = store
            .list_objects("b", Some("photos/"), Some("photos/a"), 1)
            .await
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].key, "photos/b");
    }

    #[tokio::test]
    async fn list_objects_special_chars_in_prefix() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        // Keys with SQL LIKE special characters
        for key in ["100%_done", "100%_more", "other"] {
            let r = make_record("b", key);
            store.put_object(&r).await.unwrap();
        }
        let records = store.list_objects("b", Some("100%_"), None, 1000).await.unwrap();
        assert_eq!(records.len(), 2);
        assert!(records.iter().all(|r| r.key.starts_with("100%_")));
    }

    #[test]
    fn prefix_upper_bound_is_the_next_string_after_every_extension() {
        assert_eq!(prefix_upper_bound("abc").as_deref(), Some("abd"));
        assert_eq!(prefix_upper_bound("a/").as_deref(), Some("a0"));
        assert_eq!(prefix_upper_bound("caf\u{e9}").as_deref(), Some("caf\u{ea}"));
        // No string falls between U+D7FF and U+E000: surrogates are not chars.
        assert_eq!(prefix_upper_bound("\u{d7ff}").as_deref(), Some("\u{e000}"));
        // The largest char cannot grow: the bound moves to the char before it.
        assert_eq!(prefix_upper_bound("a\u{10ffff}").as_deref(), Some("b"));
        assert_eq!(prefix_upper_bound("\u{10ffff}"), None);
        assert_eq!(prefix_upper_bound(""), None);
    }

    /// Every prefix filter matches the exact bytes of the prefix, as S3 does:
    /// SQLite's LIKE ignores ASCII case, so `photos/` must not match `Photos/`.
    #[tokio::test]
    async fn prefix_filters_are_case_sensitive() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;
        let old = chrono::Utc::now() - chrono::Duration::days(10);
        for key in ["Photos/a", "photos/b", "PHOTOS/c", "photos", "photos0"] {
            // Two versions each, so every key also has a noncurrent one.
            for i in 0..2 {
                let mut r = make_record("b", key);
                r.blob_id = BlobId(format!("{key}-{i}"));
                r.last_modified = old + chrono::Duration::seconds(i);
                store.put_object(&r).await.unwrap();
            }
            let mut upload = make_upload(&format!("u-{key}"), "b", key);
            upload.initiated_at = old;
            store.create_multipart_upload(&upload).await.unwrap();
        }
        let prefix = Some("photos/");
        let now = chrono::Utc::now();
        let keys = |records: Vec<ObjectRecord>| -> Vec<String> {
            records.into_iter().map(|r| r.key).collect()
        };

        assert_eq!(keys(store.list_objects("b", prefix, None, 100).await.unwrap()), ["photos/b"]);
        assert_eq!(
            keys(store.list_object_versions("b", prefix, None, None, 100).await.unwrap()),
            ["photos/b", "photos/b"]
        );
        assert_eq!(
            keys(store.list_expired_objects("b", prefix, &[], now, None, 100).await.unwrap()),
            ["photos/b"]
        );
        let rule = NoncurrentExpiry { prefix, tags: &[], cutoff: now, keep_newer: 0 };
        assert_eq!(
            keys(store.list_noncurrent_expired_versions("b", &rule, None, 100).await.unwrap()),
            ["photos/b"]
        );
        let uploads = store.list_multipart_uploads("b", prefix, None, None, 100).await.unwrap();
        assert_eq!(uploads.iter().map(|u| u.key.as_str()).collect::<Vec<_>>(), ["photos/b"]);
        let stale = store.list_stale_multipart_uploads("b", prefix, now, None, 100).await.unwrap();
        assert_eq!(stale.iter().map(|u| u.key.as_str()).collect::<Vec<_>>(), ["photos/b"]);
    }

    // -- NoncurrentVersionExpiration listing --

    /// Puts versions of `key` in a versioned bucket, `ages` days old each,
    /// oldest first; blob ids are `{key}-{age}`.
    async fn put_versions(store: &SqliteStore, key: &str, ages: &[i64]) {
        let now = chrono::Utc::now();
        for age in ages {
            let mut r = make_record("b", key);
            r.blob_id = BlobId(format!("{key}-{age}"));
            r.last_modified = now - chrono::Duration::days(*age);
            store.put_object(&r).await.unwrap();
        }
    }

    async fn versioned_store() -> SqliteStore {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;
        store
    }

    /// Lists with the given rule, every page of `page` versions, as blob ids.
    async fn noncurrent_ids(store: &SqliteStore, rule: &NoncurrentExpiry<'_>, page: u32) -> Vec<String> {
        let mut out = Vec::new();
        let mut after: Option<(String, VersionPosition)> = None;
        loop {
            let versions = store
                .list_noncurrent_expired_versions(
                    "b",
                    rule,
                    after.as_ref().map(|(k, p)| (k.as_str(), p)),
                    page,
                )
                .await
                .unwrap();
            out.extend(versions.iter().map(|v| v.blob_id.0.clone()));
            if (versions.len() as u32) < page {
                return out;
            }
            after = versions.last().map(|v| (v.key.clone(), VersionPosition::of(v)));
        }
    }

    fn days_ago(days: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now() - chrono::Duration::days(days)
    }

    #[tokio::test]
    async fn noncurrent_age_counts_from_the_next_newer_version() {
        let store = versioned_store().await;
        // k-365 became noncurrent 100 days ago, k-100 one day ago.
        put_versions(&store, "k", &[365, 100, 1]).await;
        let rule = NoncurrentExpiry { prefix: None, tags: &[], cutoff: days_ago(30), keep_newer: 0 };
        assert_eq!(noncurrent_ids(&store, &rule, 100).await, ["k-365"]);
    }

    #[tokio::test]
    async fn noncurrent_age_counts_from_a_delete_marker() {
        let store = versioned_store().await;
        put_versions(&store, "k", &[365]).await;
        // The delete marker, written now, makes k-365 noncurrent from now.
        store.delete_object("b", "k").await.unwrap();
        let month = NoncurrentExpiry { prefix: None, tags: &[], cutoff: days_ago(30), keep_newer: 0 };
        assert!(noncurrent_ids(&store, &month, 100).await.is_empty());
        let tomorrow = NoncurrentExpiry { cutoff: days_ago(-1), ..month };
        assert_eq!(noncurrent_ids(&store, &tomorrow, 100).await, ["k-365"]);
        // A newer version makes the marker noncurrent: it is never listed.
        let mut r = make_record("b", "k");
        r.blob_id = BlobId("k-new".to_string());
        store.put_object(&r).await.unwrap();
        assert_eq!(noncurrent_ids(&store, &tomorrow, 100).await, ["k-365"]);
    }

    #[tokio::test]
    async fn newer_noncurrent_versions_are_kept() {
        let store = versioned_store().await;
        put_versions(&store, "k", &[90, 80, 70, 60, 50, 1]).await;
        let rule = NoncurrentExpiry { prefix: None, tags: &[], cutoff: days_ago(30), keep_newer: 2 };
        // The two newest noncurrent versions (k-50, k-60) stay.
        assert_eq!(noncurrent_ids(&store, &rule, 100).await, ["k-70", "k-80", "k-90"]);
    }

    #[tokio::test]
    async fn noncurrent_listing_honours_the_tag_filter() {
        let store = versioned_store().await;
        put_versions(&store, "k", &[90, 80, 1]).await;
        let all = store.list_object_versions("b", None, None, None, 10).await.unwrap();
        let tagged = all.iter().find(|v| v.blob_id.0 == "k-90").unwrap();
        let tag = vec![("class".to_string(), "temp".to_string())];
        store.put_object_tags("b", "k", tagged.version_id.as_deref().unwrap(), &tag).await.unwrap();
        let rule = NoncurrentExpiry { prefix: None, tags: &tag, cutoff: days_ago(30), keep_newer: 0 };
        assert_eq!(noncurrent_ids(&store, &rule, 100).await, ["k-90"]);
    }

    #[tokio::test]
    async fn noncurrent_listing_pages_across_and_within_keys() {
        let store = versioned_store().await;
        put_versions(&store, "a", &[90, 80, 70, 40]).await;
        put_versions(&store, "b", &[90, 40]).await;
        put_versions(&store, "c", &[90, 80, 40]).await;
        let rule = NoncurrentExpiry { prefix: None, tags: &[], cutoff: days_ago(30), keep_newer: 0 };
        let expected = ["a-70", "a-80", "a-90", "b-90", "c-80", "c-90"];
        for page in [1, 2, 4, 100] {
            assert_eq!(noncurrent_ids(&store, &rule, page).await, expected, "page {page}");
        }
    }

    #[tokio::test]
    async fn stale_uploads_page_in_key_and_upload_id_order() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        for (id, key) in [("u1", "a"), ("u2", "a"), ("u3", "b"), ("u4", "c")] {
            let mut upload = make_upload(id, "b", key);
            upload.initiated_at = days_ago(10);
            store.create_multipart_upload(&upload).await.unwrap();
        }
        let fresh = make_upload("u5", "b", "d");
        store.create_multipart_upload(&fresh).await.unwrap();

        let mut ids = Vec::new();
        let mut after: Option<(String, String)> = None;
        loop {
            let page = store
                .list_stale_multipart_uploads(
                    "b",
                    None,
                    days_ago(1),
                    after.as_ref().map(|(k, u)| (k.as_str(), u.as_str())),
                    1,
                )
                .await
                .unwrap();
            let Some(last) = page.last() else { break };
            ids.push(last.upload_id.clone());
            after = Some((last.key.clone(), last.upload_id.clone()));
        }
        assert_eq!(ids, ["u1", "u2", "u3", "u4"]);
    }

    // -- Multipart upload tests --

    fn make_upload(upload_id: &str, bucket: &str, key: &str) -> MultipartUploadRecord {
        MultipartUploadRecord {
            upload_id: upload_id.to_string(),
            bucket: bucket.to_string(),
            key: key.to_string(),
            content_type: Some("application/octet-stream".to_string()),
            initiated_at: chrono::Utc::now(),
            metadata: HashMap::new(),
            checksum_algorithm: None,
            checksum_type: None,
            initiator: "root".to_string(),
        }
    }

    fn make_part(upload_id: &str, part_number: u32) -> PartRecord {
        PartRecord {
            upload_id: upload_id.to_string(),
            part_number,
            blob_id: BlobId(format!("blob-{upload_id}-{part_number}")),
            size: 5_242_880,
            etag: format!("etag-{part_number}"),
            checksum_value: None,
            last_modified: None,
        }
    }

    #[tokio::test]
    async fn create_and_get_multipart_upload() {
        let store = test_store().await;
        let upload = make_upload("up-1", "b", "key1");

        store.create_multipart_upload(&upload).await.unwrap();

        let got = store
            .get_multipart_upload("up-1")
            .await
            .unwrap()
            .expect("upload should exist");
        assert_eq!(got.upload_id, "up-1");
        assert_eq!(got.bucket, "b");
        assert_eq!(got.key, "key1");
        assert_eq!(got.content_type.as_deref(), Some("application/octet-stream"));
    }

    #[tokio::test]
    async fn get_nonexistent_upload_returns_none() {
        let store = test_store().await;
        let got = store.get_multipart_upload("no-such").await.unwrap();
        assert!(got.is_none());
    }

    #[tokio::test]
    async fn put_part_new() {
        let store = test_store().await;
        let upload = make_upload("up-1", "b", "key1");
        store.create_multipart_upload(&upload).await.unwrap();

        let part = make_part("up-1", 1);
        let old = store.put_part(&part).await.unwrap();
        assert!(old.is_none());

        let parts = store.list_parts("up-1").await.unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].part_number, 1);
        assert_eq!(parts[0].blob_id.0, "blob-up-1-1");
    }

    #[tokio::test]
    async fn put_part_overwrite_returns_old() {
        let store = test_store().await;
        let upload = make_upload("up-1", "b", "key1");
        store.create_multipart_upload(&upload).await.unwrap();

        let part1 = make_part("up-1", 1);
        store.put_part(&part1).await.unwrap();

        let mut part1_v2 = make_part("up-1", 1);
        part1_v2.blob_id = BlobId("new-blob".to_string());
        let old = store.put_part(&part1_v2).await.unwrap().unwrap();
        assert_eq!(old.blob_id.0, "blob-up-1-1");

        let parts = store.list_parts("up-1").await.unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].blob_id.0, "new-blob");
    }

    #[tokio::test]
    async fn list_parts_ordered() {
        let store = test_store().await;
        let upload = make_upload("up-1", "b", "key1");
        store.create_multipart_upload(&upload).await.unwrap();

        // Insert in reverse order.
        for n in [3, 1, 2] {
            let part = make_part("up-1", n);
            store.put_part(&part).await.unwrap();
        }

        let parts = store.list_parts("up-1").await.unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].part_number, 1);
        assert_eq!(parts[1].part_number, 2);
        assert_eq!(parts[2].part_number, 3);
    }

    #[tokio::test]
    async fn list_parts_empty() {
        let store = test_store().await;
        let parts = store.list_parts("no-such").await.unwrap();
        assert!(parts.is_empty());
    }

    #[tokio::test]
    async fn delete_multipart_upload_returns_parts() {
        let store = test_store().await;
        let upload = make_upload("up-1", "b", "key1");
        store.create_multipart_upload(&upload).await.unwrap();

        let part1 = make_part("up-1", 1);
        let part2 = make_part("up-1", 2);
        store.put_part(&part1).await.unwrap();
        store.put_part(&part2).await.unwrap();

        let parts = store.delete_multipart_upload("up-1").await.unwrap();
        assert_eq!(parts.len(), 2);

        // Upload should be gone.
        let got = store.get_multipart_upload("up-1").await.unwrap();
        assert!(got.is_none());

        // Parts should be gone.
        let parts = store.list_parts("up-1").await.unwrap();
        assert!(parts.is_empty());
    }

    #[tokio::test]
    async fn delete_nonexistent_upload_returns_empty() {
        let store = test_store().await;
        let parts = store.delete_multipart_upload("no-such").await.unwrap();
        assert!(parts.is_empty());
    }

    // -- complete_multipart_object (TD-053) --

    /// An upload with two parts, ready to be completed into `b/key1`.
    async fn upload_with_parts(store: &SqliteStore) {
        store.create_bucket("b").await.unwrap();
        store
            .create_multipart_upload(&make_upload("up-1", "b", "key1"))
            .await
            .unwrap();
        store.put_part(&make_part("up-1", 1)).await.unwrap();
        store.put_part(&make_part("up-1", 2)).await.unwrap();
    }

    #[tokio::test]
    async fn complete_multipart_object_installs_the_object_and_consumes_the_upload() {
        let store = test_store().await;
        upload_with_parts(&store).await;

        let done = store
            .complete_multipart_object("up-1", &make_record("b", "key1"), &WritePrecondition::default())
            .await
            .unwrap();

        assert_eq!(done.parts.len(), 2);
        assert!(done.old.is_none());
        assert!(store.get_object("b", "key1").await.unwrap().is_some());
        assert!(store.get_multipart_upload("up-1").await.unwrap().is_none());
        assert!(store.list_parts("up-1").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn complete_multipart_object_returns_the_overwritten_object() {
        let store = test_store().await;
        upload_with_parts(&store).await;
        let mut previous = make_record("b", "key1");
        previous.blob_id = BlobId("previous-blob".to_string());
        store.put_object(&previous).await.unwrap();

        let done = store
            .complete_multipart_object("up-1", &make_record("b", "key1"), &WritePrecondition::default())
            .await
            .unwrap();

        assert_eq!(done.old.unwrap().blob_id.0, "previous-blob");
    }

    #[tokio::test]
    async fn complete_multipart_object_reports_the_version_id_when_versioned() {
        let store = test_store().await;
        upload_with_parts(&store).await;
        enable_versioning(&store, "b").await;

        let done = store
            .complete_multipart_object("up-1", &make_record("b", "key1"), &WritePrecondition::default())
            .await
            .unwrap();

        let got = store.get_object("b", "key1").await.unwrap().unwrap();
        assert_eq!(done.version_id, got.version_id);
        assert!(done.version_id.is_some());
    }

    #[tokio::test]
    async fn complete_multipart_object_fails_when_the_upload_was_aborted() {
        let store = test_store().await;
        upload_with_parts(&store).await;
        store.delete_multipart_upload("up-1").await.unwrap();

        let err = store
            .complete_multipart_object("up-1", &make_record("b", "key1"), &WritePrecondition::default())
            .await
            .unwrap_err();

        match err {
            ArcaError::S3(e) => assert_eq!(e.code, S3ErrorCode::NoSuchUpload),
            other => panic!("expected NoSuchUpload, got {other:?}"),
        }
        // Nothing may be installed: an object here would point at deleted parts.
        assert!(store.get_object("b", "key1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn complete_multipart_object_twice_installs_only_once() {
        let store = test_store().await;
        upload_with_parts(&store).await;
        let record = make_record("b", "key1");
        store
            .complete_multipart_object("up-1", &record, &WritePrecondition::default())
            .await
            .unwrap();

        let mut second = make_record("b", "key1");
        second.blob_id = BlobId("second-blob".to_string());
        let err = store
            .complete_multipart_object("up-1", &second, &WritePrecondition::default())
            .await
            .unwrap_err();

        assert!(matches!(err, ArcaError::S3(ref e) if e.code == S3ErrorCode::NoSuchUpload));
        let got = store.get_object("b", "key1").await.unwrap().unwrap();
        assert_eq!(got.blob_id, record.blob_id);
    }

    #[tokio::test]
    async fn abort_after_complete_finds_no_parts_to_delete() {
        let store = test_store().await;
        upload_with_parts(&store).await;
        store
            .complete_multipart_object("up-1", &make_record("b", "key1"), &WritePrecondition::default())
            .await
            .unwrap();

        // An abort landing after the Complete must not get the parts back:
        // it would delete the blobs the completed object is made of.
        let parts = store.delete_multipart_upload("up-1").await.unwrap();
        assert!(parts.is_empty());
    }

    #[tokio::test]
    async fn complete_multipart_object_refused_precondition_keeps_the_upload() {
        let store = test_store().await;
        upload_with_parts(&store).await;
        store.put_object(&make_record("b", "key1")).await.unwrap();
        let pre = WritePrecondition {
            if_match: None,
            if_none_match: Some("*".to_string()),
        };

        let err = store
            .complete_multipart_object("up-1", &make_record("b", "key1"), &pre)
            .await
            .unwrap_err();

        assert!(matches!(err, ArcaError::S3(ref e) if e.code == S3ErrorCode::PreconditionFailed));
        // The client may retry: upload and parts must survive.
        assert!(store.get_multipart_upload("up-1").await.unwrap().is_some());
        assert_eq!(store.list_parts("up-1").await.unwrap().len(), 2);
    }

    // -- Versioning tests --

    /// Helper: enable versioning on a bucket.
    async fn enable_versioning(store: &SqliteStore, bucket: &str) {
        store
            .set_bucket_config(bucket, "versioning", "Enabled")
            .await
            .unwrap();
    }

    /// Helper: suspend versioning on a bucket.
    async fn suspend_versioning(store: &SqliteStore, bucket: &str) {
        store
            .set_bucket_config(bucket, "versioning", "Suspended")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn put_object_versioned_generates_version_id() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;

        let r = make_record("b", "key1");
        let (old, _vid) = store.put_object(&r).await.unwrap();
        assert!(old.is_none()); // No blob to clean up

        let got = store.get_object("b", "key1").await.unwrap().unwrap();
        assert!(got.version_id.is_some());
        assert!(got.is_latest);
        assert!(!got.is_delete_marker);
    }

    #[tokio::test]
    async fn put_object_uses_the_proposed_version_id_only_when_versioned() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut record = make_record("b", "k");
        record.version_id = Some("proposed".into());

        let (_, vid) = store.put_object(&record).await.unwrap();
        assert_eq!(vid, None, "unversioned: the proposal is ignored");

        store.set_bucket_config("b", "versioning", "Enabled").await.unwrap();
        let (_, vid) = store.put_object(&record).await.unwrap();
        assert_eq!(vid.as_deref(), Some("proposed"));
        assert_eq!(
            store.get_object("b", "k").await.unwrap().unwrap().version_id.as_deref(),
            Some("proposed")
        );

        store.set_bucket_config("b", "versioning", "Suspended").await.unwrap();
        let (_, vid) = store.put_object(&record).await.unwrap();
        assert_eq!(vid, None, "suspended: the null version");
    }

    #[tokio::test]
    async fn put_object_versioned_preserves_old_versions() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;

        let mut r1 = make_record("b", "key1");
        r1.blob_id = BlobId("blob-1".to_string());
        r1.size = 100;
        store.put_object(&r1).await.unwrap();

        let mut r2 = make_record("b", "key1");
        r2.blob_id = BlobId("blob-2".to_string());
        r2.size = 200;
        let (old, _vid) = store.put_object(&r2).await.unwrap();
        assert!(old.is_none()); // Old version preserved, no cleanup

        // Latest should be r2.
        let got = store.get_object("b", "key1").await.unwrap().unwrap();
        assert_eq!(got.blob_id.0, "blob-2");
        assert_eq!(got.size, 200);

        // list_object_versions should return both.
        let versions = store
            .list_object_versions("b", None, None, None, 100)
            .await
            .unwrap();
        assert_eq!(versions.len(), 2);
        // Newest first.
        assert_eq!(versions[0].blob_id.0, "blob-2");
        assert!(versions[0].is_latest);
        assert_eq!(versions[1].blob_id.0, "blob-1");
        assert!(!versions[1].is_latest);
    }

    #[tokio::test]
    async fn get_object_after_delete_marker_returns_none() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;

        let r = make_record("b", "key1");
        store.put_object(&r).await.unwrap();

        // Delete creates a delete marker.
        let deleted = store.delete_object("b", "key1").await.unwrap();
        assert!(deleted.is_some());
        let dm = deleted.unwrap();
        assert!(dm.is_delete_marker);
        assert!(dm.version_id.is_some());

        // get_object should return None (latest is a delete marker).
        let got = store.get_object("b", "key1").await.unwrap();
        assert!(got.is_none());
    }

    #[tokio::test]
    async fn get_object_version_specific() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;

        let mut r1 = make_record("b", "key1");
        r1.blob_id = BlobId("blob-1".to_string());
        r1.size = 100;
        store.put_object(&r1).await.unwrap();

        let mut r2 = make_record("b", "key1");
        r2.blob_id = BlobId("blob-2".to_string());
        r2.size = 200;
        store.put_object(&r2).await.unwrap();

        // Get the versions to find version IDs.
        let versions = store
            .list_object_versions("b", None, None, None, 100)
            .await
            .unwrap();
        let v1_id = versions[1].version_id.as_ref().unwrap();
        let v2_id = versions[0].version_id.as_ref().unwrap();

        // Fetch specific versions.
        let got_v1 = store
            .get_object_version("b", "key1", v1_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got_v1.blob_id.0, "blob-1");

        let got_v2 = store
            .get_object_version("b", "key1", v2_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got_v2.blob_id.0, "blob-2");
    }

    #[tokio::test]
    async fn delete_object_version_hard_deletes() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;

        let mut r1 = make_record("b", "key1");
        r1.blob_id = BlobId("blob-1".to_string());
        store.put_object(&r1).await.unwrap();

        let mut r2 = make_record("b", "key1");
        r2.blob_id = BlobId("blob-2".to_string());
        store.put_object(&r2).await.unwrap();

        let versions = store
            .list_object_versions("b", None, None, None, 100)
            .await
            .unwrap();
        let v1_id = versions[1].version_id.as_ref().unwrap().clone();

        // Delete the old version permanently.
        let deleted = store
            .delete_object_version("b", "key1", &v1_id)
            .await
            .unwrap();
        assert!(deleted.is_some());
        assert_eq!(deleted.unwrap().blob_id.0, "blob-1");

        // Only one version should remain.
        let versions = store
            .list_object_versions("b", None, None, None, 100)
            .await
            .unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].blob_id.0, "blob-2");
    }

    #[tokio::test]
    async fn delete_object_version_promotes_next_latest() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;

        let mut r1 = make_record("b", "key1");
        r1.blob_id = BlobId("blob-1".to_string());
        store.put_object(&r1).await.unwrap();

        let mut r2 = make_record("b", "key1");
        r2.blob_id = BlobId("blob-2".to_string());
        store.put_object(&r2).await.unwrap();

        let versions = store
            .list_object_versions("b", None, None, None, 100)
            .await
            .unwrap();
        let v2_id = versions[0].version_id.as_ref().unwrap().clone();

        // Delete the latest version permanently.
        store
            .delete_object_version("b", "key1", &v2_id)
            .await
            .unwrap();

        // The old version should now be latest.
        let got = store.get_object("b", "key1").await.unwrap().unwrap();
        assert_eq!(got.blob_id.0, "blob-1");
        assert!(got.is_latest);
    }

    #[tokio::test]
    async fn delete_delete_marker_undeletes_object() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;

        let r = make_record("b", "key1");
        store.put_object(&r).await.unwrap();

        // Create a delete marker.
        let dm = store.delete_object("b", "key1").await.unwrap().unwrap();
        let dm_version_id = dm.version_id.unwrap();

        // Object should be invisible.
        assert!(store.get_object("b", "key1").await.unwrap().is_none());

        // Remove the delete marker.
        let deleted = store
            .delete_object_version("b", "key1", &dm_version_id)
            .await
            .unwrap();
        assert!(deleted.is_some());
        assert!(deleted.unwrap().is_delete_marker);

        // Object should be visible again.
        let got = store.get_object("b", "key1").await.unwrap();
        assert!(got.is_some());
    }

    #[tokio::test]
    async fn list_objects_only_latest_visible() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;

        // Create two versions of key1 and one of key2.
        let mut r1 = make_record("b", "key1");
        r1.blob_id = BlobId("blob-1a".to_string());
        store.put_object(&r1).await.unwrap();

        let mut r2 = make_record("b", "key1");
        r2.blob_id = BlobId("blob-1b".to_string());
        store.put_object(&r2).await.unwrap();

        let r3 = make_record("b", "key2");
        store.put_object(&r3).await.unwrap();

        // list_objects should return only 2 objects (latest of each key).
        let records = store.list_objects("b", None, None, 100).await.unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].key, "key1");
        assert_eq!(records[0].blob_id.0, "blob-1b");
        assert_eq!(records[1].key, "key2");
    }

    #[tokio::test]
    async fn list_object_versions_includes_all() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;

        let mut r1 = make_record("b", "key1");
        r1.blob_id = BlobId("blob-1".to_string());
        store.put_object(&r1).await.unwrap();

        let mut r2 = make_record("b", "key1");
        r2.blob_id = BlobId("blob-2".to_string());
        store.put_object(&r2).await.unwrap();

        // Delete to create a delete marker.
        store.delete_object("b", "key1").await.unwrap();

        let versions = store
            .list_object_versions("b", None, None, None, 100)
            .await
            .unwrap();
        assert_eq!(versions.len(), 3);
        // Most recent first: delete marker, blob-2, blob-1.
        assert!(versions[0].is_delete_marker);
        assert!(versions[0].is_latest);
        assert_eq!(versions[1].blob_id.0, "blob-2");
        assert!(!versions[1].is_latest);
        assert_eq!(versions[2].blob_id.0, "blob-1");
        assert!(!versions[2].is_latest);
    }

    /// Pages through every version of `bucket` the way ListObjectVersions
    /// does: resume after the last key and version of each page ("null" for
    /// the null version). Returns (key, blob_id) in listing order.
    async fn page_all_versions(store: &SqliteStore, bucket: &str, page: u32) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut key_marker: Option<String> = None;
        let mut vid_marker: Option<String> = None;
        loop {
            let rows = store
                .list_object_versions(bucket, None, key_marker.as_deref(), vid_marker.as_deref(), page)
                .await
                .unwrap();
            if rows.is_empty() {
                break;
            }
            let last = rows.last().unwrap();
            key_marker = Some(last.key.clone());
            vid_marker = Some(last.version_id.clone().unwrap_or_else(|| "null".to_string()));
            out.extend(rows.iter().map(|r| (r.key.clone(), r.blob_id.0.clone())));
            assert!(out.len() <= 100, "pagination loops");
        }
        out
    }

    #[tokio::test]
    async fn list_object_versions_pages_within_a_key() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;
        let t0 = chrono::Utc::now();
        for (key, n) in [("a", 5), ("b", 2)] {
            for i in 0..n {
                let mut r = make_record("b", key);
                r.blob_id = BlobId(format!("{key}-{i}"));
                r.last_modified = t0 + chrono::Duration::seconds(i);
                store.put_object(&r).await.unwrap();
            }
        }

        let all = page_all_versions(&store, "b", 2).await;
        let expected: Vec<(String, String)> = ["a-4", "a-3", "a-2", "a-1", "a-0", "b-1", "b-0"]
            .iter()
            .map(|id| (id[..1].to_string(), id.to_string()))
            .collect();
        assert_eq!(all, expected);
    }

    #[tokio::test]
    async fn list_object_versions_pages_versions_sharing_a_timestamp() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;
        let t0 = chrono::Utc::now();
        for i in 0..4 {
            let mut r = make_record("b", "k");
            r.blob_id = BlobId(format!("k-{i}"));
            r.last_modified = t0;
            store.put_object(&r).await.unwrap();
        }

        let mut ids: Vec<String> = page_all_versions(&store, "b", 1).await.into_iter().map(|(_, id)| id).collect();
        assert_eq!(ids.len(), 4, "no version skipped or repeated: {ids:?}");
        ids.sort();
        assert_eq!(ids, ["k-0", "k-1", "k-2", "k-3"]);
    }

    #[tokio::test]
    async fn list_object_versions_pages_past_the_null_version() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let t0 = chrono::Utc::now();
        // The null version (written before versioning), then two real versions.
        let mut null_version = make_record("b", "k");
        null_version.blob_id = BlobId("k-null".into());
        null_version.last_modified = t0;
        store.put_object(&null_version).await.unwrap();
        enable_versioning(&store, "b").await;
        for i in 1..3 {
            let mut r = make_record("b", "k");
            r.blob_id = BlobId(format!("k-{i}"));
            r.last_modified = t0 + chrono::Duration::seconds(i);
            store.put_object(&r).await.unwrap();
        }
        let mut next = make_record("b", "l");
        next.blob_id = BlobId("l-0".into());
        store.put_object(&next).await.unwrap();

        let ids: Vec<String> = page_all_versions(&store, "b", 1).await.into_iter().map(|(_, id)| id).collect();
        assert_eq!(ids, ["k-2", "k-1", "k-null", "l-0"]);
    }

    #[tokio::test]
    async fn list_all_object_versions_crosses_a_page_boundary_inside_a_key() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;
        let t0 = chrono::Utc::now();
        // More versions of one key than a page (1000) holds, then another key.
        for i in 0..1003 {
            let mut r = make_record("b", "k");
            r.blob_id = BlobId(format!("k-{i}"));
            r.last_modified = t0 + chrono::Duration::milliseconds(i);
            store.put_object(&r).await.unwrap();
        }
        let mut last = make_record("b", "z");
        last.blob_id = BlobId("z".into());
        store.put_object(&last).await.unwrap();

        let all = store.list_all_object_versions("b", None).await.unwrap();
        let ids: std::collections::HashSet<&str> = all.iter().map(|r| r.blob_id.0.as_str()).collect();
        assert_eq!(all.len(), 1004);
        assert_eq!(ids.len(), 1004, "no version repeated");
        assert_eq!(all.last().unwrap().key, "z");
    }

    /// Five versions of "k" (k-4 newest) and one of "l".
    async fn five_versions_of_k(store: &SqliteStore) {
        store.create_bucket("b").await.unwrap();
        enable_versioning(store, "b").await;
        let t0 = chrono::Utc::now();
        for i in 0..5 {
            let mut r = make_record("b", "k");
            r.blob_id = BlobId(format!("k-{i}"));
            r.last_modified = t0 + chrono::Duration::seconds(i);
            store.put_object(&r).await.unwrap();
        }
        let mut next = make_record("b", "l");
        next.blob_id = BlobId("l-0".into());
        store.put_object(&next).await.unwrap();
    }

    fn blob_ids(rows: &[ObjectRecord]) -> Vec<&str> {
        rows.iter().map(|r| r.blob_id.0.as_str()).collect()
    }

    #[tokio::test]
    async fn list_object_versions_restarts_the_key_on_an_unknown_version_marker() {
        let store = test_store().await;
        five_versions_of_k(&store).await;

        let rows = store
            .list_object_versions("b", None, Some("k"), Some("no-such-version"), 10)
            .await
            .unwrap();
        assert_eq!(blob_ids(&rows), ["k-4", "k-3", "k-2", "k-1", "k-0", "l-0"]);
    }

    #[tokio::test]
    async fn a_deleted_version_marker_restarts_its_key_without_skipping() {
        let store = test_store().await;
        five_versions_of_k(&store).await;
        let page = store.list_object_versions("b", None, None, None, 2).await.unwrap();
        assert_eq!(blob_ids(&page), ["k-4", "k-3"]);
        let marker = page.last().unwrap();

        store
            .delete_object_version("b", "k", marker.version_id.as_deref().unwrap())
            .await
            .unwrap();

        // The key restarts from its first version (k-4 is listed again, never
        // skipped), then the keys after it follow.
        let rows = store
            .list_object_versions("b", None, Some("k"), marker.version_id.as_deref(), 10)
            .await
            .unwrap();
        assert_eq!(blob_ids(&rows), ["k-4", "k-2", "k-1", "k-0", "l-0"]);
    }

    #[tokio::test]
    async fn list_object_versions_from_survives_a_deleted_marker_version() {
        let store = test_store().await;
        five_versions_of_k(&store).await;
        let page = store.list_object_versions_from("b", None, None, None, 2).await.unwrap();
        assert_eq!(blob_ids(&page), ["k-4", "k-3"]);
        let last = page.last().unwrap();
        let position = VersionPosition::of(last);

        // The page boundary version is deleted before the next page is read.
        store
            .delete_object_version("b", "k", last.version_id.as_deref().unwrap())
            .await
            .unwrap();

        let rest = store
            .list_object_versions_from("b", None, Some("k"), Some(&position), 10)
            .await
            .unwrap();
        assert_eq!(blob_ids(&rest), ["k-2", "k-1", "k-0", "l-0"]);
    }

    #[tokio::test]
    async fn list_object_versions_from_without_a_position_starts_after_the_key() {
        let store = test_store().await;
        five_versions_of_k(&store).await;
        let rows = store.list_object_versions_from("b", None, Some("k"), None, 10).await.unwrap();
        assert_eq!(blob_ids(&rows), ["l-0"]);
    }

    #[tokio::test]
    async fn list_object_versions_from_resumes_after_the_null_version() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let t0 = chrono::Utc::now();
        let mut null_version = make_record("b", "k");
        null_version.blob_id = BlobId("k-null".into());
        null_version.last_modified = t0;
        store.put_object(&null_version).await.unwrap();
        enable_versioning(&store, "b").await;
        let mut newer = make_record("b", "k");
        newer.blob_id = BlobId("k-new".into());
        newer.last_modified = t0 + chrono::Duration::seconds(1);
        store.put_object(&newer).await.unwrap();

        let position = VersionPosition { last_modified: t0, version_id: String::new() };
        let rows = store.list_object_versions_from("b", None, Some("k"), Some(&position), 10).await.unwrap();
        assert!(rows.is_empty(), "nothing is older than the null version: {:?}", blob_ids(&rows));
        let position = VersionPosition::of(&newer);
        let rows = store.list_object_versions_from("b", None, Some("k"), Some(&position), 10).await.unwrap();
        assert_eq!(blob_ids(&rows), ["k-null"]);
    }

    #[tokio::test]
    async fn cluster_tombstones_do_not_keep_a_bucket_non_empty() {
        let store = test_store().await;
        store.set_cluster_mode(true);
        store.create_bucket("b").await.unwrap();
        store.put_object(&make_record("b", "k")).await.unwrap();
        store.delete_object("b", "k").await.unwrap();

        assert!(store.bucket_is_empty("b").await.unwrap(), "only a tombstone is left");
        assert!(store.delete_bucket("b").await.unwrap());
        // DeleteBucket keeps the tombstone: it must still reach the peers.
        let rows = store.list_rows_changed_since(0, 100).await.unwrap();
        assert!(
            rows.iter().any(|(_, r)| r.bucket == "b" && r.key == "k" && r.is_tombstone),
            "the tombstone outlives the bucket"
        );
    }

    #[tokio::test]
    async fn cluster_versioned_bucket_is_empty_once_every_version_is_gone() {
        let store = test_store().await;
        store.set_cluster_mode(true);
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;
        let mut r = make_record("b", "k");
        r.version_id = Some("v1".into());
        store.put_object(&r).await.unwrap();
        store.delete_object("b", "k").await.unwrap(); // delete marker on top

        assert!(!store.bucket_is_empty("b").await.unwrap(), "a delete marker is an object");
        let versions = store.list_object_versions_from("b", Some("k"), None, None, 10).await.unwrap();
        assert_eq!(versions.len(), 2);
        for v in &versions {
            let vid = v.version_id.clone().expect("versioned rows have an id");
            store.delete_object_version("b", "k", &vid).await.unwrap();
        }
        assert!(store.bucket_is_empty("b").await.unwrap(), "only tombstones are left");
    }

    #[tokio::test]
    async fn cluster_tombstone_stops_a_stale_copy_resurrecting_in_a_recreated_bucket() {
        let store = test_store().await;
        store.set_cluster_mode(true);
        store.create_bucket("b").await.unwrap();
        let mut stale = make_record("b", "k");
        stale.last_modified = chrono::Utc::now() - chrono::Duration::seconds(60);
        store.put_object(&stale).await.unwrap();
        store.delete_object("b", "k").await.unwrap();
        assert!(store.delete_bucket("b").await.unwrap());
        store.create_bucket("b").await.unwrap();

        // A node that missed both deletes comes back with its live copy.
        store.apply_remote_object(&stale).await.unwrap();

        assert!(store.get_object("b", "k").await.unwrap().is_none(), "the object resurrected");
        assert!(store.bucket_is_empty("b").await.unwrap());
    }

    /// A bucket recreated with the same name starts clean: no configuration
    /// (a lifecycle rule would expire the new objects), no uploads, no parts.
    #[tokio::test]
    async fn recreated_bucket_inherits_nothing() {
        let store = test_store().await;
        for bucket in ["b", "other"] {
            store.create_bucket(bucket).await.unwrap();
            enable_versioning(&store, bucket).await;
            store.set_bucket_config(bucket, "lifecycle", "rule").await.unwrap();
            let upload_id = format!("up-{bucket}");
            store.create_multipart_upload(&make_upload(&upload_id, bucket, "k")).await.unwrap();
            store.put_part(&make_part(&upload_id, 1)).await.unwrap();
        }

        assert!(store.delete_bucket("b").await.unwrap());
        store.create_bucket("b").await.unwrap();

        assert_eq!(store.get_bucket_config("b", "lifecycle").await.unwrap(), None);
        assert_eq!(store.get_bucket_config("b", "versioning").await.unwrap(), None);
        assert!(store.get_multipart_upload("up-b").await.unwrap().is_none());
        assert!(store.list_parts("up-b").await.unwrap().is_empty());
        // The neighbour is untouched.
        assert!(store.get_bucket_config("other", "lifecycle").await.unwrap().is_some());
        assert!(store.get_multipart_upload("up-other").await.unwrap().is_some());
        assert_eq!(store.list_parts("up-other").await.unwrap().len(), 1);
    }

    /// An unversioned PUT in a recreated bucket keeps the tombstones of the
    /// previous generation's versions, so a node that missed their deletion
    /// cannot re-insert one.
    #[tokio::test]
    async fn unversioned_put_keeps_version_tombstones() {
        let store = test_store().await;
        store.set_cluster_mode(true);
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;
        let mut stale = make_record("b", "k");
        stale.last_modified = chrono::Utc::now() - chrono::Duration::seconds(60);
        let (_, version_id) = store.put_object(&stale).await.unwrap();
        stale.version_id = version_id.clone();
        store.delete_object_version("b", "k", &version_id.unwrap()).await.unwrap();
        assert!(store.delete_bucket("b").await.unwrap());
        store.create_bucket("b").await.unwrap();
        let mut fresh = make_record("b", "k");
        fresh.blob_id = BlobId("fresh".into());
        store.put_object(&fresh).await.unwrap();

        store.apply_remote_object(&stale).await.unwrap();

        let versions = store.list_object_versions("b", None, None, None, 10).await.unwrap();
        assert_eq!(blob_ids(&versions), ["fresh"], "the old version resurrected");
        assert_eq!(store.get_object("b", "k").await.unwrap().unwrap().blob_id.0, "fresh");
    }

    #[tokio::test]
    async fn bucket_is_empty_with_delete_markers() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;

        let r = make_record("b", "key1");
        store.put_object(&r).await.unwrap();

        // Delete the object (creates delete marker).
        store.delete_object("b", "key1").await.unwrap();

        // Bucket is NOT empty (still has versions + delete marker).
        assert!(!store.bucket_is_empty("b").await.unwrap());
    }

    /// Rows written by SQLite on the store's writer connection so far.
    async fn total_changes(store: &SqliteStore) -> u64 {
        store
            .write_conn()
            .call(|c| Ok(c.total_changes()))
            .await
            .map_err(|e: TrError| e)
            .unwrap()
    }

    /// An unversioned overwrite deletes every row of the key before inserting
    /// the new one, so the new row is the key's only row and already the
    /// latest: the PUT must not pay for an `is_latest` fix-up. Rows written:
    /// the old object (deleted), the seq counter and the new object.
    #[tokio::test]
    async fn unversioned_overwrite_writes_no_is_latest_fixup() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        store.put_object(&make_record("b", "key1")).await.unwrap();

        let before = total_changes(&store).await;
        let (old, _) = store.put_object(&make_record("b", "key1")).await.unwrap();
        assert!(old.is_some());
        assert_eq!(total_changes(&store).await - before, 3);

        let got = store.get_object("b", "key1").await.unwrap().unwrap();
        assert!(got.is_latest);
    }

    /// `recompute_is_latest` touches the old and the new latest row only, not
    /// every version of the key (SQLite rewrites each row an UPDATE matches,
    /// even when the value does not change).
    #[tokio::test]
    async fn recompute_is_latest_touches_two_rows_whatever_the_version_count() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;
        for _ in 0..20 {
            store.put_object(&make_record("b", "key1")).await.unwrap();
        }

        let changed = store
            .write_conn()
            .call(|c| {
                let before = c.total_changes();
                recompute_is_latest(c, "b", "key1")?;
                Ok(c.total_changes() - before)
            })
            .await
            .map_err(|e: TrError| e)
            .unwrap();
        assert_eq!(changed, 2);
    }

    #[tokio::test]
    async fn unversioned_bucket_unchanged_behavior() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();

        // No versioning enabled — should work exactly as before.
        let mut r1 = make_record("b", "key1");
        r1.blob_id = BlobId("blob-1".to_string());
        r1.size = 100;
        let (old, _vid) = store.put_object(&r1).await.unwrap();
        assert!(old.is_none());

        let mut r2 = make_record("b", "key1");
        r2.blob_id = BlobId("blob-2".to_string());
        r2.size = 200;
        let (old, _vid) = store.put_object(&r2).await.unwrap();
        // Should return old record for cleanup.
        assert!(old.is_some());
        assert_eq!(old.unwrap().blob_id.0, "blob-1");

        // Only one version in list_object_versions.
        let versions = store
            .list_object_versions("b", None, None, None, 100)
            .await
            .unwrap();
        assert_eq!(versions.len(), 1);

        // get_object returns the latest.
        let got = store.get_object("b", "key1").await.unwrap().unwrap();
        assert_eq!(got.blob_id.0, "blob-2");
        assert!(got.version_id.is_none());

        // delete_object hard-deletes.
        let old = store.delete_object("b", "key1").await.unwrap();
        assert!(old.is_some());
        assert_eq!(old.unwrap().blob_id.0, "blob-2");
        assert!(store.get_object("b", "key1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn put_object_suspended_overwrites_null_version() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();

        // First enable, put an object (gets a real version ID).
        enable_versioning(&store, "b").await;
        let mut r1 = make_record("b", "key1");
        r1.blob_id = BlobId("blob-1".to_string());
        store.put_object(&r1).await.unwrap();

        // Now suspend versioning.
        suspend_versioning(&store, "b").await;

        // Put again — should create a null version, keep the real version.
        let mut r2 = make_record("b", "key1");
        r2.blob_id = BlobId("blob-2".to_string());
        let (old, _vid) = store.put_object(&r2).await.unwrap();
        assert!(old.is_none()); // No previous null version to clean up

        // Put a third time — should overwrite the null version.
        let mut r3 = make_record("b", "key1");
        r3.blob_id = BlobId("blob-3".to_string());
        let (old, _vid) = store.put_object(&r3).await.unwrap();
        // Should return the old null version for cleanup.
        assert!(old.is_some());
        assert_eq!(old.unwrap().blob_id.0, "blob-2");

        // Total versions: real (blob-1) + null (blob-3) = 2
        let versions = store
            .list_object_versions("b", None, None, None, 100)
            .await
            .unwrap();
        assert_eq!(versions.len(), 2);
    }

    #[tokio::test]
    async fn stats_only_count_visible_objects() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;

        let mut r1 = make_record("b", "key1");
        r1.size = 100;
        store.put_object(&r1).await.unwrap();

        let mut r2 = make_record("b", "key1");
        r2.size = 200;
        r2.blob_id = BlobId("blob-2".to_string());
        store.put_object(&r2).await.unwrap();

        let stats = store.get_stats().await.unwrap();
        // Only the latest version counts.
        assert_eq!(stats.object_count, 1);
        assert_eq!(stats.total_size_bytes, 200);
    }

    // ----- Cluster replication: apply_remote_* (Phase 29 HA) -----

    #[tokio::test]
    async fn apply_remote_object_inserts_and_is_visible() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let r = make_record("b", "k"); // null-version
        store.apply_remote_object(&r).await.unwrap();
        let got = store.get_object("b", "k").await.unwrap();
        assert!(got.is_some());
        assert!(got.unwrap().is_latest);
    }

    #[tokio::test]
    async fn apply_remote_object_idempotent() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut r = make_record("b", "k");
        r.version_id = Some("v1".to_string());
        store.apply_remote_object(&r).await.unwrap();
        store.apply_remote_object(&r).await.unwrap();
        let versions = store.list_object_versions("b", None, None, None, 100).await.unwrap();
        assert_eq!(versions.len(), 1, "re-delivery must not duplicate the version");
    }

    #[tokio::test]
    async fn apply_remote_lww_null_version_newest_wins() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let t1 = chrono::Utc::now();
        let t2 = t1 + chrono::Duration::seconds(10);

        let mut older = make_record("b", "k");
        older.version_id = None;
        older.blob_id = BlobId("blob-old".to_string());
        older.last_modified = t1;
        older.etag = "old".to_string();

        let mut newer = make_record("b", "k");
        newer.version_id = None;
        newer.blob_id = BlobId("blob-new".to_string());
        newer.last_modified = t2;
        newer.etag = "new".to_string();

        // Apply out of order (newer first): LWW must still pick the newer one,
        // and there must be exactly one null-version row.
        store.apply_remote_object(&newer).await.unwrap();
        store.apply_remote_object(&older).await.unwrap();

        let got = store.get_object("b", "k").await.unwrap().unwrap();
        assert_eq!(got.etag, "new");
        assert!(got.is_latest);
        let versions = store.list_object_versions("b", None, None, None, 100).await.unwrap();
        assert_eq!(versions.len(), 1, "unversioned key must converge to one row");
    }

    #[tokio::test]
    async fn apply_remote_versioned_recomputes_latest_regardless_of_order() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let t1 = chrono::Utc::now();
        let t2 = t1 + chrono::Duration::seconds(10);

        let mut v1 = make_record("b", "k");
        v1.version_id = Some("v1".to_string());
        v1.blob_id = BlobId("blob-1".to_string());
        v1.last_modified = t1;

        let mut v2 = make_record("b", "k");
        v2.version_id = Some("v2".to_string());
        v2.blob_id = BlobId("blob-2".to_string());
        v2.last_modified = t2;

        // Apply newest first, then oldest: recompute is deterministic on
        // (last_modified, version_id, blob_id), so v2 is latest either way.
        store.apply_remote_object(&v2).await.unwrap();
        store.apply_remote_object(&v1).await.unwrap();

        let versions = store.list_object_versions("b", None, None, None, 100).await.unwrap();
        assert_eq!(versions.len(), 2, "both versions retained");
        assert!(store.get_object_version("b", "k", "v2").await.unwrap().unwrap().is_latest);
        assert!(!store.get_object_version("b", "k", "v1").await.unwrap().unwrap().is_latest);
    }

    #[tokio::test]
    async fn apply_remote_version_delete_promotes_next_latest() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let t1 = chrono::Utc::now();
        let t2 = t1 + chrono::Duration::seconds(10);

        let mut v1 = make_record("b", "k");
        v1.version_id = Some("v1".to_string());
        v1.blob_id = BlobId("blob-1".to_string());
        v1.last_modified = t1;
        let mut v2 = make_record("b", "k");
        v2.version_id = Some("v2".to_string());
        v2.blob_id = BlobId("blob-2".to_string());
        v2.last_modified = t2;

        store.apply_remote_object(&v1).await.unwrap();
        store.apply_remote_object(&v2).await.unwrap();
        // Delete the current latest (v2): v1 must be promoted.
        store.apply_remote_version_delete("b", "k", "v2").await.unwrap();

        let versions = store.list_object_versions("b", None, None, None, 100).await.unwrap();
        assert_eq!(versions.len(), 1);
        assert!(store.get_object_version("b", "k", "v1").await.unwrap().unwrap().is_latest);
    }

    #[tokio::test]
    async fn changed_since_orders_by_seq_and_advances_cursor() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        for k in ["k1", "k2", "k3"] {
            store.put_object(&make_record("b", k)).await.unwrap();
        }

        // From 0: all three, strictly increasing seq (the changed-since cursor).
        let all = store.list_rows_changed_since(0, 100).await.unwrap();
        assert_eq!(all.len(), 3);
        let seqs: Vec<u64> = all.iter().map(|(s, _)| *s).collect();
        assert!(seqs.windows(2).all(|w| w[0] < w[1]), "seq must ascend: {seqs:?}");

        // A peer that already saw the first row asks for everything newer.
        let after_first = store.list_rows_changed_since(seqs[0], 100).await.unwrap();
        assert_eq!(after_first.len(), 2);
        assert_eq!(after_first[0].0, seqs[1]);

        // Overwriting k1 (unversioned) stamps a fresh, higher seq so the rewrite
        // is re-pulled even though the peer already had the old k1.
        store.put_object(&make_record("b", "k1")).await.unwrap();
        let after_all = store.list_rows_changed_since(seqs[2], 100).await.unwrap();
        assert_eq!(after_all.len(), 1, "only the rewritten k1 is newer");
        assert_eq!(after_all[0].1.key, "k1");
        assert!(after_all[0].0 > seqs[2]);
    }

    #[tokio::test]
    async fn changed_since_respects_limit() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        for k in ["k1", "k2", "k3"] {
            store.put_object(&make_record("b", k)).await.unwrap();
        }
        let page = store.list_rows_changed_since(0, 2).await.unwrap();
        assert_eq!(page.len(), 2, "limit caps the batch");
    }

    #[tokio::test]
    async fn current_object_seq_tracks_the_counter() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        assert_eq!(store.current_object_seq().await.unwrap(), 0, "fresh store");

        store.put_object(&make_record("b", "k1")).await.unwrap();
        store.put_object(&make_record("b", "k2")).await.unwrap();
        let after_writes = store.current_object_seq().await.unwrap();
        let max_listed = store
            .list_rows_changed_since(0, 100)
            .await
            .unwrap()
            .iter()
            .map(|(s, _)| *s)
            .max()
            .unwrap();
        assert_eq!(
            after_writes, max_listed,
            "counter equals the highest assigned seq"
        );
        // Reading must not advance it.
        assert_eq!(store.current_object_seq().await.unwrap(), after_writes);
    }

    #[tokio::test]
    async fn lock_changes_stamp_a_fresh_seq() {
        // Lock changes stamp a fresh seq: retention/legal-hold UPDATEs must advance the row's seq so a peer
        // that was down during the lock change pulls it via changed-since
        // (real-time fan-out is otherwise the only path that carries it).
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        store.put_object(&make_record("b", "k")).await.unwrap();
        let baseline = store.current_object_seq().await.unwrap();

        assert!(store
            .set_object_retention("b", "k", None, Some("GOVERNANCE"), Some("2030-01-01T00:00:00Z"))
            .await
            .unwrap());
        let after_retention = store.list_rows_changed_since(baseline, 100).await.unwrap();
        assert_eq!(after_retention.len(), 1, "retention change must be manifest-visible");
        assert_eq!(after_retention[0].1.retention_mode.as_deref(), Some("GOVERNANCE"));

        let mid = store.current_object_seq().await.unwrap();
        assert!(store.set_object_legal_hold("b", "k", None, Some("ON")).await.unwrap());
        let after_hold = store.list_rows_changed_since(mid, 100).await.unwrap();
        assert_eq!(after_hold.len(), 1, "legal-hold change must be manifest-visible");
        assert_eq!(after_hold[0].1.legal_hold_status.as_deref(), Some("ON"));
    }

    #[tokio::test]
    async fn lock_changes_stamp_a_fresh_seq_on_versioned_rows() {
        // Same fresh-seq guarantee for the explicit version_id branch. Seeded via
        // apply_remote_object (verbatim insert): put_object generates its own
        // version ids.
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut rec = make_record("b", "k");
        rec.version_id = Some("v1".to_string());
        store.apply_remote_object(&rec).await.unwrap();
        let baseline = store.current_object_seq().await.unwrap();

        assert!(store
            .set_object_retention("b", "k", Some("v1"), Some("COMPLIANCE"), Some("2031-01-01T00:00:00Z"))
            .await
            .unwrap());
        assert!(store.set_object_legal_hold("b", "k", Some("v1"), Some("OFF")).await.unwrap());
        let changed = store.list_rows_changed_since(baseline, 100).await.unwrap();
        // Two lock updates on the same row → the row appears once, at the
        // newest seq, carrying both columns.
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].1.retention_mode.as_deref(), Some("COMPLIANCE"));
        assert_eq!(changed[0].1.legal_hold_status.as_deref(), Some("OFF"));
    }

    #[tokio::test]
    async fn changed_since_includes_remote_applied_rows() {
        // apply_remote_object must also stamp seq, so a row this node learned
        // from a peer is itself pulled by a third node's changed-since scan
        // (transitive reconciliation A→B→C).
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        store.put_object(&make_record("b", "local")).await.unwrap();

        let mut remote = make_record("b", "remote");
        remote.version_id = Some("v-remote".to_string());
        store.apply_remote_object(&remote).await.unwrap();

        let all = store.list_rows_changed_since(0, 100).await.unwrap();
        let keys: Vec<&str> = all.iter().map(|(_, r)| r.key.as_str()).collect();
        assert!(keys.contains(&"remote"), "remote-applied row must carry a seq: {keys:?}");
        // The remote row's seq is the highest (applied last).
        let remote_seq = all.iter().find(|(_, r)| r.key == "remote").unwrap().0;
        let local_seq = all.iter().find(|(_, r)| r.key == "local").unwrap().0;
        assert!(remote_seq > local_seq);
    }

    #[tokio::test]
    async fn apply_remote_object_noops_on_identical_rows() {
        // Identical-row redelivery no-op: re-applying a row a node already holds must not rewrite it nor
        // stamp a fresh seq, otherwise two caught-up nodes redeliver their
        // whole object tables to each other on every anti-entropy pass.
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();

        let mut versioned = make_record("b", "k");
        versioned.version_id = Some("v1".to_string());
        store.apply_remote_object(&versioned).await.unwrap();
        let after_first = store.current_object_seq().await.unwrap();
        store.apply_remote_object(&versioned).await.unwrap();
        assert_eq!(
            store.current_object_seq().await.unwrap(),
            after_first,
            "identical versioned re-apply must be a no-op"
        );

        let null_version = make_record("b", "nv");
        store.apply_remote_object(&null_version).await.unwrap();
        let after_nv = store.current_object_seq().await.unwrap();
        store.apply_remote_object(&null_version).await.unwrap();
        assert_eq!(
            store.current_object_seq().await.unwrap(),
            after_nv,
            "identical null-version re-apply must be a no-op"
        );
    }

    #[tokio::test]
    async fn apply_remote_object_still_applies_lock_only_changes() {
        // Fresh seq + lock-state ordering + identical-row no-op interplay: a row equal on the LWW tuple (last_modified,
        // blob_id) but with a NEWER lock state (lock_updated_at) must still be
        // applied — the equal-timestamp lock tiebreak exists for exactly this
        // case (set_object_retention stamps lock_updated_at, so the fanned-out
        // / manifest row always carries it).
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut rec = make_record("b", "k");
        rec.version_id = Some("v1".to_string());
        store.apply_remote_object(&rec).await.unwrap();
        let seq_before = store.current_object_seq().await.unwrap();

        let mut locked = rec.clone();
        locked.retention_mode = Some("GOVERNANCE".to_string());
        locked.retain_until_date =
            Some(chrono::DateTime::parse_from_rfc3339("2031-01-01T00:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc));
        locked.lock_updated_at = Some(chrono::Utc::now());
        store.apply_remote_object(&locked).await.unwrap();
        assert!(
            store.current_object_seq().await.unwrap() > seq_before,
            "lock-only change must be applied and re-stamped"
        );
        let got = store.get_object_version("b", "k", "v1").await.unwrap().unwrap();
        assert_eq!(got.retention_mode.as_deref(), Some("GOVERNANCE"));
    }

    #[tokio::test]
    async fn apply_remote_object_stale_copy_cannot_clobber_newer_lock_state() {
        // Lock-state ordering regression (the retention clobber): after a lock change,
        // re-applying the STALE pre-lock copy of the same version (same
        // last_modified, no lock columns, no lock_updated_at) — exactly what a
        // restarted peer redelivers from its full manifest — must be a no-op,
        // not a clobber. The old `>=` guard let it through in both directions.
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut stale = make_record("b", "k");
        stale.version_id = Some("v1".to_string());
        store.apply_remote_object(&stale).await.unwrap();

        // The local lock change (stamps seq + lock_updated_at).
        assert!(store
            .set_object_retention("b", "k", None, Some("GOVERNANCE"), Some("2031-01-01T00:00:00Z"))
            .await
            .unwrap());
        let seq_after_lock = store.current_object_seq().await.unwrap();

        // The stale copy comes back (e.g. pulled from a peer that never
        // learned the lock change): it must NOT win.
        store.apply_remote_object(&stale).await.unwrap();
        let got = store.get_object_version("b", "k", "v1").await.unwrap().unwrap();
        assert_eq!(
            got.retention_mode.as_deref(),
            Some("GOVERNANCE"),
            "a stale equal-timestamp copy must not clobber a newer lock state"
        );
        assert_eq!(
            store.current_object_seq().await.unwrap(),
            seq_after_lock,
            "the rejected stale copy must not stamp a fresh seq (no churn, no propagation)"
        );
    }

    #[tokio::test]
    async fn apply_remote_object_stale_copy_cannot_clobber_lock_on_null_version() {
        // Lock-state ordering, null-version branch: same regression for unversioned objects —
        // the (last_modified, blob_id) register ties, and lock_updated_at must
        // break the tie instead of the old blob_id `>=` pass-through.
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let stale = make_record("b", "k"); // version_id = None
        store.apply_remote_object(&stale).await.unwrap();

        assert!(store
            .set_object_legal_hold("b", "k", None, Some("ON"))
            .await
            .unwrap());

        store.apply_remote_object(&stale).await.unwrap();
        let got = store.get_object("b", "k").await.unwrap().unwrap();
        assert_eq!(
            got.legal_hold_status.as_deref(),
            Some("ON"),
            "a stale equal-register copy must not clobber a newer legal hold"
        );
    }

    #[tokio::test]
    async fn lock_updates_stamp_lock_updated_at() {
        // Lock-state ordering: both lock mutations must record WHEN the lock state changed —
        // the LWW dimension the apply guards order ties by.
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        store.put_object(&make_record("b", "k")).await.unwrap();
        assert!(store.get_object("b", "k").await.unwrap().unwrap().lock_updated_at.is_none());

        store
            .set_object_retention("b", "k", None, Some("GOVERNANCE"), Some("2031-01-01T00:00:00Z"))
            .await
            .unwrap();
        let after_retention = store.get_object("b", "k").await.unwrap().unwrap().lock_updated_at;
        assert!(after_retention.is_some());

        store.set_object_legal_hold("b", "k", None, Some("ON")).await.unwrap();
        let after_hold = store.get_object("b", "k").await.unwrap().unwrap().lock_updated_at;
        assert!(after_hold > after_retention, "each lock change refreshes the stamp");
    }

    /// A store with cluster mode on, so hard deletes tombstone instead of remove.
    async fn cluster_store() -> SqliteStore {
        let store = SqliteStore::open_in_memory().await.unwrap();
        store.set_cluster_mode(true);
        store
    }

    #[tokio::test]
    async fn cluster_hard_delete_leaves_tombstone_invisible_to_reads() {
        let store = cluster_store().await;
        store.create_bucket("b").await.unwrap();
        store.put_object(&make_record("b", "k")).await.unwrap();
        store.delete_object("b", "k").await.unwrap();

        // Invisible to S3 reads (the object is deleted)...
        assert!(store.get_object("b", "k").await.unwrap().is_none());
        assert!(store.get_latest_object("b", "k").await.unwrap().is_none());
        assert!(store.list_objects("b", None, None, 100).await.unwrap().is_empty());

        // ...but present as a tombstone in the changed-since manifest, so the
        // deletion propagates to peers and is not resurrected by anti-entropy.
        let rows = store.list_rows_changed_since(0, 100).await.unwrap();
        let tomb = rows.iter().find(|(_, r)| r.key == "k").expect("tombstone in manifest");
        assert!(tomb.1.is_tombstone);
        assert_eq!(tomb.1.blob_id.0, "", "tombstone carries no blob");
    }

    #[tokio::test]
    async fn single_node_hard_delete_removes_row_without_tombstone() {
        let store = test_store().await; // cluster mode off
        store.create_bucket("b").await.unwrap();
        store.put_object(&make_record("b", "k")).await.unwrap();
        store.delete_object("b", "k").await.unwrap();

        assert!(store.get_object("b", "k").await.unwrap().is_none());
        // Single node removes the row outright — no tombstone overhead.
        let rows = store.list_rows_changed_since(0, 100).await.unwrap();
        assert!(rows.iter().all(|(_, r)| !r.is_tombstone), "single node must not tombstone");
        assert!(!rows.iter().any(|(_, r)| r.key == "k"), "row removed");
    }

    #[tokio::test]
    async fn tombstone_blocks_anti_entropy_resurrection() {
        // Delete a version (tombstone), then a peer that missed the delete ships
        // the still-live version row via anti-entropy. It must NOT resurrect.
        let store = cluster_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;
        let (_, vid) = store.put_object(&make_record("b", "k")).await.unwrap();
        let vid = vid.unwrap();

        store.delete_object_version("b", "k", &vid).await.unwrap();
        assert!(store.get_object_version("b", "k", &vid).await.unwrap().is_none());

        // Stale live copy of the same version (its original, older last_modified).
        let mut stale = make_record("b", "k");
        stale.version_id = Some(vid.clone());
        stale.last_modified = chrono::Utc::now() - chrono::Duration::seconds(60);
        store.apply_remote_object(&stale).await.unwrap();

        assert!(
            store.get_object_version("b", "k", &vid).await.unwrap().is_none(),
            "a stale live row must not resurrect a tombstoned version"
        );
    }

    #[tokio::test]
    async fn purge_tombstones_deletes_by_age() {
        let store = cluster_store().await;
        store.create_bucket("b").await.unwrap();
        store.put_object(&make_record("b", "k1")).await.unwrap();
        store.put_object(&make_record("b", "k2")).await.unwrap();
        store.delete_object("b", "k1").await.unwrap();
        store.delete_object("b", "k2").await.unwrap();

        // A past cutoff keeps the just-created tombstones; a future cutoff (past
        // their grace) removes them.
        assert_eq!(
            store.purge_tombstones(chrono::Utc::now() - chrono::Duration::days(1)).await.unwrap(),
            0
        );
        assert_eq!(
            store.purge_tombstones(chrono::Utc::now() + chrono::Duration::seconds(1)).await.unwrap(),
            2
        );
    }

    // -- Re-encryption (Phase 30 M0) --

    #[tokio::test]
    async fn update_object_encryption_sets_and_clears_columns() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        store.put_object(&make_record("b", "k")).await.unwrap();
        let seq_before = store.current_object_seq().await.unwrap();

        // Set encryption metadata in place (same blob_id).
        assert!(store
            .update_object_encryption("b", "k", None, Some("AES256"), Some("deadbeef"))
            .await
            .unwrap());
        let got = store.get_object("b", "k").await.unwrap().unwrap();
        assert_eq!(got.encryption_algorithm.as_deref(), Some("AES256"));
        assert_eq!(got.encryption_key_id.as_deref(), Some("deadbeef"));
        assert_eq!(got.blob_id.0, "test-blob-id", "blob_id is unchanged in place");
        // The change bumped the node-local seq so it travels via the manifest.
        assert!(store.current_object_seq().await.unwrap() > seq_before);

        // Clearing (after a decrypt) drops both columns.
        assert!(store
            .update_object_encryption("b", "k", None, None, None)
            .await
            .unwrap());
        let got = store.get_object("b", "k").await.unwrap().unwrap();
        assert!(got.encryption_algorithm.is_none());
        assert!(got.encryption_key_id.is_none());

        // Missing object → no row updated.
        assert!(!store
            .update_object_encryption("b", "missing", None, Some("AES256"), None)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn update_object_encryption_cas_swaps_only_on_matching_blob_id() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut r = make_record("b", "k");
        r.blob_id = BlobId("old-blob".to_string());
        store.put_object(&r).await.unwrap();

        // CAS with the wrong old blob_id does nothing (a concurrent overwrite won).
        assert!(!store
            .update_object_encryption_cas(
                "b",
                "k",
                None,
                &BlobId("stale".to_string()),
                &BlobId("new-blob".to_string()),
                Some("AES256"),
                Some("deadbeef"),
            )
            .await
            .unwrap());
        let got = store.get_object("b", "k").await.unwrap().unwrap();
        assert_eq!(got.blob_id.0, "old-blob");
        assert!(got.encryption_algorithm.is_none());

        // CAS with the matching old blob_id swaps the blob and sets encryption.
        assert!(store
            .update_object_encryption_cas(
                "b",
                "k",
                None,
                &BlobId("old-blob".to_string()),
                &BlobId("new-blob".to_string()),
                Some("AES256"),
                Some("deadbeef"),
            )
            .await
            .unwrap());
        let got = store.get_object("b", "k").await.unwrap().unwrap();
        assert_eq!(got.blob_id.0, "new-blob");
        assert_eq!(got.encryption_algorithm.as_deref(), Some("AES256"));
        assert_eq!(got.encryption_key_id.as_deref(), Some("deadbeef"));
    }

    #[tokio::test]
    async fn apply_remote_reencrypted_row_converges_via_content_updated_at() {
        // A re-encrypted row keeps the same last_modified but changes blob_id +
        // encryption columns and stamps a fresh content_updated_at (its own LWW
        // dimension, TD-021). It MUST be adopted by a peer (cluster
        // convergence), and a stale plain copy with the same last_modified must
        // NOT clobber it back.
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut orig = make_record("b", "k");
        orig.blob_id = BlobId("old-blob".to_string());
        store.put_object(&orig).await.unwrap();
        let stored = store.get_object("b", "k").await.unwrap().unwrap();
        assert!(stored.encryption_algorithm.is_none());

        let mut reenc = stored.clone();
        reenc.blob_id = BlobId("new-blob".to_string());
        reenc.encryption_algorithm = Some("AES256".to_string());
        reenc.encryption_key_id = Some("deadbeef".to_string());
        reenc.content_updated_at = Some(stored.last_modified + chrono::Duration::seconds(5));

        store.apply_remote_object(&reenc).await.unwrap();
        let after = store.get_object("b", "k").await.unwrap().unwrap();
        assert_eq!(after.blob_id.0, "new-blob");
        assert_eq!(after.encryption_algorithm.as_deref(), Some("AES256"));

        // Re-applying the stale plain copy (content_updated_at None, same
        // last_modified) must not revert the re-encryption.
        store.apply_remote_object(&stored).await.unwrap();
        let after2 = store.get_object("b", "k").await.unwrap().unwrap();
        assert_eq!(
            after2.blob_id.0, "new-blob",
            "stale plain copy must not clobber the re-encryption"
        );
        assert_eq!(after2.encryption_algorithm.as_deref(), Some("AES256"));
    }

    #[tokio::test]
    async fn apply_remote_reencryption_and_lock_change_merge_independently() {
        // TD-021: the whole point of the dedicated content_updated_at dimension.
        // A re-encryption (content columns, content_updated_at) and a lock
        // change (lock columns, lock_updated_at) can race on two nodes over the
        // same version. Neither must clobber the other: after both are applied
        // in EITHER order the row must carry BOTH the new blob AND the new lock
        // state. Reusing one timestamp for both (the pre-fix behaviour) made the
        // later-applied whole-row copy revert the other group.
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut orig = make_record("b", "k");
        orig.version_id = Some("v1".to_string());
        orig.blob_id = BlobId("old-blob".to_string());
        store.apply_remote_object(&orig).await.unwrap();
        let base = store.get_object_version("b", "k", "v1").await.unwrap().unwrap();

        // Node A re-encrypts (content group only).
        let mut reenc = base.clone();
        reenc.blob_id = BlobId("new-blob".to_string());
        reenc.encryption_algorithm = Some("AES256".to_string());
        reenc.encryption_key_id = Some("deadbeef".to_string());
        reenc.content_updated_at = Some(base.last_modified + chrono::Duration::seconds(5));

        // Node B locks the SAME original version (lock group only, still the
        // old plain blob — B never saw the re-encryption).
        let mut locked = base.clone();
        locked.retention_mode = Some("GOVERNANCE".to_string());
        locked.retain_until_date = Some(base.last_modified + chrono::Duration::days(3650));
        locked.lock_updated_at = Some(base.last_modified + chrono::Duration::seconds(7));

        // Apply re-encryption then lock: lock must not revert the blob.
        store.apply_remote_object(&reenc).await.unwrap();
        store.apply_remote_object(&locked).await.unwrap();
        let merged = store.get_object_version("b", "k", "v1").await.unwrap().unwrap();
        assert_eq!(merged.blob_id.0, "new-blob", "lock must not revert re-encryption");
        assert_eq!(merged.encryption_algorithm.as_deref(), Some("AES256"));
        assert_eq!(merged.retention_mode.as_deref(), Some("GOVERNANCE"), "lock preserved");

        // And the reverse order on a fresh key must converge to the same state.
        let mut orig2 = make_record("b", "k2");
        orig2.version_id = Some("v1".to_string());
        orig2.blob_id = BlobId("old-blob".to_string());
        store.apply_remote_object(&orig2).await.unwrap();
        let base2 = store.get_object_version("b", "k2", "v1").await.unwrap().unwrap();
        let mut reenc2 = base2.clone();
        reenc2.blob_id = BlobId("new-blob".to_string());
        reenc2.encryption_algorithm = Some("AES256".to_string());
        reenc2.content_updated_at = Some(base2.last_modified + chrono::Duration::seconds(5));
        let mut locked2 = base2.clone();
        locked2.retention_mode = Some("GOVERNANCE".to_string());
        locked2.retain_until_date = Some(base2.last_modified + chrono::Duration::days(3650));
        locked2.lock_updated_at = Some(base2.last_modified + chrono::Duration::seconds(7));
        store.apply_remote_object(&locked2).await.unwrap();
        store.apply_remote_object(&reenc2).await.unwrap();
        let merged2 = store.get_object_version("b", "k2", "v1").await.unwrap().unwrap();
        assert_eq!(merged2.blob_id.0, "new-blob", "re-encryption applied after lock");
        assert_eq!(merged2.retention_mode.as_deref(), Some("GOVERNANCE"), "lock not reverted by re-encryption");
    }

    // -- conditional-write CAS unit tests (put_object_if / delete_object_if /
    // delete_object_version_if) --

    fn expect_precondition_failed(err: &ArcaError) {
        match err {
            ArcaError::S3(e) => assert_eq!(e.code, S3ErrorCode::PreconditionFailed),
            other => panic!("expected S3(PreconditionFailed), got {other:?}"),
        }
    }

    fn expect_no_such_key(err: &ArcaError) {
        match err {
            ArcaError::S3(e) => assert_eq!(e.code, S3ErrorCode::NoSuchKey),
            other => panic!("expected S3(NoSuchKey), got {other:?}"),
        }
    }

    fn if_match(etag: &str) -> WritePrecondition {
        WritePrecondition {
            if_match: Some(format!("\"{etag}\"")),
            if_none_match: None,
        }
    }

    fn if_none_match_star() -> WritePrecondition {
        WritePrecondition {
            if_match: None,
            if_none_match: Some("*".to_string()),
        }
    }

    #[tokio::test]
    async fn put_object_if_cas_hit_commits_unversioned() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut r1 = make_record("b", "key1");
        r1.etag = "etag-1".to_string();
        store.put_object_if(&r1, &WritePrecondition::default()).await.unwrap();

        let mut r2 = make_record("b", "key1");
        r2.etag = "etag-2".to_string();
        let (old, _vid) = store.put_object_if(&r2, &if_match("etag-1")).await.unwrap();
        assert_eq!(old.unwrap().etag, "etag-1");
        assert_eq!(store.get_object("b", "key1").await.unwrap().unwrap().etag, "etag-2");
    }

    #[tokio::test]
    async fn put_object_if_cas_miss_writes_nothing_unversioned() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut r1 = make_record("b", "key1");
        r1.etag = "etag-1".to_string();
        store.put_object_if(&r1, &WritePrecondition::default()).await.unwrap();

        let mut r2 = make_record("b", "key1");
        r2.etag = "etag-2".to_string();
        let err = store.put_object_if(&r2, &if_match("stale")).await.unwrap_err();
        expect_precondition_failed(&err);

        // Nothing was written: ETag unchanged, exactly one row for the key.
        assert_eq!(store.get_object("b", "key1").await.unwrap().unwrap().etag, "etag-1");
        let versions = store.list_object_versions("b", None, None, None, 100).await.unwrap();
        assert_eq!(versions.len(), 1);
    }

    #[tokio::test]
    async fn put_object_if_cas_hit_commits_versioned() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;

        let mut r1 = make_record("b", "key1");
        r1.etag = "etag-1".to_string();
        store.put_object_if(&r1, &WritePrecondition::default()).await.unwrap();

        let mut r2 = make_record("b", "key1");
        r2.etag = "etag-2".to_string();
        store.put_object_if(&r2, &if_match("etag-1")).await.unwrap();

        let versions = store.list_object_versions("b", None, None, None, 100).await.unwrap();
        assert_eq!(versions.len(), 2, "the accepted write created a new version");
    }

    #[tokio::test]
    async fn put_object_if_cas_miss_writes_nothing_versioned() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;

        let mut r1 = make_record("b", "key1");
        r1.etag = "etag-1".to_string();
        store.put_object_if(&r1, &WritePrecondition::default()).await.unwrap();

        let mut r2 = make_record("b", "key1");
        r2.etag = "etag-2".to_string();
        let err = store.put_object_if(&r2, &if_match("stale")).await.unwrap_err();
        expect_precondition_failed(&err);

        let versions = store.list_object_versions("b", None, None, None, 100).await.unwrap();
        assert_eq!(versions.len(), 1, "the refused write must not create a new version");
        assert_eq!(versions[0].etag, "etag-1");
    }

    #[tokio::test]
    async fn put_object_if_cas_hit_commits_suspended() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        suspend_versioning(&store, "b").await;

        let mut r1 = make_record("b", "key1");
        r1.etag = "etag-1".to_string();
        store.put_object_if(&r1, &WritePrecondition::default()).await.unwrap();

        let mut r2 = make_record("b", "key1");
        r2.etag = "etag-2".to_string();
        store.put_object_if(&r2, &if_match("etag-1")).await.unwrap();
        assert_eq!(store.get_object("b", "key1").await.unwrap().unwrap().etag, "etag-2");
    }

    #[tokio::test]
    async fn put_object_if_cas_miss_writes_nothing_suspended() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        suspend_versioning(&store, "b").await;

        let mut r1 = make_record("b", "key1");
        r1.etag = "etag-1".to_string();
        store.put_object_if(&r1, &WritePrecondition::default()).await.unwrap();

        let mut r2 = make_record("b", "key1");
        r2.etag = "etag-2".to_string();
        let err = store.put_object_if(&r2, &if_match("stale")).await.unwrap_err();
        expect_precondition_failed(&err);
        assert_eq!(store.get_object("b", "key1").await.unwrap().unwrap().etag, "etag-1");
    }

    #[tokio::test]
    async fn put_object_if_if_match_on_absent_object_is_no_such_key() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let r = make_record("b", "missing");
        let err = store.put_object_if(&r, &if_match("anything")).await.unwrap_err();
        expect_no_such_key(&err);
        assert!(store.get_object("b", "missing").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn put_object_if_none_match_star_refuses_on_existing_commits_on_absent() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();

        // Absent key: If-None-Match: * commits.
        let mut r1 = make_record("b", "key1");
        r1.etag = "etag-1".to_string();
        store.put_object_if(&r1, &if_none_match_star()).await.unwrap();

        // Existing key: If-None-Match: * is refused, nothing changes.
        let mut r2 = make_record("b", "key1");
        r2.etag = "etag-2".to_string();
        let err = store.put_object_if(&r2, &if_none_match_star()).await.unwrap_err();
        expect_precondition_failed(&err);
        assert_eq!(store.get_object("b", "key1").await.unwrap().unwrap().etag, "etag-1");
    }

    #[tokio::test]
    async fn delete_object_if_etag_mismatch_refuses_row_survives() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut r = make_record("b", "key1");
        r.etag = "etag-1".to_string();
        store.put_object_if(&r, &WritePrecondition::default()).await.unwrap();

        let pre = DeletePrecondition {
            if_match: Some("\"stale\"".to_string()),
            if_match_last_modified: None,
            if_match_size: None,
            if_match_blob_id: None,
        };
        let err = store.delete_object_if("b", "key1", &pre, "root").await.unwrap_err();
        expect_precondition_failed(&err);
        assert!(store.get_object("b", "key1").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn delete_object_version_if_blob_id_mismatch_refuses_row_survives() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut r = make_record("b", "key1");
        r.blob_id = BlobId("blob-now".to_string());
        store.put_object(&r).await.unwrap();

        let pre = DeletePrecondition {
            if_match_blob_id: Some(BlobId("blob-scanned".to_string())),
            ..Default::default()
        };
        let err = store.delete_object_version_if("b", "key1", "null", &pre).await.unwrap_err();
        expect_precondition_failed(&err);
        assert!(store.get_object("b", "key1").await.unwrap().is_some());

        let pre = DeletePrecondition {
            if_match_blob_id: Some(BlobId("blob-now".to_string())),
            ..Default::default()
        };
        store.delete_object_version_if("b", "key1", "null", &pre).await.unwrap();
        assert!(store.get_object("b", "key1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn delete_object_if_size_mismatch_refuses_row_survives() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut r = make_record("b", "key1");
        r.size = 100;
        store.put_object_if(&r, &WritePrecondition::default()).await.unwrap();

        let pre = DeletePrecondition {
            if_match: None,
            if_match_last_modified: None,
            if_match_size: Some(999),
            if_match_blob_id: None,
        };
        let err = store.delete_object_if("b", "key1", &pre, "root").await.unwrap_err();
        expect_precondition_failed(&err);
        assert!(store.get_object("b", "key1").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn delete_object_if_last_modified_mismatch_refuses_row_survives() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let r = make_record("b", "key1");
        let last_modified = r.last_modified;
        store.put_object_if(&r, &WritePrecondition::default()).await.unwrap();

        let pre = DeletePrecondition {
            if_match: None,
            if_match_last_modified: Some(last_modified + chrono::Duration::seconds(60)),
            if_match_size: None,
            if_match_blob_id: None,
        };
        let err = store.delete_object_if("b", "key1", &pre, "root").await.unwrap_err();
        expect_precondition_failed(&err);
        assert!(store.get_object("b", "key1").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn delete_object_if_cas_hit_deletes() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut r = make_record("b", "key1");
        r.etag = "etag-1".to_string();
        store.put_object_if(&r, &WritePrecondition::default()).await.unwrap();

        let pre = DeletePrecondition {
            if_match: Some("\"etag-1\"".to_string()),
            if_match_last_modified: None,
            if_match_size: None,
            if_match_blob_id: None,
        };
        let deleted = store.delete_object_if("b", "key1", &pre, "root").await.unwrap();
        assert!(deleted.is_some());
        assert!(store.get_object("b", "key1").await.unwrap().is_none());
    }

    // -- x-amz-tagging-count in the object query --

    fn tags(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn the_tag_count_follows_every_object_column() {
        assert_eq!(OBJECT_COLUMNS.split(',').count(), TAG_COUNT_INDEX);
    }

    #[tokio::test]
    async fn get_object_with_tag_count_counts_the_current_version_tags() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        store.put_object(&make_record("b", "tagged")).await.unwrap();
        store.put_object(&make_record("b", "plain")).await.unwrap();
        store
            .put_object_tags("b", "tagged", "", &tags(&[("a", "1"), ("b", "2")]))
            .await
            .unwrap();

        let (record, count) = store.get_object_with_tag_count("b", "tagged").await.unwrap().unwrap();
        assert_eq!(record.key, "tagged");
        assert_eq!(count, 2);
        let (_, count) = store.get_object_with_tag_count("b", "plain").await.unwrap().unwrap();
        assert_eq!(count, 0);
        assert!(store.get_object_with_tag_count("b", "missing").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn get_object_version_with_tag_count_counts_that_version_tags() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        // A null version with one tag, then versioning on and a tagged version.
        store.put_object(&make_record("b", "k")).await.unwrap();
        store.put_object_tags("b", "k", "", &tags(&[("n", "1")])).await.unwrap();
        enable_versioning(&store, "b").await;
        let (_, v2) = store.put_object(&make_record("b", "k")).await.unwrap();
        let v2 = v2.unwrap();
        store
            .put_object_tags("b", "k", &v2, &tags(&[("x", "1"), ("y", "2"), ("z", "3")]))
            .await
            .unwrap();

        let (_, count) = store.get_object_version_with_tag_count("b", "k", &v2).await.unwrap().unwrap();
        assert_eq!(count, 3);
        let (record, count) =
            store.get_object_version_with_tag_count("b", "k", "null").await.unwrap().unwrap();
        assert!(record.version_id.is_none());
        assert_eq!(count, 1);
        let (_, count) = store.get_object_with_tag_count("b", "k").await.unwrap().unwrap();
        assert_eq!(count, 3, "the current version is v2");
        assert!(store.get_object_version_with_tag_count("b", "k", "nope").await.unwrap().is_none());
    }

    // -- DeleteObjects in one transaction --

    fn batch_entry(key: &str, version_id: Option<&str>, if_match: Option<&str>) -> BatchDeleteEntry {
        BatchDeleteEntry {
            key: key.to_string(),
            version_id: version_id.map(str::to_string),
            pre: DeletePrecondition {
                if_match: if_match.map(str::to_string),
                ..Default::default()
            },
        }
    }

    #[tokio::test]
    async fn delete_objects_if_applies_each_entry_like_the_single_key_calls() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        store.put_object(&make_record("b", "k1")).await.unwrap();
        store.put_object(&make_record("b", "k2")).await.unwrap();

        let entries = [
            batch_entry("k1", None, None),
            batch_entry("missing", None, None),
            batch_entry("k2", None, None),
        ];
        let results = store.delete_objects_if("b", &entries, "root").await;

        assert_eq!(results.len(), 3);
        assert_eq!(results[0].as_ref().unwrap().as_ref().unwrap().key, "k1");
        assert!(results[1].as_ref().unwrap().is_none());
        assert_eq!(results[2].as_ref().unwrap().as_ref().unwrap().key, "k2");
        assert!(store.get_object("b", "k1").await.unwrap().is_none());
        assert!(store.get_object("b", "k2").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn delete_objects_if_a_failed_precondition_fails_only_its_entry() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        store.put_object(&make_record("b", "k1")).await.unwrap();
        store.put_object(&make_record("b", "k2")).await.unwrap();

        let entries = [
            batch_entry("k1", None, Some("\"not-the-etag\"")),
            batch_entry("k2", None, None),
        ];
        let results = store.delete_objects_if("b", &entries, "root").await;

        assert!(matches!(
            &results[0],
            Err(ArcaError::S3(e)) if e.code == S3ErrorCode::PreconditionFailed
        ));
        assert!(results[1].as_ref().unwrap().is_some());
        assert!(store.get_object("b", "k1").await.unwrap().is_some());
        assert!(store.get_object("b", "k2").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn delete_objects_if_creates_markers_and_removes_versions() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;
        store.put_object(&make_record("b", "k1")).await.unwrap();
        let (_, k2_version) = store.put_object(&make_record("b", "k2")).await.unwrap();
        let k2_version = k2_version.unwrap();

        let entries = [
            batch_entry("k1", None, None),
            batch_entry("k2", Some(&k2_version), None),
        ];
        let results = store.delete_objects_if("b", &entries, "alice").await;

        let marker = results[0].as_ref().unwrap().as_ref().unwrap();
        assert!(marker.is_delete_marker);
        assert_eq!(marker.owner, "alice");
        let removed = results[1].as_ref().unwrap().as_ref().unwrap();
        assert_eq!(removed.version_id.as_deref(), Some(k2_version.as_str()));

        // k1 now reads as deleted (marker on top), k2 has no version left.
        assert!(store.get_object("b", "k1").await.unwrap().is_none());
        assert!(store.get_object_version("b", "k2", &k2_version).await.unwrap().is_none());
    }

    // -- owner recorded on the rows (TD-042) --

    #[tokio::test]
    async fn put_object_stores_the_record_owner() {
        let store = test_store().await;
        for (bucket, state) in [("plain", None), ("enabled", Some(true)), ("suspended", Some(false))] {
            store.create_bucket(bucket).await.unwrap();
            match state {
                Some(true) => enable_versioning(&store, bucket).await,
                Some(false) => suspend_versioning(&store, bucket).await,
                None => {}
            }
            let mut r = make_record(bucket, "key1");
            r.owner = "alice".to_string();
            store.put_object_if(&r, &WritePrecondition::default()).await.unwrap();
            let stored = store.get_object(bucket, "key1").await.unwrap().unwrap();
            assert_eq!(stored.owner, "alice", "bucket {bucket}");
        }
    }

    // -- multipart checksum: part layout and checksum type (TD-046) --

    fn layout() -> Vec<ObjectPart> {
        vec![
            ObjectPart { part_number: 1, size: 5 * 1024 * 1024, checksum: Some("JRTCyQ==".to_string()) },
            ObjectPart { part_number: 2, size: 1024, checksum: None },
        ]
    }

    #[tokio::test]
    async fn put_object_stores_the_part_layout() {
        let store = test_store().await;
        for (bucket, versioned) in [("plain", false), ("enabled", true)] {
            store.create_bucket(bucket).await.unwrap();
            if versioned {
                enable_versioning(&store, bucket).await;
            }
            let mut r = make_record(bucket, "key1");
            r.parts = Some(layout());
            let (_, version_id) = store.put_object_if(&r, &WritePrecondition::default()).await.unwrap();
            let got = store
                .get_object_parts(bucket, "key1", version_id.as_deref())
                .await
                .unwrap();
            assert_eq!(got, Some(layout()), "bucket {bucket}");
        }
    }

    #[tokio::test]
    async fn the_hot_reads_do_not_load_the_part_layout() {
        // A GET, a HEAD or a listing never needs the layout of a multipart
        // object, which can run to 10,000 parts: it is read on demand.
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut r = make_record("b", "key1");
        r.parts = Some(layout());
        store.put_object_if(&r, &WritePrecondition::default()).await.unwrap();

        assert_eq!(store.get_object("b", "key1").await.unwrap().unwrap().parts, None);
        assert_eq!(store.get_latest_object("b", "key1").await.unwrap().unwrap().parts, None);
        assert_eq!(store.list_objects("b", None, None, 10).await.unwrap()[0].parts, None);
        // ...while it is stored: the on-demand read still finds it.
        assert_eq!(store.get_object_parts("b", "key1", None).await.unwrap(), Some(layout()));
    }

    #[tokio::test]
    async fn get_object_parts_is_none_without_a_layout_or_an_object() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        store
            .put_object_if(&make_record("b", "plain"), &WritePrecondition::default())
            .await
            .unwrap();
        assert_eq!(store.get_object_parts("b", "plain", None).await.unwrap(), None);
        assert_eq!(store.get_object_parts("b", "missing", None).await.unwrap(), None);
        assert_eq!(store.get_object_parts("b", "plain", Some("no-such-version")).await.unwrap(), None);
    }

    #[tokio::test]
    async fn get_object_parts_follows_the_version() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;
        let mut first = make_record("b", "key1");
        first.parts = Some(layout());
        let (_, v1) = store.put_object_if(&first, &WritePrecondition::default()).await.unwrap();
        let (_, v2) = store
            .put_object_if(&make_record("b", "key1"), &WritePrecondition::default())
            .await
            .unwrap();
        assert_eq!(store.get_object_parts("b", "key1", v1.as_deref()).await.unwrap(), Some(layout()));
        assert_eq!(store.get_object_parts("b", "key1", v2.as_deref()).await.unwrap(), None);
    }

    #[tokio::test]
    async fn complete_multipart_object_stores_the_part_layout() {
        let store = test_store().await;
        upload_with_parts(&store).await;
        let mut r = make_record("b", "key1");
        r.parts = Some(layout());
        r.checksum_algorithm = Some("CRC32".to_string());
        r.checksum_value = Some("WgDhBQ==".to_string());
        store
            .complete_multipart_object("up-1", &r, &WritePrecondition::default())
            .await
            .unwrap();
        assert_eq!(store.get_object_parts("b", "key1", None).await.unwrap(), Some(layout()));
        let stored = store.get_object("b", "key1").await.unwrap().unwrap();
        assert_eq!(stored.checksum_value.as_deref(), Some("WgDhBQ=="));
    }

    #[tokio::test]
    async fn a_replicated_object_keeps_the_part_layout() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut r = make_record("b", "key1");
        r.parts = Some(layout());
        store.apply_remote_object(&r).await.unwrap();
        assert_eq!(store.get_object_parts("b", "key1", None).await.unwrap(), Some(layout()));
    }

    #[tokio::test]
    async fn the_replication_manifest_carries_the_part_layout() {
        // Peers pull the rows of this node from the manifest: without the
        // layout in it, a replica would never learn it.
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut r = make_record("b", "key1");
        r.parts = Some(layout());
        store.put_object_if(&r, &WritePrecondition::default()).await.unwrap();
        let rows = store.list_rows_changed_since(0, 10).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1.parts, Some(layout()));
    }

    #[tokio::test]
    async fn a_lock_register_merge_keeps_the_stored_part_layout() {
        // An incoming copy of the same content with a newer lock state is merged
        // into the local row, which is read back and rewritten: the layout the
        // incoming copy does not carry must survive.
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut local = make_record("b", "key1");
        local.parts = Some(layout());
        store.apply_remote_object(&local).await.unwrap();

        let mut incoming = local.clone();
        incoming.parts = None;
        incoming.retention_mode = Some("GOVERNANCE".to_string());
        incoming.retain_until_date = Some(chrono::Utc::now() + chrono::Duration::days(1));
        incoming.lock_updated_at = Some(chrono::Utc::now());
        store.apply_remote_object(&incoming).await.unwrap();

        let stored = store.get_object("b", "key1").await.unwrap().unwrap();
        assert_eq!(stored.retention_mode.as_deref(), Some("GOVERNANCE"), "the merge happened");
        assert_eq!(store.get_object_parts("b", "key1", None).await.unwrap(), Some(layout()));
    }

    #[tokio::test]
    async fn multipart_upload_stores_the_checksum_type() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut upload = make_upload("up-1", "b", "key1");
        upload.checksum_algorithm = Some("CRC32".to_string());
        upload.checksum_type = Some("FULL_OBJECT".to_string());
        store.create_multipart_upload(&upload).await.unwrap();

        let got = store.get_multipart_upload("up-1").await.unwrap().unwrap();
        assert_eq!(got.checksum_type.as_deref(), Some("FULL_OBJECT"));
        let listed = store.list_multipart_uploads("b", None, None, None, 10).await.unwrap();
        assert_eq!(listed[0].checksum_type.as_deref(), Some("FULL_OBJECT"));

        // An upload that named no type keeps none (the default is derived).
        store.create_multipart_upload(&make_upload("up-2", "b", "key2")).await.unwrap();
        assert_eq!(store.get_multipart_upload("up-2").await.unwrap().unwrap().checksum_type, None);
    }

    #[tokio::test]
    async fn multipart_upload_stores_the_initiator() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let mut upload = make_upload("up-1", "b", "key1");
        upload.initiator = "alice".to_string();
        store.create_multipart_upload(&upload).await.unwrap();

        let got = store.get_multipart_upload("up-1").await.unwrap().unwrap();
        assert_eq!(got.initiator, "alice");
        let listed = store
            .list_multipart_uploads("b", None, None, None, 10)
            .await
            .unwrap();
        assert_eq!(listed[0].initiator, "alice");
    }

    #[tokio::test]
    async fn create_bucket_owned_records_the_owner() {
        let store = test_store().await;
        store.create_bucket_owned("b", "alice").await.unwrap();
        let info = store.head_bucket("b").await.unwrap().unwrap();
        assert_eq!(info.owner, "alice");
        let listed = store.list_buckets().await.unwrap();
        assert_eq!(listed[0].owner, "alice");
    }

    #[tokio::test]
    async fn create_bucket_defaults_to_the_root_owner() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        assert_eq!(store.head_bucket("b").await.unwrap().unwrap().owner, "root");
    }

    #[tokio::test]
    async fn create_bucket_owned_rejects_a_duplicate() {
        let store = test_store().await;
        store.create_bucket_owned("b", "alice").await.unwrap();
        assert!(store.create_bucket_owned("b", "bob").await.is_err());
        assert_eq!(store.head_bucket("b").await.unwrap().unwrap().owner, "alice");
    }

    #[tokio::test]
    async fn delete_marker_takes_the_given_owner_when_versioned() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;
        store
            .put_object_if(&make_record("b", "key1"), &WritePrecondition::default())
            .await
            .unwrap();

        let marker = store
            .delete_object_if("b", "key1", &DeletePrecondition::default(), "alice")
            .await
            .unwrap()
            .unwrap();
        assert!(marker.is_delete_marker);
        assert_eq!(marker.owner, "alice");
        let stored = store.get_latest_object("b", "key1").await.unwrap().unwrap();
        assert!(stored.is_delete_marker);
        assert_eq!(stored.owner, "alice");
    }

    #[tokio::test]
    async fn delete_marker_takes_the_given_owner_when_suspended() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        suspend_versioning(&store, "b").await;
        store
            .put_object_if(&make_record("b", "key1"), &WritePrecondition::default())
            .await
            .unwrap();

        store
            .delete_object_if("b", "key1", &DeletePrecondition::default(), "alice")
            .await
            .unwrap();
        let stored = store.get_latest_object("b", "key1").await.unwrap().unwrap();
        assert!(stored.is_delete_marker);
        assert_eq!(stored.owner, "alice");
    }

    #[tokio::test]
    async fn delete_object_default_marks_with_root() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;
        store
            .put_object_if(&make_record("b", "key1"), &WritePrecondition::default())
            .await
            .unwrap();

        // The default method is the system path (lifecycle): no requester.
        store.delete_object("b", "key1").await.unwrap();
        let stored = store.get_latest_object("b", "key1").await.unwrap().unwrap();
        assert!(stored.is_delete_marker);
        assert_eq!(stored.owner, "root");
    }

    #[tokio::test]
    async fn delete_object_version_if_skips_precondition_on_delete_marker() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;

        let r = make_record("b", "key1");
        store.put_object_if(&r, &WritePrecondition::default()).await.unwrap();
        // Creates a delete marker as the new latest version.
        store.delete_object("b", "key1").await.unwrap();

        let versions = store.list_object_versions("b", None, None, None, 100).await.unwrap();
        let marker = versions.iter().find(|v| v.is_delete_marker).unwrap();
        let marker_vid = marker.version_id.clone().unwrap();

        // A precondition that would otherwise refuse (etag never matches an
        // empty-etag delete marker) is skipped entirely for a delete-marker target.
        let pre = DeletePrecondition {
            if_match: Some("\"anything\"".to_string()),
            if_match_last_modified: None,
            if_match_size: None,
            if_match_blob_id: None,
        };
        let deleted = store
            .delete_object_version_if("b", "key1", &marker_vid, &pre)
            .await
            .unwrap();
        assert!(deleted.is_some());
    }

    #[tokio::test]
    async fn delete_object_version_if_cas_miss_row_survives() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        enable_versioning(&store, "b").await;

        let mut r = make_record("b", "key1");
        r.etag = "etag-1".to_string();
        store.put_object_if(&r, &WritePrecondition::default()).await.unwrap();
        let vid = store.get_object("b", "key1").await.unwrap().unwrap().version_id.unwrap();

        let pre = DeletePrecondition {
            if_match: Some("\"stale\"".to_string()),
            if_match_last_modified: None,
            if_match_size: None,
            if_match_blob_id: None,
        };
        let err = store
            .delete_object_version_if("b", "key1", &vid, &pre)
            .await
            .unwrap_err();
        expect_precondition_failed(&err);
        assert!(store.get_object_version("b", "key1", &vid).await.unwrap().is_some());
    }

    // -- tags written with the object (put_object_tagged_if, complete_multipart_object_tagged) --

    #[tokio::test]
    async fn put_object_tagged_if_stores_the_tags_of_the_new_version() {
        let store = versioned_store().await;
        let (_, vid) = store
            .put_object_tagged_if(&make_record("b", "k"), &WritePrecondition::default(), &tags(&[("env", "prod")]))
            .await
            .unwrap();

        let vid = vid.expect("a versioned bucket returns a version id");
        assert_eq!(store.get_object_tags("b", "k", &vid).await.unwrap(), tags(&[("env", "prod")]));
    }

    #[tokio::test]
    async fn put_object_tagged_if_replaces_the_tags_of_an_unversioned_overwrite() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        let pre = WritePrecondition::default();
        store.put_object_tagged_if(&make_record("b", "k"), &pre, &tags(&[("a", "1")])).await.unwrap();
        store.put_object_tagged_if(&make_record("b", "k"), &pre, &tags(&[("b", "2")])).await.unwrap();

        assert_eq!(store.get_object_tags("b", "k", "").await.unwrap(), tags(&[("b", "2")]));
    }

    #[tokio::test]
    async fn put_object_tagged_if_writes_the_row_and_the_tags_atomically() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        // A repeated tag key violates the object_tags primary key: the row
        // must not be committed without its tags.
        let err = store
            .put_object_tagged_if(&make_record("b", "k"), &WritePrecondition::default(), &tags(&[("a", "1"), ("a", "2")]))
            .await;

        assert!(err.is_err());
        assert!(store.get_object("b", "k").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn put_object_tagged_if_refused_precondition_writes_no_tags() {
        let store = test_store().await;
        store.create_bucket("b").await.unwrap();
        store.put_object(&make_record("b", "k")).await.unwrap();

        let err = store
            .put_object_tagged_if(&make_record("b", "k"), &if_none_match_star(), &tags(&[("a", "1")]))
            .await;

        assert!(err.is_err());
        assert!(store.get_object_tags("b", "k", "").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn complete_multipart_object_tagged_stores_the_tags() {
        let store = test_store().await;
        upload_with_parts(&store).await;

        store
            .complete_multipart_object_tagged("up-1", &make_record("b", "key1"), &WritePrecondition::default(), &tags(&[("env", "prod")]))
            .await
            .unwrap();

        assert_eq!(store.get_object_tags("b", "key1", "").await.unwrap(), tags(&[("env", "prod")]));
    }

    #[tokio::test]
    async fn complete_multipart_object_tagged_failure_keeps_the_upload() {
        let store = test_store().await;
        upload_with_parts(&store).await;

        let err = store
            .complete_multipart_object_tagged("up-1", &make_record("b", "key1"), &WritePrecondition::default(), &tags(&[("a", "1"), ("a", "2")]))
            .await;

        assert!(err.is_err());
        assert!(store.get_object("b", "key1").await.unwrap().is_none());
        assert!(store.get_multipart_upload("up-1").await.unwrap().is_some());
        assert_eq!(store.list_parts("up-1").await.unwrap().len(), 2);
    }
}

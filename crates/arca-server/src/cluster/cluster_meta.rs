//! Cluster metadata store decorator (Phase 29 — data-plane write path).
//!
//! Wraps the local `MetadataStore` and replicates object-table mutations to
//! peers, keeping the trait so handlers and `AppState` are unchanged. It is the
//! linearization point for the consistency policy.
//!
//! Replicated (object data plane):
//! - `put_object` — create/overwrite, including replicated rows for any
//!   versioning state (origin mints the canonical `version_id`).
//! - `delete_object` — hard delete (unversioned) → version delete; or a
//!   versioned delete marker → replicated as a row.
//! - `delete_object_version` — hard delete of a specific version.
//!
//! Consistency policy (decisions H1, H2 and H4):
//! - `available`: always writable; fan-out is best-effort, ACKs are ignored.
//! - `quorum`: a write is acknowledged to the client only when at least
//!   `write_quorum` nodes durably hold it AT ACK TIME — the local copy plus
//!   every peer whose [`ClusterObjectAck`] certified row-applied AND
//!   blob-present. Two layers enforce this:
//!   1. an *admission gate* ([`ClusterState::has_write_quorum`]) refuses early
//!      (cheap fail-fast) when membership already knows too few nodes are live;
//!   2. *ACK counting* after the parallel fan-out closes the failure-detection
//!      window the gate cannot see (peers believed alive that did not ACK).
//!
//!   When the count falls short the client receives `503 ServiceUnavailable`
//!   (+ `Retry-After`), but the local copy is NOT rolled back — like any quorum
//!   system without distributed transactions, an error response means "not
//!   acknowledged as replicated", not "undone". Anti-entropy then either
//!   propagates the local copy (it survives) or a newer client retry overwrites
//!   it (LWW). Divergence inside the failure-detection window is therefore
//!   bounded to writes the client KNOWS were not acknowledged.
//!
//! ACK-counting scope (decision H4): object data-plane mutations only —
//! `put_object`, the delete marker, version hard-deletes. Control-plane and tag
//! ops remain best-effort fan-out + anti-entropy reconcile (rare mutations).
//!
//! Control plane replicated via `/cluster/v1/op` (`ControlOp`): bucket create /
//! delete, `bucket_config` (versioning, encryption, ...), bucket tags, object
//! tags, and in-progress multipart state (upload + part rows) — so a peer that
//! receives an object row, or that is load-balanced a later part / Complete for
//! an upload begun elsewhere, can serve and finish it. Retention and legal-hold
//! replicate by re-sending the mutated object row: its `last_modified` does not
//! change (S3 semantics), so the apply guards order it by the row's
//! `lock_updated_at` — the dedicated lock-state LWW dimension (a lock change
//! also stamps a fresh `seq`, so the manifest redelivers it) — and a stale
//! lock-free copy can never clobber a newer lock state.
//!
//! The IDENTITY control plane (credentials, users, teams, grants, server_config)
//! has its own store decorators in `cluster_control.rs` and reuses the same
//! `/cluster/v1/op` channel.
//!
//! `apply_remote_*` delegate straight to the inner store and never re-fan-out
//! (they apply rows already received from a peer).

use std::sync::Arc;

use arca_core::cluster::{pair_key, quorum_satisfied, ClusterState, ControlOp};
use arca_core::error::ArcaError;
use arca_core::store::{
    CompletedUpload, ControlTombstoneStore, DeletePrecondition, MetadataStore, NoncurrentExpiry, VersionPosition,
    WritePrecondition, TOMBSTONE_BUCKET, TOMBSTONE_BUCKET_CHILDREN, TOMBSTONE_BUCKET_CONFIG, TOMBSTONE_BUCKET_TAGS, TOMBSTONE_MULTIPART,
};
use arca_core::types::{
    BlobId, BucketInfo, MultipartUploadRecord, ObjectRecord, ObjectTagSet, PartRecord, StorageStats,
};
use arca_core::{FailureClass, S3Error, S3ErrorCode};

use super::cluster_control::{clear_tombstone, record_tombstone};
use chrono::{DateTime, Utc};
use futures_util::future::join_all;

use crate::cluster::client::{ClusterClient, ClusterError};

/// Maps the cluster admission gate to the client-facing `503` (shared by the
/// metadata and control-plane decorators). `WriteGate::NoQuorum` is the
/// fail-fast half of the write quorum (decision H1; the ACK count is
/// authoritative); `WriteGate::SizeExceeded` is the fail-closed
/// cluster-size guard (decision H6) against an over-sized membership — two
/// distinct, actionable messages, built by [`ClusterState::check_write_gate`].
pub(crate) fn check_write_gate(cluster: &ClusterState) -> Result<(), ArcaError> {
    cluster.check_write_gate()
}

/// Metadata store decorator that replicates object-table mutations to peers
/// under the configured consistency policy.
pub struct ClusterMetadataStore {
    inner: Arc<dyn MetadataStore>,
    client: ClusterClient,
    cluster: Arc<ClusterState>,
    tombstones: Arc<dyn ControlTombstoneStore>,
}

impl ClusterMetadataStore {
    pub fn new(
        inner: Arc<dyn MetadataStore>,
        client: ClusterClient,
        cluster: Arc<ClusterState>,
        tombstones: Arc<dyn ControlTombstoneStore>,
    ) -> Self {
        Self {
            inner,
            client,
            cluster,
            tombstones,
        }
    }

    /// Endpoints of peers eligible for replication: alive AND authenticated
    /// (proved possession of the cluster secret — decision H12) AND
    /// config-aligned (decision H7). Fanning out to anything less would hand
    /// new writes to a rogue mDNS registrant or to a node that cannot store
    /// them correctly, and would let it count toward the quorum.
    fn live_peers(&self) -> Vec<String> {
        self.cluster
            .peers()
            .into_iter()
            .filter(|p| p.eligible())
            .map(|p| p.endpoint)
            .collect()
    }

    /// The consistency-policy admission gate. In `available` mode this is
    /// always `Ok`; in `quorum` mode it refuses with `503` when too few
    /// ELIGIBLE nodes are live, or — fail-closed, decision H6 — when MORE
    /// eligible nodes than `cluster_size` are live (split-brain enabler).
    /// Fail-fast only — the authoritative check is the post-fan-out ACK count
    /// ([`Self::enforce_ack_quorum`]), which sees what membership cannot.
    fn check_write_quorum(&self) -> Result<(), ArcaError> {
        check_write_gate(&self.cluster)
    }

    /// The durability quorum check (decision H1): `acks` counts
    /// the nodes durably holding the write (local + full peer ACKs). On a
    /// shortfall in quorum mode the client gets `503`; the local copy is NOT
    /// rolled back (anti-entropy propagates or LWW overwrites it — the error
    /// means "not acknowledged as replicated", not "undone").
    fn enforce_ack_quorum(&self, acks: usize) -> Result<(), ArcaError> {
        if quorum_satisfied(acks, self.cluster.write_quorum()) {
            Ok(())
        } else {
            Err(ArcaError::S3(S3Error::with_message(
                S3ErrorCode::ServiceUnavailable,
                format!(
                    "cluster write quorum not reached ({} of {} required copies acknowledged); \
                     the write is durable on this node and will reconcile, but it is not \
                     acknowledged as replicated — retry",
                    acks,
                    self.cluster.write_quorum().unwrap_or(1),
                ),
                "/",
            )
            // The gate was open, yet a peer did not acknowledge: either it
            // died since the last probe (transient) or it answers errors.
            .with_failure_class(FailureClass::Notable)))
        }
    }

    /// Replicates a fully-formed object row to every live peer IN PARALLEL
    /// and returns how many peers returned a FULL ack — row applied and
    /// referenced blob present (decision H2). Failures are logged and left to
    /// anti-entropy; the caller decides whether the count satisfies the quorum.
    async fn fan_out_object(&self, record: &ObjectRecord) -> usize {
        let sends = self.live_peers().into_iter().map(|endpoint| {
            let client = &self.client;
            async move {
                match client.send_object(&endpoint, record).await {
                    Ok(ack) => {
                        if !(ack.applied && ack.has_blob) {
                            tracing::warn!(
                                peer = %endpoint,
                                applied = ack.applied,
                                has_blob = ack.has_blob,
                                bucket = %record.bucket,
                                key = %record.key,
                                "cluster object fan-out: partial ack (will reconcile via anti-entropy)"
                            );
                        }
                        ack.applied && ack.has_blob
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            peer = %endpoint,
                            bucket = %record.bucket,
                            key = %record.key,
                            "cluster object fan-out failed (will reconcile via anti-entropy)"
                        );
                        false
                    }
                }
            }
        });
        join_all(sends).await.into_iter().filter(|ok| *ok).count()
    }

    /// Replicates a version hard-delete to every live peer IN PARALLEL
    /// and returns how many peers acknowledged it (no blob involved, so
    /// `applied` alone is a full ack — decision H2).
    async fn fan_out_version_delete(&self, bucket: &str, key: &str, version_id: &str) -> usize {
        let sends = self.live_peers().into_iter().map(|endpoint| {
            let client = &self.client;
            async move {
                match client
                    .send_version_delete(&endpoint, bucket, key, version_id)
                    .await
                {
                    Ok(ack) => ack.applied,
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            peer = %endpoint,
                            bucket = %bucket,
                            key = %key,
                            "cluster delete fan-out failed (will reconcile via anti-entropy)"
                        );
                        false
                    }
                }
            }
        });
        join_all(sends).await.into_iter().filter(|ok| *ok).count()
    }

    /// Re-sends the row whose lock columns (retention / legal-hold) just
    /// changed (also reused for the re-encryption row changes). The mutation
    /// leaves `last_modified` unchanged, so `apply_remote_object` resolves it
    /// with `ObjectRecord::resolve_replicated`: on a `last_modified` tie it
    /// adopts the lock columns only when `lock_updated_at` is STRICTLY newer,
    /// and the content columns (`blob_id`, encryption) only when
    /// `content_updated_at` is strictly newer. The local mutation bumped the
    /// relevant register, so peers adopt the new state without minting a new
    /// version. `version_id == None` targets the current version. Best-effort
    /// (outside the decision H4 ACK-counting scope) — the ack count is ignored.
    async fn replicate_lock_change(&self, bucket: &str, key: &str, version_id: Option<&str>) {
        let row = match version_id {
            Some(vid) => self.inner.get_object_version(bucket, key, vid).await,
            None => self.inner.get_latest_object(bucket, key).await,
        };
        if let Ok(Some(record)) = row {
            let _acks = self.fan_out_object(&record).await;
        }
    }

    /// Replicates the tags a write gave its new version (none when empty), as
    /// the `ObjectTags` op a tag change sends. The row already carries them:
    /// this is for the peers that predate that.
    async fn fan_out_tags(&self, record: &ObjectRecord, version_id: Option<&str>, tags: &[(String, String)]) {
        if tags.is_empty() {
            return;
        }
        self.fan_out_op(&ControlOp::ObjectTags {
            bucket: record.bucket.clone(),
            key: record.key.clone(),
            version_id: version_id.unwrap_or("").to_string(),
            tags: tags.to_vec(),
            updated_at: Some(record.last_modified),
        })
        .await;
    }

    /// Sends the tags that just changed, best effort: the change stamped a
    /// fresh `seq`, so a peer that misses it gets them from the manifest.
    async fn replicate_tag_change(&self, bucket: &str, key: &str, version_id: &str) {
        let set = match self.inner.get_object_tag_set(bucket, key, version_id).await {
            Ok(Some(set)) => set,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(error = %e, "tag change not sent to the peers, anti-entropy will");
                return;
            }
        };
        self.fan_out_op(&ControlOp::ObjectTags {
            bucket: bucket.to_string(),
            key: key.to_string(),
            version_id: version_id.to_string(),
            tags: set.tags,
            updated_at: set.updated_at,
        })
        .await;
    }

    /// Replicates a control-plane op to every live peer IN PARALLEL.
    /// Best-effort by design (decision H4): control-plane mutations are rare
    /// and reconciled by anti-entropy, so no ACK counting here.
    async fn fan_out_op(&self, op: &ControlOp) {
        let sends = self.live_peers().into_iter().map(|endpoint| {
            let client = &self.client;
            async move {
                if let Err(e) = client.send_op(&endpoint, op).await {
                    tracing::warn!(
                        error = %e,
                        peer = %endpoint,
                        "cluster control-plane fan-out failed (will reconcile via anti-entropy)"
                    );
                }
            }
        });
        join_all(sends).await;
    }
}

#[async_trait::async_trait]
impl MetadataStore for ClusterMetadataStore {
    // -- Bucket operations (replicated via ControlOp, best-effort) --

    async fn list_buckets(&self) -> Result<Vec<BucketInfo>, ArcaError> {
        self.inner.list_buckets().await
    }

    async fn create_bucket_owned(&self, name: &str, owner: &str) -> Result<(), ArcaError> {
        self.check_write_quorum()?;
        self.inner.create_bucket_owned(name, owner).await?;
        // Clear any stale deletion tombstone so the reconcile does not later
        // re-delete this freshly (re-)created bucket.
        if let Err(e) = self
            .tombstones
            .delete_control_tombstone(TOMBSTONE_BUCKET, name)
            .await
        {
            tracing::warn!(error = %e, bucket = %name, "failed to clear stale bucket tombstone on create");
        }
        // Replicate the full row (created_at/owner) verbatim so peers can serve
        // objects written to this bucket.
        if let Ok(Some(info)) = self.inner.head_bucket(name).await {
            self.fan_out_op(&ControlOp::BucketUpsert { info }).await;
        }
        Ok(())
    }

    async fn head_bucket(&self, name: &str) -> Result<Option<BucketInfo>, ArcaError> {
        self.inner.head_bucket(name).await
    }

    async fn delete_bucket(&self, name: &str) -> Result<bool, ArcaError> {
        self.check_write_quorum()?;
        let existed = self.inner.delete_bucket(name).await?;
        if existed {
            // Record a deletion tombstone so the delete converges via reconcile
            // and is not resurrected by a peer that still holds the bucket row.
            if let Err(e) = self
                .tombstones
                .record_control_tombstone(TOMBSTONE_BUCKET, name)
                .await
            {
                tracing::warn!(error = %e, bucket = %name, "failed to record bucket tombstone (delete may be resurrected by reconcile)");
            }
            // Outlives a recreate: a peer that missed the delete must not push
            // the deleted bucket's configuration into the new one.
            record_tombstone(&self.tombstones, TOMBSTONE_BUCKET_CHILDREN, name).await;
            self.fan_out_op(&ControlOp::BucketDelete {
                name: name.to_string(),
            })
            .await;
        }
        Ok(existed)
    }

    async fn bucket_is_empty(&self, name: &str) -> Result<bool, ArcaError> {
        if !self.inner.bucket_is_empty(name).await? {
            return Ok(false);
        }
        // A peer may hold an object whose fan-out this node missed (decision
        // H14). A peer that is down is not asked: it would block every delete.
        let answers = join_all(self.cluster.peers().into_iter().filter(|p| p.eligible()).map(
            |peer| async move {
                (self.client.bucket_is_empty(&peer.endpoint, name).await, peer.endpoint)
            },
        ))
        .await;
        let mut unanswered = None;
        for (answer, endpoint) in answers {
            match answer {
                Ok(true) => {}
                Ok(false) => return Ok(false),
                Err(e) if e.is_unknown_route() => {
                    tracing::warn!(peer = %endpoint, bucket = %name, "peer cannot report whether it holds objects of the bucket (older version); not taken into account");
                }
                Err(e) => {
                    tracing::warn!(error = %e, peer = %endpoint, bucket = %name, "could not ask the peer whether the bucket is empty");
                    unanswered = Some(endpoint);
                }
            }
        }
        match unanswered {
            None => Ok(true),
            Some(endpoint) => Err(ArcaError::S3(
                S3Error::with_message(
                    S3ErrorCode::ServiceUnavailable,
                    format!("could not check that the bucket is empty on cluster node {endpoint}; retry"),
                    format!("/{name}"),
                )
                .with_failure_class(FailureClass::Notable),
            )),
        }
    }

    async fn get_stats(&self) -> Result<StorageStats, ArcaError> {
        self.inner.get_stats().await
    }

    // -- Object operations (replicated) --

    // TECHDEBT(TD-025): the CAS precondition below is authoritative only
    // against THIS node's local state. Two nodes can each locally admit a
    // conflicting conditional write (e.g. both see no current object and both
    // accept `If-None-Match: *`) and both return 200 — cluster mode has no
    // per-key authoritative node to arbitrate across peers (TD-025: CAS is
    // exact per node by design; owner-node forwarding is the tracked fix).
    // Anti-entropy converges the row by last-writer-wins afterward, same
    // as any unconditional write. Mitigate by pinning conditional-write
    // traffic for a given key to one node (sticky routing / a session-aware
    // load balancer) when strict cross-node CAS matters. See TECH_DEBT.md.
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
        self.check_write_quorum()?;
        let (old, version_id) = self.inner.put_object_tagged_if(record, pre, tags).await?;

        // Replicate the row exactly as stored: the input fields plus the
        // canonical version_id the inner store assigned. is_delete_marker is
        // forced false to mirror put_object; is_latest=true (the peer's
        // apply_remote_object recompute finalizes it deterministically).
        let mut replicated = record.clone();
        replicated.version_id = version_id.clone();
        replicated.is_latest = true;
        replicated.is_delete_marker = false;
        replicated.tags = Some(ObjectTagSet::of_new_version(record.last_modified, tags));
        let acks = self.fan_out_object(&replicated).await;
        self.fan_out_tags(record, version_id.as_deref(), tags).await;

        // True quorum (decision H1): local copy + full peer ACKs must reach the
        // threshold, else 503. On failure the local row (and any blob it
        // overwrote, now orphaned) stays — the anti-entropy GC reclaims
        // orphaned blobs and the manifest propagates the row.
        self.enforce_ack_quorum(1 + acks)?;

        Ok((old, version_id))
    }

    async fn get_object(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Option<ObjectRecord>, ArcaError> {
        self.inner.get_object(bucket, key).await
    }

    async fn get_object_with_tag_count(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Option<(ObjectRecord, usize)>, ArcaError> {
        // Forwarded so the backend counts the tags in the object query.
        self.inner.get_object_with_tag_count(bucket, key).await
    }

    async fn get_object_version_with_tag_count(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<Option<(ObjectRecord, usize)>, ArcaError> {
        self.inner
            .get_object_version_with_tag_count(bucket, key, version_id)
            .await
    }

    async fn get_latest_object(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Option<ObjectRecord>, ArcaError> {
        self.inner.get_latest_object(bucket, key).await
    }

    async fn delete_object_if(
        &self,
        bucket: &str,
        key: &str,
        pre: &DeletePrecondition,
        marker_owner: &str,
    ) -> Result<Option<ObjectRecord>, ArcaError> {
        self.check_write_quorum()?;
        let old = self.inner.delete_object_if(bucket, key, pre, marker_owner).await?;
        if old.is_some() {
            // A versioned bucket creates a delete marker (a new latest row);
            // an unversioned bucket hard-deletes. Replicate whichever happened
            // and hold it to the same durability quorum as a put (decisions H1 and H4).
            let acks = match self.inner.get_latest_object(bucket, key).await {
                Ok(Some(marker)) if marker.is_delete_marker => {
                    self.fan_out_object(&marker).await
                }
                _ => {
                    let version_id = old
                        .as_ref()
                        .and_then(|o| o.version_id.clone())
                        .unwrap_or_else(|| "null".to_string());
                    self.fan_out_version_delete(bucket, key, &version_id).await
                }
            };
            self.enforce_ack_quorum(1 + acks)?;
        }
        Ok(old)
    }

    async fn list_objects(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        start_after: Option<&str>,
        max_keys: u32,
    ) -> Result<Vec<ObjectRecord>, ArcaError> {
        self.inner
            .list_objects(bucket, prefix, start_after, max_keys)
            .await
    }

    // -- Versioned object operations --

    async fn get_object_parts(
        &self,
        bucket: &str,
        key: &str,
        version_id: Option<&str>,
    ) -> Result<Option<Vec<arca_core::types::ObjectPart>>, ArcaError> {
        // Read on demand and never cached: it can be 10,000 entries.
        self.inner.get_object_parts(bucket, key, version_id).await
    }

    async fn get_object_version(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<Option<ObjectRecord>, ArcaError> {
        self.inner.get_object_version(bucket, key, version_id).await
    }

    async fn delete_object_version_if(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        pre: &DeletePrecondition,
    ) -> Result<Option<ObjectRecord>, ArcaError> {
        self.check_write_quorum()?;
        let deleted = self
            .inner
            .delete_object_version_if(bucket, key, version_id, pre)
            .await?;
        if deleted.is_some() {
            let acks = self.fan_out_version_delete(bucket, key, version_id).await;
            self.enforce_ack_quorum(1 + acks)?;
        }
        Ok(deleted)
    }

    async fn list_object_versions_from(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        key_marker: Option<&str>,
        after: Option<&VersionPosition>,
        max_keys: u32,
    ) -> Result<Vec<ObjectRecord>, ArcaError> {
        self.inner
            .list_object_versions_from(bucket, prefix, key_marker, after, max_keys)
            .await
    }

    // -- Multipart upload operations (in-progress state replicated) --

    async fn create_multipart_upload(
        &self,
        record: &MultipartUploadRecord,
    ) -> Result<(), ArcaError> {
        self.check_write_quorum()?;
        self.inner.create_multipart_upload(record).await?;
        // upload_id is a fresh UUID, so a stale tombstone for it cannot exist
        // in practice — cleared anyway for symmetry with the other families.
        clear_tombstone(&self.tombstones, TOMBSTONE_MULTIPART, &record.upload_id).await;
        self.fan_out_op(&ControlOp::MultipartCreate {
            record: record.clone(),
        })
        .await;
        Ok(())
    }

    async fn get_multipart_upload(
        &self,
        upload_id: &str,
    ) -> Result<Option<MultipartUploadRecord>, ArcaError> {
        self.inner.get_multipart_upload(upload_id).await
    }

    async fn put_part(&self, part: &PartRecord) -> Result<Option<PartRecord>, ArcaError> {
        self.check_write_quorum()?;
        let old = self.inner.put_part(part).await?;
        // The part blob itself already fanned out on its write_sidecar; this
        // replicates the part row so a peer can List/Complete the upload.
        self.fan_out_op(&ControlOp::PartUpsert { part: part.clone() })
            .await;
        Ok(old)
    }

    async fn list_parts(&self, upload_id: &str) -> Result<Vec<PartRecord>, ArcaError> {
        self.inner.list_parts(upload_id).await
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
        self.check_write_quorum()?;
        let done = self
            .inner
            .complete_multipart_object_tagged(upload_id, record, pre, tags)
            .await?;

        // Replicate what the one local transaction did, as the two messages
        // peers already understand: the object row exactly as stored (see
        // put_object_if), then the closing of the upload (see
        // delete_multipart_upload). Only the local commit is atomic: an abort
        // landing on ANOTHER node at the same moment is arbitrated by
        // anti-entropy, not here (TD-025 is the same limit for conditional
        // writes).
        let mut replicated = record.clone();
        replicated.version_id = done.version_id.clone();
        replicated.is_latest = true;
        replicated.is_delete_marker = false;
        replicated.tags = Some(ObjectTagSet::of_new_version(record.last_modified, tags));
        let acks = self.fan_out_object(&replicated).await;
        self.fan_out_tags(record, done.version_id.as_deref(), tags).await;
        record_tombstone(&self.tombstones, TOMBSTONE_MULTIPART, upload_id).await;
        self.fan_out_op(&ControlOp::MultipartDelete {
            upload_id: upload_id.to_string(),
        })
        .await;

        // True quorum (decision H1), as for any object write.
        self.enforce_ack_quorum(1 + acks)?;
        Ok(done)
    }

    async fn delete_multipart_upload(
        &self,
        upload_id: &str,
    ) -> Result<Vec<PartRecord>, ArcaError> {
        self.check_write_quorum()?;
        let parts = self.inner.delete_multipart_upload(upload_id).await?;
        // Both Complete and Abort end here: tombstone the upload so a peer
        // that was down cannot resurrect a closed upload via the snapshot
        // reconcile.
        record_tombstone(&self.tombstones, TOMBSTONE_MULTIPART, upload_id).await;
        self.fan_out_op(&ControlOp::MultipartDelete {
            upload_id: upload_id.to_string(),
        })
        .await;
        Ok(parts)
    }

    // -- Object Lock operations (replicated by re-sending the mutated row) --

    async fn set_object_retention(
        &self,
        bucket: &str,
        key: &str,
        version_id: Option<&str>,
        retention_mode: Option<&str>,
        retain_until_date: Option<&str>,
    ) -> Result<bool, ArcaError> {
        self.check_write_quorum()?;
        let changed = self
            .inner
            .set_object_retention(bucket, key, version_id, retention_mode, retain_until_date)
            .await?;
        if changed {
            self.replicate_lock_change(bucket, key, version_id).await;
        }
        Ok(changed)
    }

    async fn set_object_legal_hold(
        &self,
        bucket: &str,
        key: &str,
        version_id: Option<&str>,
        status: Option<&str>,
    ) -> Result<bool, ArcaError> {
        self.check_write_quorum()?;
        let changed = self
            .inner
            .set_object_legal_hold(bucket, key, version_id, status)
            .await?;
        if changed {
            self.replicate_lock_change(bucket, key, version_id).await;
        }
        Ok(changed)
    }

    // -- Re-encryption (Phase 30 maintenance jobs) --

    async fn update_object_encryption(
        &self,
        bucket: &str,
        key: &str,
        version_id: Option<&str>,
        algorithm: Option<&str>,
        key_id: Option<&str>,
    ) -> Result<bool, ArcaError> {
        self.check_write_quorum()?;
        let changed = self
            .inner
            .update_object_encryption(bucket, key, version_id, algorithm, key_id)
            .await?;
        // The in-place variant keeps `blob_id` and `last_modified` unchanged
        // but bumps `content_updated_at`, so peers adopt the new encryption
        // columns through the content register of the LWW merge. NOTE:
        // the rewritten bytes are NOT shipped here — in a cluster the worker
        // uses the copy-on-write path (`update_object_encryption_cas`) so peers
        // pull the new blob; the in-place path is for single-node deployments.
        if changed {
            self.replicate_lock_change(bucket, key, version_id).await;
        }
        Ok(changed)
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
        self.check_write_quorum()?;
        let swapped = self
            .inner
            .update_object_encryption_cas(
                bucket, key, version_id, old_blob_id, new_blob_id, algorithm, key_id,
            )
            .await?;
        // CAS succeeded: the row now points at the new (encrypted) blob_id. Re-send
        // it so peers learn the new id; anti-entropy / read-repair then pulls the
        // new blob bytes + sidecar. (Peers adopt the changed blob_id via the
        // bumped `content_updated_at` register; this Phase 30 M2 convergence is
        // pinned by the `apply_remote_reencrypted_row_*` storage unit tests.)
        if swapped {
            self.replicate_lock_change(bucket, key, version_id).await;
        }
        Ok(swapped)
    }

    // -- Bucket config operations (replicated via ControlOp, best-effort) --

    async fn get_bucket_config(
        &self,
        bucket: &str,
        config_key: &str,
    ) -> Result<Option<String>, ArcaError> {
        self.inner.get_bucket_config(bucket, config_key).await
    }

    async fn set_bucket_config(
        &self,
        bucket: &str,
        config_key: &str,
        config_value: &str,
    ) -> Result<(), ArcaError> {
        self.check_write_quorum()?;
        self.inner
            .set_bucket_config(bucket, config_key, config_value)
            .await?;
        // A set revives the key: drop any stale delete tombstone.
        clear_tombstone(
            &self.tombstones,
            TOMBSTONE_BUCKET_CONFIG,
            &pair_key(bucket, config_key),
        )
        .await;
        self.fan_out_op(&ControlOp::BucketConfigSet {
            bucket: bucket.to_string(),
            key: config_key.to_string(),
            value: config_value.to_string(),
        })
        .await;
        Ok(())
    }

    async fn delete_bucket_config(
        &self,
        bucket: &str,
        config_key: &str,
    ) -> Result<bool, ArcaError> {
        self.check_write_quorum()?;
        let existed = self.inner.delete_bucket_config(bucket, config_key).await?;
        if existed {
            // Tombstone so the delete converges via the snapshot reconcile.
            record_tombstone(
                &self.tombstones,
                TOMBSTONE_BUCKET_CONFIG,
                &pair_key(bucket, config_key),
            )
            .await;
            self.fan_out_op(&ControlOp::BucketConfigDelete {
                bucket: bucket.to_string(),
                key: config_key.to_string(),
            })
            .await;
        }
        Ok(existed)
    }

    // -- Tag operations (replicated via ControlOp, best-effort) --

    async fn get_bucket_tags(&self, bucket: &str) -> Result<Vec<(String, String)>, ArcaError> {
        self.inner.get_bucket_tags(bucket).await
    }

    async fn put_bucket_tags(
        &self,
        bucket: &str,
        tags: &[(String, String)],
    ) -> Result<(), ArcaError> {
        self.check_write_quorum()?;
        self.inner.put_bucket_tags(bucket, tags).await?;
        // The whole tag set is one LWW entity in the snapshot reconcile:
        // a non-empty replace revives it (drop any stale tombstone); an empty
        // replace IS a clear (record one — an empty set never travels in the
        // snapshot).
        if tags.is_empty() {
            record_tombstone(&self.tombstones, TOMBSTONE_BUCKET_TAGS, bucket).await;
        } else {
            clear_tombstone(&self.tombstones, TOMBSTONE_BUCKET_TAGS, bucket).await;
        }
        self.fan_out_op(&ControlOp::BucketTags {
            bucket: bucket.to_string(),
            tags: tags.to_vec(),
        })
        .await;
        Ok(())
    }

    async fn delete_bucket_tags(&self, bucket: &str) -> Result<bool, ArcaError> {
        self.check_write_quorum()?;
        let existed = self.inner.delete_bucket_tags(bucket).await?;
        if existed {
            // Tombstone so the clear converges via the snapshot reconcile.
            record_tombstone(&self.tombstones, TOMBSTONE_BUCKET_TAGS, bucket).await;
            // Replicate as a tags-replace with an empty set, clearing peers' tags.
            self.fan_out_op(&ControlOp::BucketTags {
                bucket: bucket.to_string(),
                tags: Vec::new(),
            })
            .await;
        }
        Ok(existed)
    }

    async fn get_object_tags(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<Vec<(String, String)>, ArcaError> {
        self.inner.get_object_tags(bucket, key, version_id).await
    }

    async fn put_object_tags(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        tags: &[(String, String)],
    ) -> Result<(), ArcaError> {
        self.check_write_quorum()?;
        self.inner
            .put_object_tags(bucket, key, version_id, tags)
            .await?;
        self.replicate_tag_change(bucket, key, version_id).await;
        Ok(())
    }

    async fn get_object_tag_set(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<Option<ObjectTagSet>, ArcaError> {
        self.inner.get_object_tag_set(bucket, key, version_id).await
    }

    async fn apply_remote_object_tags(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        tags: &[(String, String)],
        updated_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), ArcaError> {
        self.inner
            .apply_remote_object_tags(bucket, key, version_id, tags, updated_at)
            .await
    }

    async fn delete_object_tags(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<bool, ArcaError> {
        self.check_write_quorum()?;
        let existed = self.inner.delete_object_tags(bucket, key, version_id).await?;
        if existed {
            self.replicate_tag_change(bucket, key, version_id).await;
        }
        Ok(existed)
    }

    // -- Lifecycle query operations (read-only; delegate) --

    async fn list_expired_objects(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        tags: &[(String, String)],
        cutoff: DateTime<Utc>,
        start_after: Option<&str>,
        max_keys: u32,
    ) -> Result<Vec<ObjectRecord>, ArcaError> {
        self.inner
            .list_expired_objects(bucket, prefix, tags, cutoff, start_after, max_keys)
            .await
    }

    async fn list_noncurrent_expired_versions(
        &self,
        bucket: &str,
        rule: &NoncurrentExpiry<'_>,
        after: Option<(&str, &VersionPosition)>,
        max_keys: u32,
    ) -> Result<Vec<ObjectRecord>, ArcaError> {
        self.inner
            .list_noncurrent_expired_versions(bucket, rule, after, max_keys)
            .await
    }

    async fn list_stale_multipart_uploads(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        cutoff: DateTime<Utc>,
        after: Option<(&str, &str)>,
        max_uploads: u32,
    ) -> Result<Vec<MultipartUploadRecord>, ArcaError> {
        self.inner
            .list_stale_multipart_uploads(bucket, prefix, cutoff, after, max_uploads)
            .await
    }

    async fn list_multipart_uploads(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        key_marker: Option<&str>,
        upload_id_marker: Option<&str>,
        max_uploads: u32,
    ) -> Result<Vec<MultipartUploadRecord>, ArcaError> {
        self.inner
            .list_multipart_uploads(bucket, prefix, key_marker, upload_id_marker, max_uploads)
            .await
    }

    // -- Cluster replication: apply received rows locally, never re-fan-out --

    async fn apply_remote_object(&self, record: &ObjectRecord) -> Result<(), ArcaError> {
        self.inner.apply_remote_object(record).await
    }

    async fn apply_remote_version_delete(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<(), ArcaError> {
        self.inner
            .apply_remote_version_delete(bucket, key, version_id)
            .await
    }

    async fn apply_remote_bucket(&self, info: &BucketInfo) -> Result<(), ArcaError> {
        self.inner.apply_remote_bucket(info).await
    }

    async fn apply_bucket_config_at(
        &self,
        bucket: &str,
        config_key: &str,
        config_value: &str,
        updated_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), ArcaError> {
        // Reconcile-applied state: no fan-out, no tombstone bookkeeping.
        self.inner
            .apply_bucket_config_at(bucket, config_key, config_value, updated_at)
            .await
    }

    async fn apply_bucket_tags_at(
        &self,
        bucket: &str,
        tags: &[(String, String)],
        updated_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), ArcaError> {
        // Reconcile-applied state: no fan-out, no tombstone bookkeeping.
        self.inner.apply_bucket_tags_at(bucket, tags, updated_at).await
    }

    async fn apply_remote_multipart_upload(
        &self,
        record: &MultipartUploadRecord,
    ) -> Result<(), ArcaError> {
        self.inner.apply_remote_multipart_upload(record).await
    }

    async fn list_rows_changed_since(
        &self,
        since: u64,
        limit: u32,
    ) -> Result<Vec<(u64, ObjectRecord)>, ArcaError> {
        // Read-only; the manifest endpoint serves it. No gate, no fan-out.
        self.inner.list_rows_changed_since(since, limit).await
    }

    async fn purge_tombstones(
        &self,
        before: DateTime<Utc>,
    ) -> Result<u64, ArcaError> {
        // Local maintenance GC; no gate, no fan-out (each node GCs its own).
        self.inner.purge_tombstones(before).await
    }

    async fn current_object_seq(&self) -> Result<u64, ArcaError> {
        // Read-only; the ping endpoint reports it. No gate, no fan-out.
        self.inner.current_object_seq().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arca_core::cluster::{ClusterState, PeerNode};
    use arca_core::types::BlobId;
    use std::time::Duration;

    fn sample_record() -> ObjectRecord {
        ObjectRecord {
            bucket: "b".to_string(),
            key: "k".to_string(),
            blob_id: BlobId("blob-1".to_string()),
            size: 4,
            etag: "e".to_string(),
            content_type: None,
            last_modified: Utc::now(),
            metadata: Default::default(),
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

    /// A real SQLite store as the inner backend (no mock), kept alive by the
    /// returned TempDir.
    async fn temp_store() -> (Arc<dyn MetadataStore>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("meta.db");
        let store = arca_storage::SqliteStore::open(&db).await.unwrap();
        (Arc::new(store), dir)
    }

    fn client() -> ClusterClient {
        ClusterClient::new("self-node", "secret", Duration::from_secs(1), None).unwrap()
    }

    /// A standalone in-memory tombstone store for decorator construction in
    /// tests (these gate tests do not assert tombstone recording).
    async fn tombstones() -> Arc<dyn ControlTombstoneStore> {
        Arc::new(arca_storage::SqliteStore::open_in_memory().await.unwrap())
    }

    fn live_peer() -> PeerNode {
        peer_at("http://127.0.0.1:1") // unreachable on purpose
    }

    fn peer_at(endpoint: &str) -> PeerNode {
        PeerNode {
            node_id: "peer-2".to_string(),
            endpoint: endpoint.to_string(),
            alive: true,
            last_seen: None,
            // These tests model an ELIGIBLE peer (membership authenticated it);
            // what they exercise is the fan-out/ACK behavior toward it.
            authenticated: true,
            config_ok: true,
            disk_total: None,
            disk_available: None,
            max_seq: None,
        }
    }

    /// Spawns a minimal HTTP/1.1 peer answering every request `200 OK` with the
    /// given JSON body — enough for the reqwest-based fan-out to parse an ack.
    /// The listener dies with the returned handle.
    async fn spawn_fake_peer(body: &'static str) -> (String, tokio::task::JoinHandle<()>) {
        spawn_fake_peer_answering("200 OK", body).await
    }

    /// [`spawn_fake_peer`] with another status line.
    async fn spawn_fake_peer_answering(
        status: &'static str,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    // Read the full request (headers + content-length body).
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let (mut content_len, mut header_end) = (0usize, 0usize);
                    loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if header_end == 0 {
                            if let Some(pos) =
                                buf.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                header_end = pos + 4;
                                let headers =
                                    String::from_utf8_lossy(&buf[..header_end]).to_lowercase();
                                content_len = headers
                                    .lines()
                                    .find_map(|l| l.strip_prefix("content-length:"))
                                    .and_then(|v| v.trim().parse().ok())
                                    .unwrap_or(0);
                            }
                        }
                        if header_end > 0 && buf.len() >= header_end + content_len {
                            break;
                        }
                    }
                    let resp = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn quorum_mode_refuses_write_without_majority() {
        let (inner, _dir) = temp_store().await;
        // cluster_size=3 -> write_quorum=2; alone (no live peers) -> 1 < 2 -> read-only.
        let cluster = Arc::new(ClusterState::new("self-node", Some(2), Some(3)));
        let store = ClusterMetadataStore::new(inner, client(), cluster, tombstones().await);
        let err = store.put_object(&sample_record()).await.unwrap_err();
        match err {
            ArcaError::S3(e) => assert_eq!(e.code, S3ErrorCode::ServiceUnavailable),
            other => panic!("expected ServiceUnavailable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn available_mode_writes_alone() {
        let (inner, _dir) = temp_store().await;
        inner.create_bucket("b").await.unwrap();
        // available mode (write_quorum=None) -> always writable, even solo.
        let cluster = Arc::new(ClusterState::new("self-node", None, None));
        let store = ClusterMetadataStore::new(inner, client(), cluster, tombstones().await);
        store.put_object(&sample_record()).await.unwrap();
        assert!(store.get_object("b", "k").await.unwrap().is_some());
    }

    /// The admission gate alone is NOT a quorum. A peer that
    /// membership still believes alive but that does not ACK the fan-out must
    /// fail the write — otherwise an acknowledged PUT exists on one machine
    /// only (a ghost write). This pins the true-quorum semantics (decisions H1 and H2).
    #[tokio::test]
    async fn quorum_mode_refuses_write_when_acks_below_quorum() {
        let (inner, _dir) = temp_store().await;
        inner.create_bucket("b").await.unwrap();
        let cluster = Arc::new(ClusterState::new("self-node", Some(2), Some(3)));
        cluster.set_peers(vec![live_peer()]); // gate sees 2 "alive" -> passes
        let store = ClusterMetadataStore::new(inner, client(), cluster, tombstones().await);
        // The unreachable peer never ACKs: 1 (local) < 2 -> 503.
        let err = store.put_object(&sample_record()).await.unwrap_err();
        match err {
            ArcaError::S3(e) => assert_eq!(e.code, S3ErrorCode::ServiceUnavailable),
            other => panic!("expected ServiceUnavailable, got {other:?}"),
        }
        // No rollback (decision H1): the local copy stays for anti-entropy to propagate.
        assert!(store.get_object("b", "k").await.unwrap().is_some());
    }

    /// The happy path of the true quorum: a peer that fully ACKs (row applied +
    /// blob present) makes 1 + 1 = 2 >= 2 and the write succeeds.
    #[tokio::test]
    async fn quorum_mode_writes_when_peer_acks() {
        let (inner, _dir) = temp_store().await;
        inner.create_bucket("b").await.unwrap();
        let (endpoint, _peer) =
            spawn_fake_peer(r#"{"applied":true,"has_blob":true}"#).await;
        let cluster = Arc::new(ClusterState::new("self-node", Some(2), Some(3)));
        cluster.set_peers(vec![peer_at(&endpoint)]);
        let store = ClusterMetadataStore::new(inner, client(), cluster, tombstones().await);
        store.put_object(&sample_record()).await.unwrap();
        assert!(store.get_object("b", "k").await.unwrap().is_some());
    }

    /// A peer that applied the row but is missing the blob is NOT a durable
    /// copy: its ack must not count toward the quorum (decision H2).
    #[tokio::test]
    async fn quorum_mode_partial_ack_does_not_count() {
        let (inner, _dir) = temp_store().await;
        inner.create_bucket("b").await.unwrap();
        let (endpoint, _peer) =
            spawn_fake_peer(r#"{"applied":true,"has_blob":false}"#).await;
        let cluster = Arc::new(ClusterState::new("self-node", Some(2), Some(3)));
        cluster.set_peers(vec![peer_at(&endpoint)]);
        let store = ClusterMetadataStore::new(inner, client(), cluster, tombstones().await);
        let err = store.put_object(&sample_record()).await.unwrap_err();
        match err {
            ArcaError::S3(e) => assert_eq!(e.code, S3ErrorCode::ServiceUnavailable),
            other => panic!("expected ServiceUnavailable, got {other:?}"),
        }
    }

    /// A legacy peer (pre-ACK wire format) answers 200 with an empty body; the
    /// rolling-upgrade contract (decision H10) counts it as a full ack.
    #[tokio::test]
    async fn quorum_mode_legacy_empty_ack_counts() {
        let (inner, _dir) = temp_store().await;
        inner.create_bucket("b").await.unwrap();
        let (endpoint, _peer) = spawn_fake_peer("").await;
        let cluster = Arc::new(ClusterState::new("self-node", Some(2), Some(3)));
        cluster.set_peers(vec![peer_at(&endpoint)]);
        let store = ClusterMetadataStore::new(inner, client(), cluster, tombstones().await);
        store.put_object(&sample_record()).await.unwrap();
    }

    /// Deletes are held to the same quorum as puts (decision H4): an unreachable peer
    /// fails the delete with 503, and the local delete is NOT rolled back.
    #[tokio::test]
    async fn quorum_mode_refuses_delete_when_acks_below_quorum() {
        let (inner, _dir) = temp_store().await;
        inner.create_bucket("b").await.unwrap();
        let cluster = Arc::new(ClusterState::new("self-node", Some(2), Some(3)));
        cluster.set_peers(vec![live_peer()]);
        let store = ClusterMetadataStore::new(
            inner.clone(),
            client(),
            cluster.clone(),
            tombstones().await,
        );
        // Seed the object with the peer "ACKing" is impossible here (peer is
        // unreachable), so write it via the inner store directly.
        inner.put_object(&sample_record()).await.unwrap();
        let err = store.delete_object("b", "k").await.unwrap_err();
        match err {
            ArcaError::S3(e) => assert_eq!(e.code, S3ErrorCode::ServiceUnavailable),
            other => panic!("expected ServiceUnavailable, got {other:?}"),
        }
        // No rollback: locally the object is gone; the deletion will reconcile.
        assert!(store.get_object("b", "k").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn quorum_mode_refuses_create_bucket_without_majority() {
        let (inner, _dir) = temp_store().await;
        // cluster_size=3 -> quorum=2; alone -> control-plane writes are refused too.
        let cluster = Arc::new(ClusterState::new("self-node", Some(2), Some(3)));
        let store = ClusterMetadataStore::new(inner, client(), cluster, tombstones().await);
        let err = store.create_bucket("b").await.unwrap_err();
        match err {
            ArcaError::S3(e) => assert_eq!(e.code, S3ErrorCode::ServiceUnavailable),
            other => panic!("expected ServiceUnavailable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn available_mode_create_bucket_alone() {
        let (inner, _dir) = temp_store().await;
        let cluster = Arc::new(ClusterState::new("self-node", None, None));
        let store = ClusterMetadataStore::new(inner, client(), cluster, tombstones().await);
        // available mode: bucket creation succeeds solo; no peers -> no fan-out.
        store.create_bucket("b").await.unwrap();
        assert!(store.head_bucket("b").await.unwrap().is_some());
    }

    fn sample_upload() -> MultipartUploadRecord {
        MultipartUploadRecord {
            upload_id: "u1".to_string(),
            bucket: "b".to_string(),
            key: "k".to_string(),
            content_type: None,
            initiated_at: Utc::now(),
            metadata: Default::default(),
            checksum_algorithm: None,
            checksum_type: None,
            initiator: "root".to_string(),
        }
    }

    fn tag(k: &str, v: &str) -> (String, String) {
        (k.to_string(), v.to_string())
    }

    #[tokio::test]
    async fn tagged_put_reaches_the_backend_s_single_transaction() {
        let (inner, _dir) = temp_store().await;
        inner.create_bucket("b").await.unwrap();
        let cluster = Arc::new(ClusterState::new("self-node", None, None));
        let store = ClusterMetadataStore::new(inner, client(), cluster, tombstones().await);

        // A repeated tag key fails the tag insert: nothing may be committed.
        let refused = store
            .put_object_tagged_if(&sample_record(), &WritePrecondition::default(), &[tag("a", "1"), tag("a", "2")])
            .await;
        assert!(refused.is_err());
        assert!(store.get_object("b", "k").await.unwrap().is_none());

        store
            .put_object_tagged_if(&sample_record(), &WritePrecondition::default(), &[tag("env", "prod")])
            .await
            .unwrap();
        assert_eq!(store.get_object_tags("b", "k", "").await.unwrap(), vec![tag("env", "prod")]);
    }

    #[tokio::test]
    async fn tagged_complete_reaches_the_backend_s_single_transaction() {
        let (inner, _dir) = temp_store().await;
        inner.create_bucket("b").await.unwrap();
        let cluster = Arc::new(ClusterState::new("self-node", None, None));
        let store = ClusterMetadataStore::new(inner, client(), cluster, tombstones().await);
        store.create_multipart_upload(&sample_upload()).await.unwrap();

        let refused = store
            .complete_multipart_object_tagged("u1", &sample_record(), &WritePrecondition::default(), &[tag("a", "1"), tag("a", "2")])
            .await;
        assert!(refused.is_err());
        assert!(store.get_multipart_upload("u1").await.unwrap().is_some(), "nothing committed");

        store
            .complete_multipart_object_tagged("u1", &sample_record(), &WritePrecondition::default(), &[tag("env", "prod")])
            .await
            .unwrap();
        assert_eq!(store.get_object_tags("b", "k", "").await.unwrap(), vec![tag("env", "prod")]);
    }

    #[tokio::test]
    async fn available_mode_multipart_and_tags_alone() {
        let (inner, _dir) = temp_store().await;
        inner.create_bucket("b").await.unwrap();
        let cluster = Arc::new(ClusterState::new("self-node", None, None));
        let store = ClusterMetadataStore::new(inner, client(), cluster, tombstones().await);

        // Multipart in-progress state: create -> put_part -> delete, all solo.
        store.create_multipart_upload(&sample_upload()).await.unwrap();
        assert!(store.get_multipart_upload("u1").await.unwrap().is_some());
        let part = PartRecord {
            upload_id: "u1".to_string(),
            part_number: 1,
            blob_id: BlobId("part-blob".to_string()),
            size: 4,
            etag: "e".to_string(),
            checksum_value: None,
            last_modified: None,
        };
        store.put_part(&part).await.unwrap();
        assert_eq!(store.list_parts("u1").await.unwrap().len(), 1);
        store.delete_multipart_upload("u1").await.unwrap();
        assert!(store.get_multipart_upload("u1").await.unwrap().is_none());

        // Object tags: put then delete, solo.
        store.put_object(&sample_record()).await.unwrap();
        store
            .put_object_tags("b", "k", "", &[("env".to_string(), "prod".to_string())])
            .await
            .unwrap();
        assert_eq!(store.get_object_tags("b", "k", "").await.unwrap().len(), 1);
        assert!(store.delete_object_tags("b", "k", "").await.unwrap());
        assert!(store.get_object_tags("b", "k", "").await.unwrap().is_empty());
    }

    /// `bucket_is_empty` on a node whose own copy of the bucket is empty, with
    /// one eligible peer at `endpoint`.
    async fn locally_empty_bucket_is_empty(endpoint: &str) -> Result<bool, ArcaError> {
        let (inner, _dir) = temp_store().await;
        inner.create_bucket("b").await.unwrap();
        let cluster = Arc::new(ClusterState::new("self-node", None, None));
        cluster.set_peers(vec![peer_at(endpoint)]);
        ClusterMetadataStore::new(inner, client(), cluster, tombstones().await)
            .bucket_is_empty("b")
            .await
    }

    /// A bucket is empty only if every eligible peer agrees (decision H14).
    #[tokio::test]
    async fn bucket_is_empty_asks_the_peers() {
        let (holds_objects, _h1) = spawn_fake_peer(r#"{"empty":false}"#).await;
        assert!(!locally_empty_bucket_is_empty(&holds_objects).await.unwrap());
        let (empty, _h2) = spawn_fake_peer(r#"{"empty":true}"#).await;
        assert!(locally_empty_bucket_is_empty(&empty).await.unwrap());
        // A peer that predates the route cannot say: the local view decides.
        // 0.37.0 takes the path for an S3 object and refuses the cluster key.
        for (status, body) in [
            ("404 Not Found", ""),
            ("403 Forbidden", "<Error><Code>InvalidAccessKeyId</Code></Error>"),
        ] {
            let (older, _h3) = spawn_fake_peer_answering(status, body).await;
            assert!(locally_empty_bucket_is_empty(&older).await.unwrap(), "{status}");
        }
        // A peer that refuses this node's signature has not answered.
        let (refusing, _h4) =
            spawn_fake_peer_answering("403 Forbidden", r#"{"error":"SignatureDoesNotMatch"}"#).await;
        assert!(locally_empty_bucket_is_empty(&refusing).await.is_err());
        // An eligible peer that does not answer: refuse, the client retries.
        match locally_empty_bucket_is_empty("http://127.0.0.1:1").await.unwrap_err() {
            ArcaError::S3(e) => assert_eq!(e.code, S3ErrorCode::ServiceUnavailable),
            other => panic!("expected ServiceUnavailable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn delete_bucket_marks_its_children_dead_beyond_a_recreate() {
        let (inner, _dir) = temp_store().await;
        let cluster = Arc::new(ClusterState::new("self-node", None, None));
        let tombstones = tombstones().await;
        let store = ClusterMetadataStore::new(inner, client(), cluster, tombstones.clone());
        store.create_bucket("b").await.unwrap();
        assert!(store.delete_bucket("b").await.unwrap());
        store.create_bucket("b").await.unwrap();

        let types: Vec<String> = tombstones
            .list_control_tombstones()
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.entity_type)
            .collect();
        assert_eq!(types, [TOMBSTONE_BUCKET_CHILDREN]);
    }

    #[tokio::test]
    async fn complete_multipart_object_consumes_the_upload_and_tombstones_it() {
        let (inner, _dir) = temp_store().await;
        inner.create_bucket("b").await.unwrap();
        let cluster = Arc::new(ClusterState::new("self-node", None, None));
        let tombstones = tombstones().await;
        let store = ClusterMetadataStore::new(inner, client(), cluster, tombstones.clone());
        store.create_multipart_upload(&sample_upload()).await.unwrap();
        let part = PartRecord {
            upload_id: "u1".to_string(),
            part_number: 1,
            blob_id: BlobId("part-blob".to_string()),
            size: 4,
            etag: "e".to_string(),
            checksum_value: None,
            last_modified: None,
        };
        store.put_part(&part).await.unwrap();

        let done = store
            .complete_multipart_object("u1", &sample_record(), &WritePrecondition::default())
            .await
            .unwrap();

        assert_eq!(done.parts.len(), 1);
        assert!(store.get_object("b", "k").await.unwrap().is_some());
        assert!(store.get_multipart_upload("u1").await.unwrap().is_none());
        // Closed like Abort and the old Complete closed it: a peer that was
        // down must not resurrect the upload from a snapshot.
        assert!(tombstones
            .list_control_tombstones()
            .await
            .unwrap()
            .iter()
            .any(|t| t.entity_type == TOMBSTONE_MULTIPART && t.entity_key == "u1"));
    }

    #[tokio::test]
    async fn complete_multipart_object_after_an_abort_writes_nothing() {
        let (inner, _dir) = temp_store().await;
        inner.create_bucket("b").await.unwrap();
        let cluster = Arc::new(ClusterState::new("self-node", None, None));
        let store = ClusterMetadataStore::new(inner, client(), cluster, tombstones().await);
        store.create_multipart_upload(&sample_upload()).await.unwrap();
        store.delete_multipart_upload("u1").await.unwrap();

        let err = store
            .complete_multipart_object("u1", &sample_record(), &WritePrecondition::default())
            .await
            .unwrap_err();

        match err {
            ArcaError::S3(e) => assert_eq!(e.code, S3ErrorCode::NoSuchUpload),
            other => panic!("expected NoSuchUpload, got {other:?}"),
        }
        assert!(store.get_object("b", "k").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn quorum_mode_refuses_multipart_create_without_majority() {
        let (inner, _dir) = temp_store().await;
        let cluster = Arc::new(ClusterState::new("self-node", Some(2), Some(3)));
        let store = ClusterMetadataStore::new(inner, client(), cluster, tombstones().await);
        let err = store
            .create_multipart_upload(&sample_upload())
            .await
            .unwrap_err();
        match err {
            ArcaError::S3(e) => assert_eq!(e.code, S3ErrorCode::ServiceUnavailable),
            other => panic!("expected ServiceUnavailable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn available_mode_set_retention_alone() {
        let (inner, _dir) = temp_store().await;
        inner.create_bucket("b").await.unwrap();
        let cluster = Arc::new(ClusterState::new("self-node", None, None));
        let store = ClusterMetadataStore::new(inner, client(), cluster, tombstones().await);
        store.put_object(&sample_record()).await.unwrap();
        // Sets the lock columns on the current version; replication re-sends the
        // row (no peers here, so just verify the local write + read-back path).
        let changed = store
            .set_object_retention("b", "k", None, Some("GOVERNANCE"), Some("2099-01-01T00:00:00Z"))
            .await
            .unwrap();
        assert!(changed);
        let row = store.get_latest_object("b", "k").await.unwrap().unwrap();
        assert_eq!(row.retention_mode.as_deref(), Some("GOVERNANCE"));
    }
}

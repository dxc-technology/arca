//! Store wrappers that add a child span to each call made by a traced request.
//!
//! Mounted around the stores of `AppState` only when `[monitoring.otlp]`
//! enables traces. Calls made outside a traced request (background workers,
//! unsampled requests) pass straight through.
//!
//! A span covers the call, not a stream it returns: for a blob read it ends
//! when the blob is open.

use std::future::Future;
use std::sync::Arc;

use arca_core::error::ArcaError;
use arca_core::store::blob::*;
use arca_core::store::metadata::*;
use arca_core::types::*;
use opentelemetry::trace::{FutureExt, SpanKind, Status, TraceContextExt, Tracer};
use opentelemetry::Context;
use opentelemetry_sdk::trace::SdkTracer;

/// Whether a call failed, for the status of its span.
pub trait Outcome {
    fn failed(&self) -> bool;
}

impl<T, E> Outcome for Result<T, E> {
    fn failed(&self) -> bool {
        self.is_err()
    }
}

/// A batch: one refused entry does not make the call a failure.
impl<T, E> Outcome for Vec<Result<T, E>> {
    fn failed(&self) -> bool {
        false
    }
}

/// A child of the current span, or `None` outside a sampled request.
pub fn child_span(tracer: &SdkTracer, name: &'static str, kind: SpanKind) -> Option<Context> {
    let parent = Context::current();
    if !parent.span().span_context().is_sampled() {
        return None;
    }
    let span = tracer.span_builder(name).with_kind(kind).start_with_context(tracer, &parent);
    Some(parent.with_span(span))
}

/// Runs `call` in a child span. The error itself is not recorded: its text can
/// hold object keys.
async fn traced<F>(tracer: &SdkTracer, name: &'static str, call: F) -> F::Output
where
    F: Future,
    F::Output: Outcome,
{
    let Some(cx) = child_span(tracer, name, SpanKind::Internal) else {
        return call.await;
    };
    let outcome = call.with_context(cx.clone()).await;
    if outcome.failed() {
        cx.span().set_status(Status::error("failed"));
    }
    cx.span().end();
    outcome
}

/// Defines a wrapper that forwards every listed method inside a span. The list
/// must name all the methods of the trait, those with a default body included:
/// the default would bypass the inner store's own version. A test compares it
/// with the trait.
macro_rules! traced_store {
    ($wrapper:ident, $store:ident, $prefix:literal, {
        $(async fn $method:ident(&self $(, $arg:ident: $ty:ty)* $(,)?) -> $ret:ty;)*
    }) => {
        pub struct $wrapper {
            inner: Arc<dyn $store>,
            tracer: SdkTracer,
        }

        impl $wrapper {
            pub fn new(inner: Arc<dyn $store>, tracer: SdkTracer) -> Self {
                Self { inner, tracer }
            }
        }

        #[async_trait::async_trait]
        impl $store for $wrapper {
            $(async fn $method(&self $(, $arg: $ty)*) -> $ret {
                traced(
                    &self.tracer,
                    concat!($prefix, ".", stringify!($method)),
                    self.inner.$method($($arg),*),
                )
                .await
            })*
        }
    };
}

traced_store!(TracedMetadataStore, MetadataStore, "metadata", {
    async fn list_buckets(&self) -> Result<Vec<BucketInfo>, ArcaError>;
    async fn create_bucket_owned(&self, name: &str, owner: &str) -> Result<(), ArcaError>;
    async fn create_bucket(&self, name: &str) -> Result<(), ArcaError>;
    async fn head_bucket(&self, name: &str) -> Result<Option<BucketInfo>, ArcaError>;
    async fn delete_bucket(&self, name: &str) -> Result<bool, ArcaError>;
    async fn bucket_is_empty(&self, name: &str) -> Result<bool, ArcaError>;
    async fn get_stats(&self) -> Result<StorageStats, ArcaError>;
    async fn put_object_if(
        &self,
        record: &ObjectRecord,
        pre: &WritePrecondition,
    ) -> Result<(Option<ObjectRecord>, Option<String>), ArcaError>;
    async fn put_object_tagged_if(
        &self,
        record: &ObjectRecord,
        pre: &WritePrecondition,
        tags: &[(String, String)],
    ) -> Result<(Option<ObjectRecord>, Option<String>), ArcaError>;
    async fn put_object(
        &self,
        record: &ObjectRecord,
    ) -> Result<(Option<ObjectRecord>, Option<String>), ArcaError>;
    async fn get_object(&self, bucket: &str, key: &str) -> Result<Option<ObjectRecord>, ArcaError>;
    async fn get_latest_object(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Option<ObjectRecord>, ArcaError>;
    async fn delete_object_if(
        &self,
        bucket: &str,
        key: &str,
        pre: &DeletePrecondition,
        marker_owner: &str,
    ) -> Result<Option<ObjectRecord>, ArcaError>;
    async fn delete_object(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Option<ObjectRecord>, ArcaError>;
    async fn list_objects(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        start_after: Option<&str>,
        max_keys: u32,
    ) -> Result<Vec<ObjectRecord>, ArcaError>;
    async fn get_object_parts(
        &self,
        bucket: &str,
        key: &str,
        version_id: Option<&str>,
    ) -> Result<Option<Vec<ObjectPart>>, ArcaError>;
    async fn get_object_with_tag_count(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Option<(ObjectRecord, usize)>, ArcaError>;
    async fn get_object_version_with_tag_count(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<Option<(ObjectRecord, usize)>, ArcaError>;
    async fn get_object_version(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<Option<ObjectRecord>, ArcaError>;
    async fn delete_object_version_if(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        pre: &DeletePrecondition,
    ) -> Result<Option<ObjectRecord>, ArcaError>;
    async fn delete_objects_if(
        &self,
        bucket: &str,
        entries: &[BatchDeleteEntry],
        marker_owner: &str,
    ) -> Vec<Result<Option<ObjectRecord>, ArcaError>>;
    async fn delete_object_version(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<Option<ObjectRecord>, ArcaError>;
    async fn list_object_versions_from(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        key_marker: Option<&str>,
        after: Option<&VersionPosition>,
        max_keys: u32,
    ) -> Result<Vec<ObjectRecord>, ArcaError>;
    async fn list_object_versions(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        key_marker: Option<&str>,
        version_id_marker: Option<&str>,
        max_keys: u32,
    ) -> Result<Vec<ObjectRecord>, ArcaError>;
    async fn list_all_object_versions(
        &self,
        bucket: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<ObjectRecord>, ArcaError>;
    async fn create_multipart_upload(
        &self,
        record: &MultipartUploadRecord,
    ) -> Result<(), ArcaError>;
    async fn get_multipart_upload(
        &self,
        upload_id: &str,
    ) -> Result<Option<MultipartUploadRecord>, ArcaError>;
    async fn put_part(&self, part: &PartRecord) -> Result<Option<PartRecord>, ArcaError>;
    async fn list_parts(&self, upload_id: &str) -> Result<Vec<PartRecord>, ArcaError>;
    async fn complete_multipart_object(
        &self,
        upload_id: &str,
        record: &ObjectRecord,
        pre: &WritePrecondition,
    ) -> Result<CompletedUpload, ArcaError>;
    async fn complete_multipart_object_tagged(
        &self,
        upload_id: &str,
        record: &ObjectRecord,
        pre: &WritePrecondition,
        tags: &[(String, String)],
    ) -> Result<CompletedUpload, ArcaError>;
    async fn delete_multipart_upload(&self, upload_id: &str) -> Result<Vec<PartRecord>, ArcaError>;
    async fn set_object_retention(
        &self,
        bucket: &str,
        key: &str,
        version_id: Option<&str>,
        retention_mode: Option<&str>,
        retain_until_date: Option<&str>,
    ) -> Result<bool, ArcaError>;
    async fn set_object_legal_hold(
        &self,
        bucket: &str,
        key: &str,
        version_id: Option<&str>,
        status: Option<&str>,
    ) -> Result<bool, ArcaError>;
    async fn update_object_encryption(
        &self,
        bucket: &str,
        key: &str,
        version_id: Option<&str>,
        algorithm: Option<&str>,
        key_id: Option<&str>,
    ) -> Result<bool, ArcaError>;
    async fn update_object_encryption_cas(
        &self,
        bucket: &str,
        key: &str,
        version_id: Option<&str>,
        old_blob_id: &BlobId,
        new_blob_id: &BlobId,
        algorithm: Option<&str>,
        key_id: Option<&str>,
    ) -> Result<bool, ArcaError>;
    async fn get_bucket_config(
        &self,
        bucket: &str,
        config_key: &str,
    ) -> Result<Option<String>, ArcaError>;
    async fn set_bucket_config(
        &self,
        bucket: &str,
        config_key: &str,
        config_value: &str,
    ) -> Result<(), ArcaError>;
    async fn delete_bucket_config(&self, bucket: &str, config_key: &str) -> Result<bool, ArcaError>;
    async fn get_bucket_tags(&self, bucket: &str) -> Result<Vec<(String, String)>, ArcaError>;
    async fn put_bucket_tags(
        &self,
        bucket: &str,
        tags: &[(String, String)],
    ) -> Result<(), ArcaError>;
    async fn delete_bucket_tags(&self, bucket: &str) -> Result<bool, ArcaError>;
    async fn get_object_tags(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<Vec<(String, String)>, ArcaError>;
    async fn put_object_tags(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        tags: &[(String, String)],
    ) -> Result<(), ArcaError>;
    async fn get_object_tag_set(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<Option<ObjectTagSet>, ArcaError>;
    async fn apply_remote_object_tags(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        tags: &[(String, String)],
        updated_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), ArcaError>;
    async fn delete_object_tags(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<bool, ArcaError>;
    async fn list_expired_objects(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        tags: &[(String, String)],
        cutoff: chrono::DateTime<chrono::Utc>,
        start_after: Option<&str>,
        max_keys: u32,
    ) -> Result<Vec<ObjectRecord>, ArcaError>;
    async fn list_noncurrent_expired_versions(
        &self,
        bucket: &str,
        rule: &NoncurrentExpiry<'_>,
        after: Option<(&str, &VersionPosition)>,
        max_keys: u32,
    ) -> Result<Vec<ObjectRecord>, ArcaError>;
    async fn list_stale_multipart_uploads(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        cutoff: chrono::DateTime<chrono::Utc>,
        after: Option<(&str, &str)>,
        max_uploads: u32,
    ) -> Result<Vec<MultipartUploadRecord>, ArcaError>;
    async fn list_multipart_uploads(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        key_marker: Option<&str>,
        upload_id_marker: Option<&str>,
        max_uploads: u32,
    ) -> Result<Vec<MultipartUploadRecord>, ArcaError>;
    async fn apply_remote_object(&self, record: &ObjectRecord) -> Result<(), ArcaError>;
    async fn apply_remote_version_delete(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<(), ArcaError>;
    async fn apply_remote_bucket(&self, info: &BucketInfo) -> Result<(), ArcaError>;
    async fn apply_remote_multipart_upload(
        &self,
        record: &MultipartUploadRecord,
    ) -> Result<(), ArcaError>;
    async fn apply_bucket_config_at(
        &self,
        bucket: &str,
        config_key: &str,
        config_value: &str,
        updated_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), ArcaError>;
    async fn apply_bucket_tags_at(
        &self,
        bucket: &str,
        tags: &[(String, String)],
        updated_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), ArcaError>;
    async fn list_rows_changed_since(
        &self,
        since: u64,
        limit: u32,
    ) -> Result<Vec<(u64, ObjectRecord)>, ArcaError>;
    async fn current_object_seq(&self) -> Result<u64, ArcaError>;
    async fn seed_object_seq_to_max(&self) -> Result<u64, ArcaError>;
    async fn purge_tombstones(
        &self,
        before: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, ArcaError>;
    async fn list_referenced_blob_ids(&self) -> Result<Vec<BlobId>, ArcaError>;
});

traced_store!(TracedBlobStore, BlobStore, "blob", {
    async fn put(&self, blob_id: &BlobId, stream: ByteStream) -> Result<BlobPutResult, ArcaError>;
    async fn put_with_hints(
        &self,
        blob_id: &BlobId,
        stream: ByteStream,
        hints: PutHints,
    ) -> Result<BlobPutResult, ArcaError>;
    async fn get(
        &self,
        blob_id: &BlobId,
        range: Option<ByteRange>,
    ) -> Result<BlobGetResult, ArcaError>;
    async fn get_known(
        &self,
        blob_id: &BlobId,
        range: Option<ByteRange>,
        sidecar: Option<&SidecarMeta>,
    ) -> Result<BlobGetResult, ArcaError>;
    async fn delete(&self, blob_id: &BlobId) -> Result<(), ArcaError>;
    async fn delete_assembled(&self, blob_id: &BlobId) -> Result<(), ArcaError>;
    async fn write_sidecar(&self, blob_id: &BlobId, meta: &SidecarMeta) -> Result<(), ArcaError>;
    async fn concat(
        &self,
        part_blob_ids: &[BlobId],
        output_blob_id: &BlobId,
    ) -> Result<BlobPutResult, ArcaError>;
});

traced_store!(TracedSsecBlobOps, SsecBlobOps, "blob_ssec", {
    async fn put_with_key(
        &self,
        blob_id: &BlobId,
        stream: ByteStream,
        customer_key: &[u8; 32],
    ) -> Result<(BlobPutResult, [u8; 4]), ArcaError>;
    async fn get_with_key(
        &self,
        blob_id: &BlobId,
        range: Option<ByteRange>,
        customer_key: &[u8; 32],
        nonce_prefix: &[u8; 4],
        plaintext_size: u64,
    ) -> Result<BlobGetResult, ArcaError>;
    async fn delete(&self, blob_id: &BlobId) -> Result<(), ArcaError>;
    async fn write_sidecar(&self, blob_id: &BlobId, meta: &SidecarMeta) -> Result<(), ArcaError>;
});

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::TracerProvider;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};

    /// The methods declared from `start` to the end of that block.
    fn methods(source: &str, start: &str, end: &str) -> Vec<String> {
        let block = &source[source.find(start).expect(start)..];
        let block = &block[..block.find(end).expect(end)];
        block
            .lines()
            .filter_map(|l| l.strip_prefix("    async fn ").or_else(|| l.strip_prefix("    fn ")))
            .map(|l| l[..l.find(['(', '<']).unwrap()].to_string())
            .collect()
    }

    #[test]
    fn wrappers_forward_every_method_of_their_trait() {
        let metadata = include_str!("../../arca-core/src/store/metadata.rs");
        let blob = include_str!("../../arca-core/src/store/blob.rs");
        let wrappers = include_str!("traced_store.rs");
        for (source, store, wrapper, at_least) in [
            (metadata, "MetadataStore", "TracedMetadataStore", 60),
            (blob, "BlobStore", "TracedBlobStore", 8),
            (blob, "SsecBlobOps", "TracedSsecBlobOps", 4),
        ] {
            let declared = methods(source, &format!("pub trait {store}:"), "\n}\n");
            let forwarded = methods(wrappers, &format!("traced_store!({wrapper},"), "\n});");
            assert!(declared.len() >= at_least, "{store}: found only {declared:?}");
            assert_eq!(declared, forwarded, "{wrapper} must list the methods of {store}");
        }
    }

    #[tokio::test]
    async fn spans_exist_only_inside_a_sampled_request() {
        let exporter = InMemorySpanExporter::default();
        let provider =
            SdkTracerProvider::builder().with_simple_exporter(exporter.clone()).build();
        let tracer = provider.tracer("test");

        traced(&tracer, "outside", async { Ok::<_, ()>(()) }).await.unwrap();
        assert!(exporter.get_finished_spans().unwrap().is_empty());

        let parent = Context::new().with_span(tracer.start("request"));
        async {
            traced(&tracer, "fine", async { Ok::<_, ()>(()) }).await.unwrap();
            traced(&tracer, "broken", async { Err::<(), _>("secret/key") }).await.unwrap_err();
        }
        .with_context(parent.clone())
        .await;

        let spans = exporter.get_finished_spans().unwrap();
        let names: Vec<_> = spans.iter().map(|s| s.name.as_ref()).collect();
        assert_eq!(names, ["fine", "broken"]);
        let request = parent.span().span_context().clone();
        for span in &spans {
            assert_eq!(span.span_context.trace_id(), request.trace_id());
            assert_eq!(span.parent_span_id, request.span_id());
        }
        assert_eq!(spans[0].status, Status::Unset);
        assert_eq!(spans[1].status, Status::error("failed"));
        assert!(!format!("{:?}", spans[1]).contains("secret/key"));
    }
}

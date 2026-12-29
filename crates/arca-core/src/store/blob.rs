//! Blob storage trait.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use futures_core::Stream;
use serde::{Deserialize, Serialize};

use crate::types::BlobId;

/// Reasons a write bypassed compression, for metrics.
#[derive(Debug, Clone, Copy)]
pub enum CompressionSkipReason {
    Disabled,
    Mime,
    Size,
}

impl CompressionSkipReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Mime => "mime",
            Self::Size => "size",
        }
    }
}

/// Thread-safe compression metrics shared between the `CompressingBlobStore`
/// (which increments counters) and the Prometheus renderer (which reads them).
#[derive(Debug, Default)]
pub struct CompressionMetrics {
    zstd_plain: AtomicU64,
    zstd_comp: AtomicU64,
    lz4_plain: AtomicU64,
    lz4_comp: AtomicU64,
    snappy_plain: AtomicU64,
    snappy_comp: AtomicU64,
    gzip_plain: AtomicU64,
    gzip_comp: AtomicU64,
    brotli_plain: AtomicU64,
    brotli_comp: AtomicU64,
    xz_plain: AtomicU64,
    xz_comp: AtomicU64,
    skipped_disabled: AtomicU64,
    skipped_mime: AtomicU64,
    skipped_size: AtomicU64,
}

impl CompressionMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_bytes(&self, alg: CompressionAlgorithm, plain: u64, compressed: u64) {
        let (p, c) = match alg {
            CompressionAlgorithm::Zstd => (&self.zstd_plain, &self.zstd_comp),
            CompressionAlgorithm::Lz4 => (&self.lz4_plain, &self.lz4_comp),
            CompressionAlgorithm::Snappy => (&self.snappy_plain, &self.snappy_comp),
            CompressionAlgorithm::Gzip => (&self.gzip_plain, &self.gzip_comp),
            CompressionAlgorithm::Brotli => (&self.brotli_plain, &self.brotli_comp),
            CompressionAlgorithm::Xz => (&self.xz_plain, &self.xz_comp),
        };
        p.fetch_add(plain, Ordering::Relaxed);
        c.fetch_add(compressed, Ordering::Relaxed);
    }

    pub fn record_skipped(&self, reason: CompressionSkipReason) {
        let counter = match reason {
            CompressionSkipReason::Disabled => &self.skipped_disabled,
            CompressionSkipReason::Mime => &self.skipped_mime,
            CompressionSkipReason::Size => &self.skipped_size,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns `(algorithm, plaintext_bytes, compressed_bytes)` tuples for all
    /// algorithms, in a stable order.
    pub fn snapshot_bytes(&self) -> Vec<(CompressionAlgorithm, u64, u64)> {
        vec![
            (
                CompressionAlgorithm::Zstd,
                self.zstd_plain.load(Ordering::Relaxed),
                self.zstd_comp.load(Ordering::Relaxed),
            ),
            (
                CompressionAlgorithm::Lz4,
                self.lz4_plain.load(Ordering::Relaxed),
                self.lz4_comp.load(Ordering::Relaxed),
            ),
            (
                CompressionAlgorithm::Snappy,
                self.snappy_plain.load(Ordering::Relaxed),
                self.snappy_comp.load(Ordering::Relaxed),
            ),
            (
                CompressionAlgorithm::Gzip,
                self.gzip_plain.load(Ordering::Relaxed),
                self.gzip_comp.load(Ordering::Relaxed),
            ),
            (
                CompressionAlgorithm::Brotli,
                self.brotli_plain.load(Ordering::Relaxed),
                self.brotli_comp.load(Ordering::Relaxed),
            ),
            (
                CompressionAlgorithm::Xz,
                self.xz_plain.load(Ordering::Relaxed),
                self.xz_comp.load(Ordering::Relaxed),
            ),
        ]
    }

    /// Returns `(disabled, mime, size)` skip counters.
    pub fn snapshot_skipped(&self) -> (u64, u64, u64) {
        (
            self.skipped_disabled.load(Ordering::Relaxed),
            self.skipped_mime.load(Ordering::Relaxed),
            self.skipped_size.load(Ordering::Relaxed),
        )
    }
}

/// A streaming byte source for reading or writing blobs.
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, io::Error>> + Send>>;

/// Encryption metadata for a blob (stored in sidecar + returned from put).
///
/// For SSE-S3/SSE-KMS (algorithm="AES256"): all fields present.
/// For SSE-C (algorithm="SSE-C"): only `algorithm` and `nonce_prefix` are set;
/// `encrypted_dek`, `dek_nonce`, and `key_id` are empty (customer manages key).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlobEncryptionInfo {
    /// Algorithm identifier: "AES256" for SSE-S3/SSE-KMS, "SSE-C" for SSE-C.
    pub algorithm: String,
    /// Base64-encoded encrypted DEK (data encryption key). Empty for SSE-C.
    #[serde(default)]
    pub encrypted_dek: String,
    /// Base64-encoded nonce used to wrap the DEK. Empty for SSE-C.
    #[serde(default)]
    pub dek_nonce: String,
    /// Base64-encoded 4-byte random nonce prefix for chunk encryption.
    pub nonce_prefix: String,
    /// Key ID: first 8 hex chars of SHA-256(master_key). Empty for SSE-C.
    #[serde(default)]
    pub key_id: String,
}

/// Supported compression algorithms for transparent at-rest compression.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompressionAlgorithm {
    Zstd,
    Lz4,
    Snappy,
    Gzip,
    Brotli,
    Xz,
}

impl CompressionAlgorithm {
    /// Short ASCII name (matches TOML spelling, used in XML and logs).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Zstd => "zstd",
            Self::Lz4 => "lz4",
            Self::Snappy => "snappy",
            Self::Gzip => "gzip",
            Self::Brotli => "brotli",
            Self::Xz => "xz",
        }
    }

    /// Single-byte code embedded in the on-disk frame header.
    pub fn code(&self) -> u8 {
        match self {
            Self::Zstd => 1,
            Self::Lz4 => 2,
            Self::Snappy => 3,
            Self::Gzip => 4,
            Self::Brotli => 5,
            Self::Xz => 6,
        }
    }

    /// Parses a single-byte algorithm code from the on-disk frame header.
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Zstd),
            2 => Some(Self::Lz4),
            3 => Some(Self::Snappy),
            4 => Some(Self::Gzip),
            5 => Some(Self::Brotli),
            6 => Some(Self::Xz),
            _ => None,
        }
    }

    /// Parses a TOML/XML string into an algorithm.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "zstd" => Some(Self::Zstd),
            "lz4" => Some(Self::Lz4),
            "snappy" => Some(Self::Snappy),
            "gzip" => Some(Self::Gzip),
            "brotli" => Some(Self::Brotli),
            "xz" => Some(Self::Xz),
            _ => None,
        }
    }
}

/// Compression metadata for a blob (stored in sidecar when a blob was compressed).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlobCompressionInfo {
    /// Concrete algorithm used (never `Auto` — resolved before write).
    pub algorithm: CompressionAlgorithm,
    /// Plaintext chunk size used to frame the file (bytes).
    pub chunk_size: u32,
    /// Original plaintext size in bytes (mirrors `SidecarMeta.size`).
    pub original_size: u64,
    /// On-disk size after compression (framed, including header + footer).
    pub compressed_size: u64,
}

/// Result of a successful blob put operation.
#[derive(Debug, Clone)]
pub struct BlobPutResult {
    /// Size in bytes of the written blob.
    pub size: u64,
    /// Hex-encoded MD5 hash of the blob content (used as S3 ETag).
    pub etag: String,
    /// Encryption metadata, if the blob was encrypted.
    pub encryption: Option<BlobEncryptionInfo>,
    /// Compression metadata, if the blob was compressed.
    pub compression: Option<BlobCompressionInfo>,
    /// When `Some`, this blob is a composite of already-stored parts and
    /// must NOT have a physical file written; the caller is expected to
    /// write a sidecar with `composite: Some(parts)` and skip part cleanup.
    /// Set by `EncryptingBlobStore::concat` for encrypted parts (avoiding the
    /// decrypt+re-encrypt cost) and by `FsBlobStore::concat` for plain
    /// (unencrypted, uncompressed) parts (avoiding the copy). `None` for
    /// normal blobs.
    pub composite_parts: Option<Vec<CompositePart>>,
}

/// Optional hints provided by the handler at write time, consumed by
/// transparent layers (currently compression). Empty by default — unknown
/// hints fall back to safe defaults inside the wrapper.
#[derive(Debug, Clone, Default)]
pub struct PutHints {
    /// Client-advertised Content-Type (used by compression MIME filter).
    pub content_type: Option<String>,
    /// Expected plaintext size in bytes (used by compression size filter).
    pub size_hint: Option<u64>,
    /// Bucket name, when known, so the wrapper can resolve per-bucket policy.
    pub bucket: Option<String>,
}

/// A byte range for partial reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    /// Start byte offset (inclusive).
    pub start: u64,
    /// End byte offset (inclusive). If None, read to end of file.
    pub end: Option<u64>,
}

/// Result of a successful blob get operation.
pub struct BlobGetResult {
    /// Streaming body of the blob (or range thereof).
    pub stream: ByteStream,
    /// Number of bytes in this response (full file or range length).
    pub content_length: u64,
}

/// One part of a composite blob (the result of a `CompleteMultipartUpload`
/// that avoids physically copying the parts into a single final blob).
///
/// On read, the composite sidecar is walked in order and each part is
/// streamed (and decrypted, when applicable). Each part keeps its own
/// DEK / nonce_prefix when encrypted; for plain (unencrypted, uncompressed)
/// parts the `encryption` field is `None`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompositePart {
    /// Blob ID of the on-disk part file. The part is still referenced by
    /// the composite sidecar after CompleteMultipartUpload — never deleted
    /// until the composite itself is deleted.
    pub blob_id: BlobId,
    /// Plaintext size in bytes of this part.
    pub plaintext_size: u64,
    /// Hex-encoded MD5 of the plaintext (= the part's S3 ETag).
    pub plaintext_etag: String,
    /// Per-part encryption info (DEK, nonce prefix, key id) when the part
    /// is encrypted. `None` for plain composite parts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption: Option<BlobEncryptionInfo>,
}

/// Sidecar metadata written alongside blob files for disaster recovery.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SidecarMeta {
    pub bucket: String,
    pub key: String,
    pub size: u64,
    pub etag: String,
    pub content_type: Option<String>,
    pub last_modified: String,
    /// User and system metadata (`x-amz-meta-*`, `cache-control`, etc.).
    /// Defaults to empty for backward compatibility with older sidecar files.
    #[serde(default)]
    pub metadata: std::collections::HashMap<String, String>,
    /// Encryption metadata. Absent/null = unencrypted (backward compatible).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption: Option<BlobEncryptionInfo>,
    /// Compression metadata. Absent/null = uncompressed (backward compatible).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compression: Option<BlobCompressionInfo>,
    /// Version ID for versioned objects. Absent for unversioned ones, and for
    /// versioned ones written by v0.37.0 and earlier, which never set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    /// Composite parts, when this blob is the result of a
    /// `CompleteMultipartUpload` assembled without copying (encrypted parts,
    /// or plain unencrypted and uncompressed ones). Absent for non-composite blobs (backward
    /// compatible). When present, the on-disk file `{blob_path}` does not
    /// exist; reads stream from each part in order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composite: Option<Vec<CompositePart>>,
    /// Owner of the object. Absent in sidecars written by v0.37.0 and
    /// earlier, and in those of multipart parts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Whether the blob is a part of a multipart upload, never an object of
    /// its own. Absent in sidecars written by v0.37.0 and earlier: see
    /// [`SidecarMeta::is_multipart_part`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub multipart_part: bool,
}

impl SidecarMeta {
    /// Whether this sidecar describes a multipart part. Sidecars written
    /// before the `multipart_part` marker are told by their key,
    /// `{key}#{upload_id}#{part_number}` with a UUID upload id.
    pub fn is_multipart_part(&self) -> bool {
        if self.multipart_part {
            return true;
        }
        // A sidecar with an owner was written by a version that marks parts.
        if self.owner.is_some() || self.composite.is_some() {
            return false;
        }
        let mut fields = self.key.rsplitn(3, '#');
        let (Some(number), Some(upload_id), Some(_)) = (fields.next(), fields.next(), fields.next()) else {
            return false;
        };
        number.parse::<u32>().is_ok_and(|n| (1..=10_000).contains(&n))
            && uuid::Uuid::try_parse(upload_id).is_ok()
    }

    /// Whether every blob id this sidecar names (its composite parts) is a
    /// valid [`BlobId`]. A sidecar from a cluster peer must pass before it is
    /// stored: its part ids later become file names.
    pub fn has_valid_blob_refs(&self) -> bool {
        self.composite
            .as_ref()
            .is_none_or(|parts| parts.iter().all(|p| p.blob_id.is_valid()))
    }
}

/// Trait for blob (binary data) storage operations.
#[async_trait::async_trait]
pub trait BlobStore: Send + Sync {
    /// Writes a blob from a byte stream, computing MD5 as it goes.
    ///
    /// Durability contract: **a blob is durable once its sidecar has been
    /// written.** The file data is fsynced before it is published, but the
    /// directory entry is not: the sidecar lives in the same directory and
    /// [`BlobStore::write_sidecar`] fsyncs that directory, covering both. So
    /// every caller of `put` / `put_with_hints` / `concat` (and of
    /// [`RawBlobOps::write_raw`]) must write the blob's sidecar, and fail if
    /// that write fails, before committing any metadata that references the
    /// blob.
    async fn put(
        &self,
        blob_id: &BlobId,
        stream: ByteStream,
    ) -> Result<BlobPutResult, crate::error::ArcaError>;

    /// Writes a blob with optional hints (content type, size, bucket) that
    /// transparent wrappers may use to steer their decisions.
    ///
    /// Default implementation ignores the hints and delegates to `put`.
    async fn put_with_hints(
        &self,
        blob_id: &BlobId,
        stream: ByteStream,
        _hints: PutHints,
    ) -> Result<BlobPutResult, crate::error::ArcaError> {
        self.put(blob_id, stream).await
    }

    /// Reads a blob (or byte range) as a stream.
    async fn get(
        &self,
        blob_id: &BlobId,
        range: Option<ByteRange>,
    ) -> Result<BlobGetResult, crate::error::ArcaError>;

    /// [`BlobStore::get`] for a caller that has already read this blob's
    /// sidecar (`None`: the blob has none), so this store does not read it
    /// again. A stack of stores reads the sidecar once, at the top, and each
    /// layer hands it down through this method. The default ignores it.
    async fn get_known(
        &self,
        blob_id: &BlobId,
        range: Option<ByteRange>,
        sidecar: Option<&SidecarMeta>,
    ) -> Result<BlobGetResult, crate::error::ArcaError> {
        let _ = sidecar;
        self.get(blob_id, range).await
    }

    /// Deletes a blob and its sidecar. Ignores not-found errors.
    async fn delete(&self, blob_id: &BlobId) -> Result<(), crate::error::ArcaError>;

    /// Deletes only this blob's own file and sidecar, without cascading into
    /// composite parts (unlike [`BlobStore::delete`]). Used to discard a
    /// freshly assembled multipart blob when a conditional
    /// `CompleteMultipartUpload` is refused after assembly: the
    /// already-uploaded parts must survive so the client can retry, only the
    /// (not-yet-visible) assembled blob goes away.
    async fn delete_assembled(&self, blob_id: &BlobId) -> Result<(), crate::error::ArcaError>;

    /// Writes sidecar metadata alongside the blob file, atomically and
    /// durably (temp file, fsync, rename, directory fsync).
    ///
    /// This is also the point where the blob written by `put` /
    /// `put_with_hints` / `concat` becomes durable (see [`BlobStore::put`]):
    /// an `Err` means the blob may not survive a power loss, so the caller
    /// must discard it and fail the request instead of committing metadata.
    async fn write_sidecar(
        &self,
        blob_id: &BlobId,
        meta: &SidecarMeta,
    ) -> Result<(), crate::error::ArcaError>;

    /// Concatenates multiple blobs into a single output blob, computing MD5,
    /// or returns a composite result that references them without copying
    /// (`composite_parts`). The output follows the same durability contract
    /// as [`BlobStore::put`].
    ///
    /// There is deliberately no default implementation: a multipart upload
    /// has up to 10,000 parts, so an implementation must never hold every
    /// part open at once (see `composite::concat_lazily` in arca-storage).
    async fn concat(
        &self,
        part_blob_ids: &[BlobId],
        output_blob_id: &BlobId,
    ) -> Result<BlobPutResult, crate::error::ArcaError>;
}

/// Trait for SSE-C (Server-Side Encryption with Customer-provided keys) blob operations.
///
/// Unlike `BlobStore`, the encryption key is per-call (not per-instance).
#[async_trait::async_trait]
pub trait SsecBlobOps: Send + Sync {
    /// Writes a blob encrypted with the customer-provided key.
    /// Returns `(BlobPutResult, nonce_prefix)`. Same durability contract as
    /// [`BlobStore::put`]: the blob is durable once its sidecar is written.
    async fn put_with_key(
        &self,
        blob_id: &BlobId,
        stream: ByteStream,
        customer_key: &[u8; 32],
    ) -> Result<(BlobPutResult, [u8; 4]), crate::error::ArcaError>;

    /// Reads a blob encrypted with SSE-C using the customer-provided key.
    async fn get_with_key(
        &self,
        blob_id: &BlobId,
        range: Option<ByteRange>,
        customer_key: &[u8; 32],
        nonce_prefix: &[u8; 4],
        plaintext_size: u64,
    ) -> Result<BlobGetResult, crate::error::ArcaError>;

    /// Deletes a blob (no key needed).
    async fn delete(&self, blob_id: &BlobId) -> Result<(), crate::error::ArcaError>;

    /// Writes sidecar metadata alongside the blob file.
    async fn write_sidecar(
        &self,
        blob_id: &BlobId,
        meta: &SidecarMeta,
    ) -> Result<(), crate::error::ArcaError>;
}

/// Raw, verbatim blob access for cluster replication (Phase 29 HA).
///
/// These operate on the physical on-disk artifacts, bypassing the
/// composite/encryption/compression layers, so a blob can be replicated
/// byte-for-byte to peers and stored under the identical `blob_id`. The
/// receiving cluster endpoints live in `arca-proto`, which cannot see the
/// concrete `FsBlobStore`; like [`SsecBlobOps`], this trait keeps the raw
/// operations behind an `arca-core` interface so `AppState` can hold an
/// `Arc<dyn RawBlobOps>` without `arca-proto` depending on `arca-storage`.
#[async_trait::async_trait]
pub trait RawBlobOps: Send + Sync {
    /// Streams the raw on-disk bytes of a blob verbatim (no composite assembly,
    /// no decrypt/decompress). Errors if the physical file is absent (e.g. a
    /// composite blob, which has no file of its own — replicate its parts).
    async fn read_raw(&self, blob_id: &BlobId) -> Result<BlobGetResult, crate::error::ArcaError>;

    /// Writes raw bytes to a blob verbatim. Idempotent: re-delivering the same
    /// `blob_id` overwrites with identical bytes. No MD5, no sidecar (shipped
    /// separately via [`RawBlobOps::write_sidecar`]). Same durability contract
    /// as [`BlobStore::put`]: the blob is durable once that sidecar is written.
    async fn write_raw(
        &self,
        blob_id: &BlobId,
        stream: ByteStream,
    ) -> Result<u64, crate::error::ArcaError>;

    /// Whether the blob's physical file exists (anti-entropy / repair probe).
    async fn exists(&self, blob_id: &BlobId) -> Result<bool, crate::error::ArcaError>;

    /// Writes sidecar metadata alongside the blob file (verbatim), durably;
    /// this also makes a blob written by [`RawBlobOps::write_raw`] durable.
    async fn write_sidecar(
        &self,
        blob_id: &BlobId,
        meta: &SidecarMeta,
    ) -> Result<(), crate::error::ArcaError>;

    /// Reads and parses the sidecar for a blob. `Ok(None)` if absent.
    async fn read_sidecar(
        &self,
        blob_id: &BlobId,
    ) -> Result<Option<SidecarMeta>, crate::error::ArcaError>;

    /// Lists every physical blob FILE on disk (not sidecars), each with its last
    /// modification time. Used by the cluster blob GC scan to find reclaim
    /// candidates (and to grace-protect freshly-written blobs). Composite blobs
    /// have no file, so they never appear here.
    async fn list_blob_ids(
        &self,
    ) -> Result<Vec<(BlobId, std::time::SystemTime)>, crate::error::ArcaError>;

    /// Lists the blob ids of every sidecar (`.meta`) on disk. The GC reads each
    /// to discover composite blobs and the part blob_ids they keep alive.
    async fn list_sidecar_ids(&self) -> Result<Vec<BlobId>, crate::error::ArcaError>;

    /// Deletes a single physical blob file and its sidecar verbatim. Unlike
    /// [`BlobStore::delete`] this does NOT cascade into composite parts: the GC
    /// decides reclaim per file from a fully-computed referenced set, so a
    /// cascade here could drop a part still referenced elsewhere.
    async fn delete_blob_file(&self, blob_id: &BlobId) -> Result<(), crate::error::ArcaError>;

    /// Lists the temp files interrupted writes left behind (blob and sidecar
    /// temps, partial bytes nothing reads), each with its last modification
    /// time. Never the recovery files of an in-place rewrite, which their
    /// command owns.
    async fn list_reclaimable_temp_files(
        &self,
    ) -> Result<Vec<(std::path::PathBuf, std::time::SystemTime)>, crate::error::ArcaError>;

    /// Deletes one file listed by [`RawBlobOps::list_reclaimable_temp_files`];
    /// refuses any other path. A file already gone is not an error.
    async fn delete_temp_file(&self, path: &std::path::Path) -> Result<(), crate::error::ArcaError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sidecar(composite: Option<Vec<CompositePart>>) -> SidecarMeta {
        SidecarMeta {
            bucket: "b".into(),
            key: "k".into(),
            size: 0,
            etag: String::new(),
            content_type: None,
            last_modified: String::new(),
            metadata: Default::default(),
            encryption: None,
            compression: None,
            version_id: None,
            composite,
            ..Default::default()
        }
    }

    fn part(id: &str) -> CompositePart {
        CompositePart {
            blob_id: BlobId(id.into()),
            plaintext_size: 0,
            plaintext_etag: String::new(),
            encryption: None,
        }
    }

    #[test]
    fn multipart_parts_are_told_by_marker_or_by_legacy_key() {
        let with_key = |key: &str| SidecarMeta { key: key.into(), ..sidecar(None) };
        let upload = "550e8400-e29b-41d4-a716-446655440000";
        let legacy = with_key(&format!("dir/a#b#{upload}#7"));
        assert!(legacy.is_multipart_part());
        assert!(SidecarMeta { multipart_part: true, ..with_key("k") }.is_multipart_part());

        assert!(!with_key("k").is_multipart_part());
        assert!(!with_key("k#x#1").is_multipart_part());
        assert!(!with_key(&format!("k#{upload}#0")).is_multipart_part());
        assert!(!with_key(&format!("k#{upload}#10001")).is_multipart_part());
        assert!(!with_key(&format!("{upload}#1")).is_multipart_part());
        // An object really named like a part: its owner tells it apart.
        assert!(!SidecarMeta { owner: Some("root".into()), ..legacy }.is_multipart_part());
    }

    #[test]
    fn a_sidecar_written_by_an_older_version_still_parses() {
        let old = r#"{"bucket":"b","key":"k","size":1,"etag":"e","content_type":null,
                      "last_modified":"2026-01-01T00:00:00Z"}"#;
        let meta: SidecarMeta = serde_json::from_str(old).unwrap();
        assert!(meta.owner.is_none() && meta.version_id.is_none() && !meta.multipart_part);
        // And the new fields stay out of the file when unset.
        let json = serde_json::to_string(&meta).unwrap();
        assert!(!json.contains("owner") && !json.contains("multipart_part"), "{json}");
    }

    #[test]
    fn sidecar_blob_refs_must_all_be_valid_uuids() {
        assert!(sidecar(None).has_valid_blob_refs());
        assert!(sidecar(Some(vec![part(&BlobId::new().0)])).has_valid_blob_refs());
        assert!(!sidecar(Some(vec![part(&BlobId::new().0), part("../../x")])).has_valid_blob_refs());
    }
}

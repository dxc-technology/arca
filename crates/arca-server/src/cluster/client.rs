//! Inter-node cluster transport client (Phase 29 HA).
//!
//! Sibling of the Phase 28 [`crate::replicator::client::OutboundClient`], but it
//! targets the dedicated internal `/cluster/v1/*` endpoints (never the public S3
//! path) so blob ids, version ids, and sidecars travel verbatim. Requests are
//! signed with the shared cluster credential (fixed access key + `[cluster]
//! .secret`) and carry this node's id in the loop-prevention source header.
//!
//! Blob bodies are streamed with [`reqwest::Body::wrap_stream`] — no buffering
//! of whole objects in memory (the limitation Phase 28 accepted via its
//! `collect_stream`).
//!
//! The `send_*` / `fetch_blob` methods are consumed by the write-path
//! decorators (`ClusterBlobStore` / `ClusterMetadataStore`).

use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::{SpanKind, Status, TraceContextExt};
use opentelemetry::KeyValue;
use opentelemetry_http::HeaderInjector;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracer;

use crate::traced_store::child_span;
use std::time::Duration;

use arca_auth::{sign_outbound_request, SignOutboundInput};
use arca_core::cluster::{
    ClusterBucketEmpty, ClusterBucketEmptyRequest, ClusterManifest, ClusterManifestRequest, ClusterObjectAck, ClusterPingResponse,
    ClusterVersionDelete, ControlOp, ControlSnapshot, CLUSTER_ACCESS_KEY,
    CLUSTER_PING_NONCE_HEADER, CLUSTER_REGION, CLUSTER_SIDECAR_HEADER,
};
use arca_core::store::{ByteStream, SidecarMeta};
use arca_core::types::{BlobId, ObjectRecord};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use futures_util::TryStreamExt;
use reqwest::header::HeaderMap;
use reqwest::Body;

use crate::sigv4_http::{base_signed_headers, now_iso8601, push_signed_headers};

/// Errors from the cluster transport client.
#[derive(Debug, thiserror::Error)]
pub enum ClusterError {
    #[error("peer returned HTTP {status}: {body}")]
    Http { status: u16, body: String },

    #[error("network error: {0}")]
    Network(String),

    #[error("malformed peer URL: {0}")]
    BadUrl(String),

    #[error("serialization error: {0}")]
    Serde(String),
}

impl ClusterError {
    /// Whether the peer predates the `/cluster/v1/*` route it was asked for.
    /// Such a peer routes the path to the S3 API (an object of a bucket named
    /// `cluster`), whose authentication does not know the cluster access key
    /// and answers `403 InvalidAccessKeyId` in XML. The cluster routes answer
    /// in JSON, and a wrong secret is not that error: both stay failures.
    pub fn is_unknown_route(&self) -> bool {
        match self {
            Self::Http { status: 404, .. } => true,
            Self::Http { status: 403, body } => body.contains("<Code>InvalidAccessKeyId</Code>"),
            _ => false,
        }
    }
}

/// PEM material for VERIFIED inter-node TLS (`[cluster.tls]`, decision H12,
/// resolves TD-015): the cluster CA joins the trust roots of every inter-node
/// client, and this node's CA-signed cert+key is presented as the client
/// identity (the peer's route layer requires it). Loaded once at startup,
/// shared by the transport client and the membership prober.
#[derive(Clone)]
pub struct ClusterTlsMaterial {
    /// Cluster CA certificate (PEM).
    ca_pem: Vec<u8>,
    /// This node's certificate + private key, concatenated PEM — the shape
    /// `reqwest::Identity::from_pem` expects with the rustls backend.
    identity_pem: Vec<u8>,
}

impl ClusterTlsMaterial {
    /// Reads the `[cluster.tls]` files into memory.
    pub fn load(cfg: &crate::config::ClusterTlsConfig) -> anyhow::Result<Self> {
        use anyhow::Context;
        let ca_pem = std::fs::read(&cfg.ca_file)
            .with_context(|| format!("reading [cluster.tls] ca_file: {}", cfg.ca_file))?;
        let cert = std::fs::read(&cfg.cert_file)
            .with_context(|| format!("reading [cluster.tls] cert_file: {}", cfg.cert_file))?;
        let key = std::fs::read(&cfg.key_file)
            .with_context(|| format!("reading [cluster.tls] key_file: {}", cfg.key_file))?;
        let mut identity_pem = cert;
        identity_pem.push(b'\n');
        identity_pem.extend_from_slice(&key);
        Ok(Self { ca_pem, identity_pem })
    }

    /// Applies the material to a `reqwest` builder: trust the cluster CA (on
    /// top of the system roots, so a publicly-signed listener cert keeps
    /// working) and present this node's client identity. Certificate
    /// verification stays ON: that is the whole point of verified inter-node TLS.
    pub fn apply(&self, builder: reqwest::ClientBuilder) -> reqwest::Result<reqwest::ClientBuilder> {
        let ca = reqwest::Certificate::from_pem(&self.ca_pem)?;
        let identity = reqwest::Identity::from_pem(&self.identity_pem)?;
        Ok(builder.add_root_certificate(ca).identity(identity))
    }
}

/// Signed transport to a single cluster peer's `/cluster/v1/*` endpoints.
/// Cheap to clone (shares the underlying `reqwest::Client` connection pool).
#[derive(Clone)]
pub struct ClusterClient {
    http: reqwest::Client,
    /// This node's id, sent as the loop-prevention source header.
    node_id: String,
    /// Shared cluster secret (the secret half of the cluster credential).
    secret: String,
    /// Set when `[monitoring.otlp]` enables traces.
    tracer: Option<SdkTracer>,
}

impl ClusterClient {
    /// Builds a client signing as this node, with the given request timeout.
    /// `tls` carries the verified inter-node TLS material when `[cluster.tls]`
    /// is configured (mandatory over HTTPS); peer certificates are ALWAYS
    /// verified — the TD-015 accept-invalid-certs accommodation is gone.
    pub fn new(
        node_id: impl Into<String>,
        secret: impl Into<String>,
        timeout: Duration,
        tls: Option<&ClusterTlsMaterial>,
    ) -> Result<Self, ClusterError> {
        crate::crypto::ensure_default_crypto_provider();
        let mut builder = reqwest::Client::builder()
            .timeout(timeout)
            .user_agent(concat!("arca-cluster/", env!("CARGO_PKG_VERSION")));
        if let Some(tls) = tls {
            builder = tls
                .apply(builder)
                .map_err(|e| ClusterError::Network(e.to_string()))?;
        }
        let http = builder
            .build()
            .map_err(|e| ClusterError::Network(e.to_string()))?;
        Ok(Self {
            http,
            node_id: node_id.into(),
            secret: secret.into(),
            tracer: None,
        })
    }

    /// Traces the calls made on behalf of a traced request.
    pub fn with_tracer(mut self, tracer: Option<SdkTracer>) -> Self {
        self.tracer = tracer;
        self
    }

    /// Replicates a fully-formed object row verbatim to a peer
    /// (`POST /cluster/v1/object`). The peer applies it via
    /// `MetadataStore::apply_remote_object` (idempotent, LWW) and returns a
    /// [`ClusterObjectAck`] self-certifying what it durably holds, which the
    /// origin counts against the write quorum (decision H1, full ACK per decision H2).
    pub async fn send_object(
        &self,
        endpoint: &str,
        record: &ObjectRecord,
    ) -> Result<ClusterObjectAck, ClusterError> {
        let body = serde_json::to_vec(record).map_err(|e| ClusterError::Serde(e.to_string()))?;
        let bytes = self
            .post_json_recv(endpoint, "/cluster/v1/object", body)
            .await?;
        Ok(Self::parse_ack(&bytes))
    }

    /// Replicates a hard-delete of a single object version to a peer
    /// (`POST /cluster/v1/object/delete`). `version_id == "null"` targets the
    /// null-version row. Returns the peer's [`ClusterObjectAck`].
    pub async fn send_version_delete(
        &self,
        endpoint: &str,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<ClusterObjectAck, ClusterError> {
        let payload = ClusterVersionDelete {
            bucket: bucket.to_string(),
            key: key.to_string(),
            version_id: version_id.to_string(),
        };
        let body = serde_json::to_vec(&payload).map_err(|e| ClusterError::Serde(e.to_string()))?;
        let bytes = self
            .post_json_recv(endpoint, "/cluster/v1/object/delete", body)
            .await?;
        Ok(Self::parse_ack(&bytes))
    }

    /// Parses a [`ClusterObjectAck`] from a 2xx response body (decision H2:
    /// a full ACK is `applied && has_blob`). A body that does not parse as an
    /// ack is treated as a full ACK: a peer running a pre-ACK version answers
    /// `200 OK` with an empty body (rolling-upgrade path, decision H10), the
    /// 200 already meant "applied", and the legacy contract had no blob
    /// self-certification.
    fn parse_ack(body: &[u8]) -> ClusterObjectAck {
        serde_json::from_slice(body).unwrap_or(ClusterObjectAck {
            applied: true,
            has_blob: true,
        })
    }

    /// Replicates a control-plane operation to a peer (`POST /cluster/v1/op`).
    /// The peer applies it idempotently to its local stores.
    pub async fn send_op(&self, endpoint: &str, op: &ControlOp) -> Result<(), ClusterError> {
        let body = serde_json::to_vec(op).map_err(|e| ClusterError::Serde(e.to_string()))?;
        self.post_json(endpoint, "/cluster/v1/op", body).await
    }

    /// Pulls a peer's changed-since object manifest (`POST /cluster/v1/manifest`):
    /// every row the peer wrote with `seq > since`, up to `limit`, plus the
    /// cursor to advance. The anti-entropy worker loops this per peer until the
    /// batch is short. A POST (not a query-string GET) keeps the request body
    /// the `UNSIGNED-PAYLOAD` the signing path already uses.
    pub async fn fetch_manifest(
        &self,
        endpoint: &str,
        since: u64,
        limit: u32,
    ) -> Result<ClusterManifest, ClusterError> {
        let req = ClusterManifestRequest { since, limit };
        let body = serde_json::to_vec(&req).map_err(|e| ClusterError::Serde(e.to_string()))?;
        let bytes = self
            .post_json_recv(endpoint, "/cluster/v1/manifest", body)
            .await?;
        serde_json::from_slice(&bytes).map_err(|e| ClusterError::Serde(e.to_string()))
    }

    /// Asks a peer whether it holds no object of `bucket`
    /// (`POST /cluster/v1/bucket-empty`, decision H14). A peer that predates
    /// the route fails with [`ClusterError::is_unknown_route`].
    pub async fn bucket_is_empty(
        &self,
        endpoint: &str,
        bucket: &str,
    ) -> Result<bool, ClusterError> {
        let req = ClusterBucketEmptyRequest { bucket: bucket.to_string() };
        let body = serde_json::to_vec(&req).map_err(|e| ClusterError::Serde(e.to_string()))?;
        let bytes = self
            .post_json_recv(endpoint, "/cluster/v1/bucket-empty", body)
            .await?;
        serde_json::from_slice::<ClusterBucketEmpty>(&bytes)
            .map(|r| r.empty)
            .map_err(|e| ClusterError::Serde(e.to_string()))
    }

    /// Pulls a peer's full control-plane snapshot (`GET
    /// /cluster/v1/control-snapshot`) for the reconcile pass to merge.
    pub async fn fetch_control_snapshot(
        &self,
        endpoint: &str,
    ) -> Result<ControlSnapshot, ClusterError> {
        let bytes = self
            .get_recv(endpoint, "/cluster/v1/control-snapshot")
            .await?;
        serde_json::from_slice(&bytes).map_err(|e| ClusterError::Serde(e.to_string()))
    }

    /// Probes a peer's authenticated ping (`GET /cluster/v1/ping`) with a fresh
    /// challenge nonce (decision H12). The nonce travels in the signed
    /// [`CLUSTER_PING_NONCE_HEADER`]; the caller verifies the returned
    /// `nonce_mac` against the same nonce to authenticate the peer. Non-2xx
    /// statuses surface as [`ClusterError::Http`] so the membership manager can
    /// distinguish a legacy peer (404), a secret mismatch (403), and itself
    /// (409, the loop-prevention answer to our own source header).
    pub async fn ping(
        &self,
        endpoint: &str,
        nonce: &str,
    ) -> Result<ClusterPingResponse, ClusterError> {
        let (url, host, uri_path) = cluster_target(endpoint, "/cluster/v1/ping")?;
        let datetime = now_iso8601();
        let mut headers = base_signed_headers(&host, &datetime, None, None, &self.node_id);
        headers.push((CLUSTER_PING_NONCE_HEADER.to_string(), nonce.to_string()));
        let auth = self.sign("GET", &uri_path, &headers, &datetime);

        let mut hmap = HeaderMap::new();
        push_signed_headers(&mut hmap, &headers, &auth);

        let resp = self
            .http
            .get(&url)
            .headers(hmap)
            .send()
            .await
            .map_err(|e| ClusterError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let body = resp.text().await.unwrap_or_default();
            return Err(ClusterError::Http { status, body });
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| ClusterError::Network(e.to_string()))?;
        serde_json::from_slice(&bytes).map_err(|e| ClusterError::Serde(e.to_string()))
    }

    /// Streams a blob's raw bytes + sidecar to a peer (`PUT /cluster/v1/blob/{id}`),
    /// stored verbatim under the same `blob_id`. For composite blobs (which have
    /// no physical file) pass an empty `body`; the peer writes only the sidecar.
    ///
    /// The sidecar travels as the signed [`CLUSTER_SIDECAR_HEADER`] (base64 JSON)
    /// so the body stays a pure byte stream and the wrapped DEK an encrypted
    /// sidecar carries cannot be tampered with in transit.
    pub async fn send_blob(
        &self,
        endpoint: &str,
        blob_id: &BlobId,
        sidecar: &SidecarMeta,
        body: ByteStream,
    ) -> Result<(), ClusterError> {
        let sidecar_json =
            serde_json::to_vec(sidecar).map_err(|e| ClusterError::Serde(e.to_string()))?;
        let sidecar_b64 = BASE64.encode(&sidecar_json);

        let path = format!("/cluster/v1/blob/{}", blob_id.0);
        let (url, host, uri_path) = cluster_target(endpoint, &path)?;
        let datetime = now_iso8601();

        // content-length is deliberately NOT signed: the body streams with
        // chunked transfer-encoding (unknown length), so signing a length we
        // cannot honor on the wire would break the signature.
        let mut headers = base_signed_headers(&host, &datetime, None, None, &self.node_id);
        headers.push((CLUSTER_SIDECAR_HEADER.to_string(), sidecar_b64));
        let auth = self.sign("PUT", &uri_path, &headers, &datetime);

        let mut hmap = HeaderMap::new();
        push_signed_headers(&mut hmap, &headers, &auth);

        let request = self
            .http
            .put(&url)
            .headers(hmap)
            .body(Body::wrap_stream(body));
        let resp = self
            .send("cluster.send_blob", request)
            .await
            .map_err(|e| ClusterError::Network(e.to_string()))?;
        Self::check(resp).await
    }

    /// Fetches a blob's raw bytes + sidecar from a peer (`GET /cluster/v1/blob/{id}`),
    /// for read-repair. Returns the sidecar (decoded from the signed response
    /// header) and the streaming body (empty for composite blobs). A 404 (peer
    /// does not have the blob) surfaces as [`ClusterError::Http`] so the caller
    /// can try the next peer.
    pub async fn fetch_blob(
        &self,
        endpoint: &str,
        blob_id: &BlobId,
    ) -> Result<(SidecarMeta, ByteStream), ClusterError> {
        let path = format!("/cluster/v1/blob/{}", blob_id.0);
        let (url, host, uri_path) = cluster_target(endpoint, &path)?;
        let datetime = now_iso8601();
        let headers = base_signed_headers(&host, &datetime, None, None, &self.node_id);
        let auth = self.sign("GET", &uri_path, &headers, &datetime);

        let mut hmap = HeaderMap::new();
        push_signed_headers(&mut hmap, &headers, &auth);

        let request = self
            .http
            .get(&url)
            .headers(hmap);
        let resp = self
            .send("cluster.fetch_blob", request)
            .await
            .map_err(|e| ClusterError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let body = resp.text().await.unwrap_or_default();
            return Err(ClusterError::Http { status, body });
        }

        // Decode the sidecar from the signed response header (owned before the
        // body is consumed into a stream).
        let sidecar_b64 = resp
            .headers()
            .get(CLUSTER_SIDECAR_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .ok_or_else(|| ClusterError::Serde("missing sidecar header in response".to_string()))?;
        let sidecar_json = BASE64
            .decode(sidecar_b64)
            .map_err(|e| ClusterError::Serde(format!("sidecar base64: {e}")))?;
        let sidecar: SidecarMeta = serde_json::from_slice(&sidecar_json)
            .map_err(|e| ClusterError::Serde(format!("sidecar json: {e}")))?;

        let stream: ByteStream = Box::pin(
            resp.bytes_stream()
                .map_err(|e| std::io::Error::other(e)),
        );
        Ok((sidecar, stream))
    }

    /// Proxies a node-local admin query to a peer's `/cluster/v1/admin/*`
    /// receive route (per-node admin views, decision H9): POSTs the JSON-encoded filter
    /// and returns the peer's page bytes. Same transport discipline as the
    /// manifest pull — the filter travels in the body, never in a signed
    /// query string.
    pub async fn admin_query(
        &self,
        endpoint: &str,
        path: &str,
        body: Vec<u8>,
    ) -> Result<Vec<u8>, ClusterError> {
        debug_assert!(
            path.starts_with("/cluster/v1/admin/"),
            "admin_query is only for the admin proxy routes"
        );
        self.post_json_recv(endpoint, path, body).await
    }

    /// Signs and sends a JSON body via POST to a fixed cluster path, returning
    /// the raw `reqwest::Response` for the caller to interpret.
    async fn send_post(
        &self,
        endpoint: &str,
        path: &str,
        body: Vec<u8>,
    ) -> Result<reqwest::Response, ClusterError> {
        let (url, host, uri_path) = cluster_target(endpoint, path)?;
        let datetime = now_iso8601();
        let headers = base_signed_headers(&host, &datetime, None, None, &self.node_id);
        let auth = self.sign("POST", &uri_path, &headers, &datetime);

        let mut hmap = HeaderMap::new();
        push_signed_headers(&mut hmap, &headers, &auth);

        let request = self.http.post(&url).headers(hmap).body(Body::from(body));
        self.send("cluster.post", request)
            .await
            .map_err(|e| ClusterError::Network(e.to_string()))
    }

    /// Signs and sends a JSON body via POST, discarding the response body
    /// (fire-and-forget ops: object/version-delete/control-plane fan-out).
    async fn post_json(
        &self,
        endpoint: &str,
        path: &str,
        body: Vec<u8>,
    ) -> Result<(), ClusterError> {
        let resp = self.send_post(endpoint, path, body).await?;
        Self::check(resp).await
    }

    /// Signs and sends a JSON body via POST, returning the response body bytes
    /// on success (request/response ops: the manifest pull).
    async fn post_json_recv(
        &self,
        endpoint: &str,
        path: &str,
        body: Vec<u8>,
    ) -> Result<Vec<u8>, ClusterError> {
        let resp = self.send_post(endpoint, path, body).await?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let body = resp.text().await.unwrap_or_default();
            return Err(ClusterError::Http { status, body });
        }
        resp.bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| ClusterError::Network(e.to_string()))
    }

    /// Signs and sends a GET to a fixed cluster path, returning the response
    /// body bytes on success (read pulls: the control snapshot).
    async fn get_recv(&self, endpoint: &str, path: &str) -> Result<Vec<u8>, ClusterError> {
        let (url, host, uri_path) = cluster_target(endpoint, path)?;
        let datetime = now_iso8601();
        let headers = base_signed_headers(&host, &datetime, None, None, &self.node_id);
        let auth = self.sign("GET", &uri_path, &headers, &datetime);

        let mut hmap = HeaderMap::new();
        push_signed_headers(&mut hmap, &headers, &auth);

        let request = self
            .http
            .get(&url)
            .headers(hmap);
        let resp = self
            .send("cluster.get", request)
            .await
            .map_err(|e| ClusterError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let body = resp.text().await.unwrap_or_default();
            return Err(ClusterError::Http { status, body });
        }
        resp.bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| ClusterError::Network(e.to_string()))
    }

    /// Sends a request, in a client span when it serves a traced request. The
    /// `traceparent` header is not signed: a peer that does not know it, or an
    /// earlier version, ignores it.
    async fn send(
        &self,
        name: &'static str,
        request: reqwest::RequestBuilder,
    ) -> reqwest::Result<reqwest::Response> {
        let Some(tracer) = &self.tracer else {
            return request.send().await;
        };
        let Some(cx) = child_span(tracer, name, SpanKind::Client) else {
            return request.send().await;
        };
        let mut headers = HeaderMap::new();
        TraceContextPropagator::new().inject_context(&cx, &mut HeaderInjector(&mut headers));
        let result = request.headers(headers).send().await;
        let span = cx.span();
        match &result {
            Ok(response) => span.set_attribute(KeyValue::new(
                "http.response.status_code",
                i64::from(response.status().as_u16()),
            )),
            Err(_) => span.set_status(Status::error("failed")),
        }
        span.end();
        result
    }

    /// Computes the SigV4 `Authorization` header for the cluster credential.
    fn sign(
        &self,
        method: &str,
        uri_path: &str,
        headers: &[(String, String)],
        datetime: &str,
    ) -> String {
        sign_outbound_request(&SignOutboundInput {
            method,
            uri_path,
            query_string: "",
            headers,
            payload_hash: "UNSIGNED-PAYLOAD",
            access_key_id: CLUSTER_ACCESS_KEY,
            secret_access_key: &self.secret,
            region: CLUSTER_REGION,
            service: "s3",
            request_datetime: datetime,
        })
    }

    /// Maps a non-2xx response to a [`ClusterError::Http`].
    async fn check(resp: reqwest::Response) -> Result<(), ClusterError> {
        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            Ok(())
        } else {
            let body = resp.text().await.unwrap_or_default();
            Err(ClusterError::Http { status, body })
        }
    }
}

/// [`arca_core::cluster::ClusterAdminProxy`] over the cluster transport
/// (per-node admin views, decision H9). `arca-proto` consumes the trait object because it
/// cannot see [`ClusterClient`] — the same dependency rationale as
/// `RawBlobOps`.
pub struct ClusterAdminProxyImpl {
    client: ClusterClient,
}

impl ClusterAdminProxyImpl {
    pub fn new(client: ClusterClient) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl arca_core::cluster::ClusterAdminProxy for ClusterAdminProxyImpl {
    async fn admin_query(
        &self,
        endpoint: &str,
        path: &str,
        body: Vec<u8>,
    ) -> Result<Vec<u8>, arca_core::cluster::ClusterProxyError> {
        self.client
            .admin_query(endpoint, path, body)
            .await
            .map_err(|e| match e {
                ClusterError::Http { status, body } => {
                    arca_core::cluster::ClusterProxyError::Http { status, body }
                }
                other => arca_core::cluster::ClusterProxyError::Unreachable(other.to_string()),
            })
    }
}

/// Builds `(url, host, uri_path)` for a fixed cluster path against a peer base
/// URL (e.g. `https://10.0.0.2:9000`). Cluster paths are fixed ASCII (blob ids
/// are UUIDs), so no percent-encoding is needed — the signed `uri_path` is
/// byte-identical to what reqwest puts on the wire.
fn cluster_target(
    endpoint: &str,
    path: &str,
) -> Result<(String, String, String), ClusterError> {
    let parsed = reqwest::Url::parse(endpoint).map_err(|e| ClusterError::BadUrl(e.to_string()))?;
    let scheme = parsed.scheme();
    let host_segment = parsed
        .host_str()
        .ok_or_else(|| ClusterError::BadUrl("endpoint has no host".to_string()))?;
    let port_segment = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    let host = format!("{host_segment}{port_segment}");
    let base_path = parsed.path().trim_end_matches('/');
    let uri_path = format!("{base_path}{path}");
    let url = format!("{scheme}://{host}{uri_path}");
    Ok((url, host, uri_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_target_builds_url_host_path() {
        let (url, host, path) =
            cluster_target("https://10.0.0.2:9000", "/cluster/v1/object").unwrap();
        assert_eq!(host, "10.0.0.2:9000");
        assert_eq!(path, "/cluster/v1/object");
        assert_eq!(url, "https://10.0.0.2:9000/cluster/v1/object");
    }

    #[test]
    fn cluster_target_blob_path() {
        let (url, host, path) = cluster_target(
            "http://arca-2:9000/",
            "/cluster/v1/blob/550e8400-e29b-41d4-a716-446655440000",
        )
        .unwrap();
        assert_eq!(host, "arca-2:9000");
        assert_eq!(path, "/cluster/v1/blob/550e8400-e29b-41d4-a716-446655440000");
        assert_eq!(
            url,
            "http://arca-2:9000/cluster/v1/blob/550e8400-e29b-41d4-a716-446655440000"
        );
    }

    #[test]
    fn cluster_target_rejects_invalid() {
        assert!(cluster_target("not-a-url", "/cluster/v1/object").is_err());
    }

    /// The signature this client produces must verify under the SAME secret on
    /// the receiving side (what the `cluster_auth` middleware does). This pins
    /// the client↔server SigV4 agreement (region, service, signed headers).
    #[test]
    fn signature_verifies_with_shared_secret() {
        let client = ClusterClient::new("node-a", "supersecret", Duration::from_secs(5), None).unwrap();
        let (_url, host, uri_path) =
            cluster_target("http://node-b:9000", "/cluster/v1/object").unwrap();
        let datetime = "20260531T120000Z".to_string();
        let headers = base_signed_headers(&host, &datetime, None, None, &client.node_id);
        let auth = client.sign("POST", &uri_path, &headers, &datetime);

        let parsed = arca_auth::parse_authorization(&auth).unwrap();
        assert_eq!(parsed.access_key_id, CLUSTER_ACCESS_KEY);
        assert_eq!(parsed.region, CLUSTER_REGION);

        let input = arca_auth::VerifyInput {
            method: "POST",
            uri_path: &uri_path,
            query_string: "",
            headers: &headers,
            payload_hash: "UNSIGNED-PAYLOAD",
            auth: &parsed,
            secret_access_key: "supersecret",
            request_datetime: &datetime,
        };
        assert!(arca_auth::verify_request(&input).is_ok());
    }

    /// A different secret must NOT verify — the shared secret is the only thing
    /// authorizing an inter-node request.
    #[test]
    fn signature_rejected_with_wrong_secret() {
        let client = ClusterClient::new("node-a", "supersecret", Duration::from_secs(5), None).unwrap();
        let (_url, host, uri_path) =
            cluster_target("http://node-b:9000", "/cluster/v1/object").unwrap();
        let datetime = "20260531T120000Z".to_string();
        let headers = base_signed_headers(&host, &datetime, None, None, &client.node_id);
        let auth = client.sign("POST", &uri_path, &headers, &datetime);

        let parsed = arca_auth::parse_authorization(&auth).unwrap();
        let input = arca_auth::VerifyInput {
            method: "POST",
            uri_path: &uri_path,
            query_string: "",
            headers: &headers,
            payload_hash: "UNSIGNED-PAYLOAD",
            auth: &parsed,
            secret_access_key: "WRONG-secret",
            request_datetime: &datetime,
        };
        assert!(arca_auth::verify_request(&input).is_err());
    }

    /// The blob PUT signs the sidecar header, so it appears in SignedHeaders and
    /// verifies; a tampered sidecar value then breaks verification.
    #[test]
    fn blob_sidecar_header_is_signed() {
        let client = ClusterClient::new("node-a", "s3cr3t", Duration::from_secs(5), None).unwrap();
        let (_url, host, uri_path) = cluster_target(
            "http://node-b:9000",
            "/cluster/v1/blob/550e8400-e29b-41d4-a716-446655440000",
        )
        .unwrap();
        let datetime = "20260531T120000Z".to_string();
        let mut headers = base_signed_headers(&host, &datetime, None, None, &client.node_id);
        headers.push((CLUSTER_SIDECAR_HEADER.to_string(), "eyJhIjoxfQ==".to_string()));
        let auth = client.sign("PUT", &uri_path, &headers, &datetime);

        let parsed = arca_auth::parse_authorization(&auth).unwrap();
        assert!(parsed
            .signed_headers
            .iter()
            .any(|h| h == CLUSTER_SIDECAR_HEADER));

        // Genuine headers verify.
        let ok = arca_auth::VerifyInput {
            method: "PUT",
            uri_path: &uri_path,
            query_string: "",
            headers: &headers,
            payload_hash: "UNSIGNED-PAYLOAD",
            auth: &parsed,
            secret_access_key: "s3cr3t",
            request_datetime: &datetime,
        };
        assert!(arca_auth::verify_request(&ok).is_ok());

        // Tampered sidecar value breaks the signature.
        let mut tampered = headers.clone();
        for (k, v) in tampered.iter_mut() {
            if k == CLUSTER_SIDECAR_HEADER {
                *v = "dGFtcGVyZWQ=".to_string();
            }
        }
        let bad = arca_auth::VerifyInput {
            method: "PUT",
            uri_path: &uri_path,
            query_string: "",
            headers: &tampered,
            payload_hash: "UNSIGNED-PAYLOAD",
            auth: &parsed,
            secret_access_key: "s3cr3t",
            request_datetime: &datetime,
        };
        assert!(arca_auth::verify_request(&bad).is_err());
    }

    /// Answers one request with 200 and returns its head.
    async fn capture_request(listener: tokio::net::TcpListener) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            let mut chunk = [0; 1024];
            let n = socket.read(&mut chunk).await.unwrap();
            head.extend_from_slice(&chunk[..n]);
        }
        socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}").await.unwrap();
        String::from_utf8_lossy(&head).to_lowercase()
    }

    #[tokio::test]
    async fn traceparent_is_sent_only_for_a_traced_request() {
        use opentelemetry::trace::{FutureExt, Tracer, TracerProvider};
        use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};

        let exporter = InMemorySpanExporter::default();
        let provider =
            SdkTracerProvider::builder().with_simple_exporter(exporter.clone()).build();
        let tracer = provider.tracer("test");
        let request = opentelemetry::Context::new().with_span(tracer.start("request"));

        for (tracer, context, traced) in [
            (Some(tracer.clone()), request.clone(), true),
            // A background worker, and traces turned off.
            (Some(tracer.clone()), opentelemetry::Context::new(), false),
            (None, request.clone(), false),
        ] {
            let client = ClusterClient::new("node-a", "s3cr3t", Duration::from_secs(5), None)
                .unwrap()
                .with_tracer(tracer);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let (head, answer) = tokio::join!(
                capture_request(listener),
                FutureExt::with_context(
                    client.get_recv(&endpoint, "/cluster/v1/control-snapshot"),
                    context,
                ),
            );
            answer.unwrap();
            if !traced {
                assert!(!head.contains("traceparent"), "{head}");
                continue;
            }
            // The peer's span hangs from the client span, not from the request.
            let spans = exporter.get_finished_spans().unwrap();
            let [span] = &spans[..] else { panic!("{spans:?}") };
            assert_eq!(span.name, "cluster.get");
            assert_eq!(span.parent_span_id, request.span().span_context().span_id());
            let expected = format!(
                "traceparent: 00-{}-{}-01",
                span.span_context.trace_id(),
                span.span_context.span_id()
            );
            assert!(head.contains(&expected), "{expected} not in {head}");
            // Unsigned, so an earlier version accepts the request.
            let signed = head.lines().find(|l| l.contains("signedheaders")).unwrap();
            assert!(!signed.contains("traceparent"));
        }
        assert_eq!(exporter.get_finished_spans().unwrap().len(), 1);
    }
}

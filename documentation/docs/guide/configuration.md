# Configuration

## Overview

Arca follows a MinIO-like configuration model:

- **Config file** — static server settings (bind address, storage paths, logging). Set once at deploy time, rarely changes.
- **Database** — dynamic runtime data (credentials, users, grants). Managed via [CLI commands](cli.md).

The default config file is `config/default.toml` in the repository, and `deploy/config/arca.toml` is a fully commented sample. At runtime, the binary looks for `/etc/arca/config.toml` by default (override with `--config-path`).

This page is the reference for every setting of the config file, every environment variable and every console-managed setting. Only `[server]` and `[storage]` are required; every other section is optional and every setting has a default unless marked *(required)*. Unknown keys are ignored, so a misspelled key silently keeps its default: check the startup log after a change.

## Config File

### Server

| Setting | Default | Description |
|---------|---------|-------------|
| `server.bind` | `0.0.0.0` | Address to listen on |
| `server.port` | `9000` | Port to listen on |
| `server.domain` | *(none)* | Base domain for virtual-hosted-style requests (e.g. `s3.example.com`). When set, requests to `bucket.s3.example.com` are rewritten to path-style `/{bucket}/...`. Leave unset to use path-style only. |
| `server.region` | *(console-managed, `us-east-1`)* | S3 region returned by `GetBucketLocation` and `HeadBucket` and used for presigned URLs. When set here it is locked in the console; otherwise it is a [console-managed setting](#console-managed-settings). |
| `server.log_level` | `info` | Startup log filter, in `tracing` syntax (`debug`, `info,arca_auth=debug`). `ARCA_LOG` overrides it, and a level saved from the console overrides both (see [Log level](#log-level)). |

### Storage

| Setting | Default | Description |
|---------|---------|-------------|
| `storage.data_dir` | `/data` | Root directory for SQLite database (`arca.db`) and blob storage (`blobs/` subdirectory). With PostgreSQL the blobs still live here. |
| `storage.metadata_backend` | `sqlite` | Metadata backend: `sqlite` or `postgres`. Left at `sqlite`, the presence of a `[storage.postgres]` section selects PostgreSQL. |
| `storage.postgres.connection_string` | *(required for postgres)* | `postgresql://user:password@host:port/database`, percent-encode special characters in the password. The connection is never encrypted (TD-060), see the [PostgreSQL guide](postgresql.md). |
| `storage.postgres.max_connections` | `20` | Size limit of the PostgreSQL connection pool, per node. |
| `storage.blob_prefix_depth` | `2` | Number of 2-char prefix directory levels for blob file sharding (1–4). Higher values spread files across more directories, reducing files-per-directory at the cost of deeper paths. See [blob storage](#blob-storage) below. |
| `storage.fsync` | `true` | Make every acknowledged write survive a power loss or kernel crash: blob data, sidecars and new shard directories are fsynced and SQLite commits with `synchronous=FULL`. `false` skips the fsyncs (SQLite `NORMAL`): faster on slow disks, but objects acknowledged shortly before a power loss can be lost or truncated (writes stay atomic). Applies to the live server only, the offline tools are always durable. See [durability](#durability-fsync) below. |
| `storage.blob_gc_enabled` | `false` | Enable the opt-in single-node background worker that periodically reclaims orphaned blob files (see [`arca gc`](cli.md#arca-gc)). Ignored under clustering, where the anti-entropy worker reclaims orphans. On very large stores, prefer cron-ing `arca gc` so the full-store scan runs outside the serving process. |
| `storage.blob_gc_interval_seconds` | `3600` | How often the blob GC worker runs (when enabled). |
| `storage.blob_gc_grace_seconds` | `86400` | Protect blobs written within this many seconds from reclamation. Must exceed the longest in-flight upload (a blob file exists on disk before its object row is committed). |

### TLS

| Setting | Default | Description |
|---------|---------|-------------|
| `server.tls.cert_dir` | *(none)* | Base directory for certificates. Enables auto-detection or relative path resolution. |
| `server.tls.cert_file` | *(none)* | Certificate chain PEM file (relative to `cert_dir`, or absolute). |
| `server.tls.key_file` | *(none)* | Private key PEM file (relative to `cert_dir`, or absolute). |
| `server.tls.ca_file` | *(none)* | Client CA certificate for mTLS (relative to `cert_dir`, or absolute). Mutually exclusive with `[cluster.tls]` on an enabled cluster: the listener can enforce only one client-certificate policy, so the server refuses to start with both. |

When `[server.tls]` is present, the server listens on HTTPS. See the [TLS guide](tls.md) for details on the three configuration scenarios (auto-detect, relative paths, absolute paths).

### Encryption

| Setting | Default | Description |
|---------|---------|-------------|
| `encryption.enabled` | `false` | Enable server-side encryption (AES-256-GCM) for new objects. |
| `encryption.master_key` | *(none)* | Base64-encoded 256-bit master key. Generate with `arca encryption generate-key`. Mutually exclusive with `[encryption.kms]`. |
| `encryption.previous_master_key` | *(none)* | Previous master key for key rotation. Used to read objects encrypted with the old key. |

When `[encryption]` is present and `enabled = true`, all new objects are encrypted at rest. Existing unencrypted objects remain readable. See the [Encryption guide](encryption.md) for details.

### KMS (Vault/OpenBAO)

| Setting | Default | Description |
|---------|---------|-------------|
| `encryption.kms.endpoint` | *(required)* | Vault/OpenBAO endpoint URL. |
| `encryption.kms.auth_method` | *(required)* | `"token"` or `"approle"`. |
| `encryption.kms.token` | *(none)* | Vault token (required for `token` auth). |
| `encryption.kms.role_id` | *(none)* | AppRole role ID (required for `approle` auth). |
| `encryption.kms.secret_id` | *(none)* | AppRole secret ID (required for `approle` auth). |
| `encryption.kms.secret_path` | `secret/arca/master-key` | KV v2 secret path. Auto-normalized. |
| `encryption.kms.secret_field` | `key` | Field containing the base64 key. |
| `encryption.kms.tls_skip_verify` | `false` | Skip TLS verification (dev only). |
| `encryption.kms.ca_file` | *(none)* | CA certificate for Vault TLS. |

When `[encryption.kms]` is present, the master key is fetched from Vault/OpenBAO at startup. See the [Encryption guide](encryption.md#kms-integration-vaultopenbao) for details.

See [PostgreSQL Metadata Backend](postgresql.md) for requirements, the TLS limitation, migration from SQLite and backups.

### Compression

Compression is **per-bucket and console-managed** — it has no TOML configuration. The blob layer always wraps writes with the compression engine, which only activates on buckets that have been opted in via the console (or the `PUT /{bucket}?compression` S3 subresource). See the [Compression guide](compression.md) for the full workflow and XML schema.

### Request Limits

| Setting | Default | Description |
|---------|---------|-------------|
| `server.limits.max_body_size` | `5000000000` (5 GB) | Maximum request body size in bytes. Set to `0` for unlimited. Requests exceeding this return `EntityTooLarge` (400). |
| `server.limits.max_header_count` | `100` | Maximum number of HTTP headers per request. |
| `server.limits.max_metadata_size` | `2048` (2 KB) | Maximum total size of user metadata (`x-amz-meta-*` headers) in bytes. Matches S3's 2 KB limit. |
| `server.limits.drain_timeout_seconds` | `30` | Seconds to wait during graceful shutdown before closing connections (then idle connections close at once and running requests get 10 more seconds, see [Graceful Shutdown](../operations/deployment.md#graceful-shutdown)). During this window, `/admin/health` returns 503 so load balancers stop routing. |

### Rate Limiting

| Setting | Default | Description |
|---------|---------|-------------|
| `server.limits.rate_limit_per_second` | `0` (disabled) | Maximum S3 requests per second per credential. Uses GCRA algorithm. `0` disables per-credential rate limiting. |
| `server.limits.rate_limit_burst` | `0` | Burst capacity per credential. Must be ≥ `rate_limit_per_second`. |
| `server.limits.rate_limit_per_ip_per_second` | `0` (disabled) | Maximum requests per second per client IP: the first `X-Forwarded-For` entry when the request has one, else the address of the TCP peer. The header is trusted from any client, so a client that reaches Arca directly can evade the limit with it (TD-055). `0` disables per-IP rate limiting. |
| `server.limits.rate_limit_per_ip_burst` | `0` | Burst capacity per IP. Must be ≥ `rate_limit_per_ip_per_second`. |

When a rate limit is exceeded, the server returns HTTP 503 with S3 error code `SlowDown` and a `Retry-After: 1` header. Rate limiting is disabled by default, enable it for production deployments exposed to the internet.

### Runtime

| Setting | Default | Description |
|---------|---------|-------------|
| `server.runtime.worker_threads` | `0` (= `num_cpus`) | Number of tokio worker threads. Set explicitly when pinning to a CPU subset (e.g., container with `cpus=4`). |
| `server.runtime.max_blocking_threads` | `0` (= tokio's default, 512) | Upper bound on tokio's blocking thread pool, which grows on demand up to it. Every file operation (`tokio::fs`) and the AEAD chunk encryption of a PUT run there. |

Leave `max_blocking_threads` at its default unless you have measured a reason to change it: a low cap (for example `num_cpus`) limits how many file operations can run at once, so concurrent small GETs and PUTs queue behind each other.

### HTTP/2

| Setting | Default | Description |
|---------|---------|-------------|
| `server.http.h2_max_concurrent_streams` | `200` | `SETTINGS_MAX_CONCURRENT_STREAMS` advertised to clients. Caps in-flight streams per HTTP/2 connection. |
| `server.http.h2_keep_alive_interval_sec` | `30` | HTTP/2 keep-alive ping interval. |
| `server.http.h2_keep_alive_timeout_sec` | `20` | HTTP/2 keep-alive ping timeout. |
| `server.http.h2_initial_stream_window` | `2097152` (2 MiB) | Initial per-stream window size. |
| `server.http.h2_initial_connection_window` | `8388608` (8 MiB) | Initial connection window size. |

These tunables apply to the TLS server. The plain HTTP server uses hyper's defaults; tuning is only required under heavy fan-out (parallel multipart uploads from PBM-style backup tools).

### Metadata Cache

| Setting | Default | Description |
|---------|---------|-------------|
| `server.cache.enabled` | `true` | Enable the in-memory LRU metadata cache. Caches bucket existence and object HEAD results to reduce SQLite queries under load. |
| `server.cache.bucket_cache_size` | `1000` | Maximum number of cached bucket entries. |
| `server.cache.bucket_cache_ttl_seconds` | `60` | Time-to-live for bucket cache entries. |
| `server.cache.object_cache_size` | `10000` | Maximum number of cached object metadata entries. |
| `server.cache.object_cache_ttl_seconds` | `30` | Time-to-live for object cache entries. |

The cache is transparent to clients: write operations (create/delete bucket, put/delete object) invalidate the corresponding cache entry immediately. TTL provides an additional safety net for eventual consistency.

### Monitoring

| Setting | Default | Description |
|---------|---------|-------------|
| `monitoring.audit.enabled` | `true` | Enable audit logging (every S3/admin operation is recorded). Entries are committed in batches: when 1024 are queued or 1 second after the first one, and at once on graceful shutdown, so a crash can lose up to the last second of entries. |
| `monitoring.audit.retention_days` | *(console-managed)* | Days to retain audit entries. When set in TOML, the value is locked (read-only in console). |
| `monitoring.metrics.enabled` | `true` | Enable Prometheus metrics collection. |
| `monitoring.metrics.retention_days` | *(console-managed)* | Days to retain metrics snapshots. When set in TOML, the value is locked. |
| `monitoring.metrics.interval_seconds` | `60` | How often to snapshot gauge metrics (seconds). |

#### OpenTelemetry export

`[monitoring.otlp]` sends traces, metrics and logs to an OpenTelemetry collector. Without this section, or with every signal off, nothing is added to the request path. See [OpenTelemetry](../operations/monitoring.md#opentelemetry-otlp) for what is exported, the limits and the cost.

| Setting | Default | Description |
|---------|---------|-------------|
| `monitoring.otlp.endpoint` | *(required)* | Base URL of the collector: `http://` or `https://`, usually port 4317 for gRPC and 4318 for HTTP. With `protocol = "http"`, `/v1/<signal>` is appended. |
| `monitoring.otlp.protocol` | `grpc` | `grpc` or `http` (protobuf body). |
| `monitoring.otlp.traces` | `false` | Export a trace for each request. |
| `monitoring.otlp.metrics` | `false` | Export the metrics of `/admin/metrics`. Requires `monitoring.metrics.enabled`. |
| `monitoring.otlp.logs` | `false` | Export the server log, at the current log level. |
| `monitoring.otlp.metrics_interval_seconds` | `60` | How often metrics are exported. |
| `monitoring.otlp.trace_sample_ratio` | `1.0` | Share of the requests to trace, from 0 to 1. |
| `monitoring.otlp.trace_object_keys` | `false` | Record object keys in the traces. |
| `monitoring.otlp.trace_url_template` | *(none)* | URL of a trace in your viewer, with `{trace_id}` in place of the id, for example `https://jaeger.example.com/trace/{trace_id}`. The console links to it from the audit log. |
| `monitoring.otlp.service_name` | `arca` | `service.name` of the exported data. |
| `monitoring.otlp.headers` | *(none)* | Headers sent with every export, for authentication: `headers = { authorization = "Bearer ..." }`. The values never appear in the log or in the Admin API. |
| `monitoring.otlp.ca_file` | *(none)* | PEM file of the private CA that signed the collector's certificate, trusted on top of the public ones. Only with `https://`. |

An invalid value, or an unknown key in this section, stops the startup with an error. A collector that cannot be reached does not. Changes need a restart.

### Lifecycle Worker

| Setting | Default | Description |
|---------|---------|-------------|
| `lifecycle.interval_seconds` | `3600` | How often the background worker evaluates bucket lifecycle rules (expirations, noncurrent-version deletes, stale-multipart aborts), in seconds (≥ 1). When it is absent, the [`lifecycle_evaluation_interval` setting](#console-managed-settings) applies and can be changed without a restart. In a cluster only the [worker leader](ha.md#background-workers-one-leader-for-shared-work-every-node-for-its-own) runs the evaluation. |

### Notifications

The `[notifications]` section only tunes the delivery of [bucket event notifications](connectors.md); notifications work without it.

| Setting | Default | Description |
|---------|---------|-------------|
| `notifications.channel_size` | `10000` | Size of the in-memory queue between the request path and the delivery worker. |
| `notifications.max_retries` | `3` | Delivery attempts after the first one before an event is marked failed. |
| `notifications.retry_base_seconds` | `1` | Base of the exponential retry backoff (`base * 2^attempt`). |
| `notifications.event_retention_days` | *(console-managed, 7)* | Days to keep notification event records, `0` = forever. When set here it is locked in the console. |
| `notifications.webhook_timeout_seconds` | `30` | Webhook HTTP request timeout. |
| `notifications.kafka_timeout_seconds` | `10` | Kafka connector timeout. |
| `notifications.grpc_timeout_seconds` | `10` | gRPC connector timeout. |
| `notifications.smtp_timeout_seconds` | `15` | SMTP connector timeout. |
| `notifications.amqp_timeout_seconds`, `redis_timeout_seconds`, `nats_timeout_seconds`, `mqtt_timeout_seconds`, `postgresql_timeout_seconds`, `mysql_timeout_seconds`, `mongodb_timeout_seconds`, `elasticsearch_timeout_seconds`, `syslog_timeout_seconds` | `5` each | Connection timeout of the other connectors. |

### Replication

The `[replication]` section tunes the [bucket replication](replication.md) worker; replication rules themselves are per bucket.

| Setting | Default | Description |
|---------|---------|-------------|
| `replication.poll_interval_seconds` | `15` | How often the worker reads the journal. |
| `replication.batch_size` | `100` | Journal entries claimed per tick. |
| `replication.max_retries` | `10` | Delivery attempts before an entry is marked failed. |
| `replication.retry_base_seconds` | `5` | Base of the exponential retry backoff, capped at one hour. |
| `replication.request_timeout_seconds` | `60` | Timeout of a request to the destination. |
| `replication.source_endpoint_id` | `arca` | Identifier sent as `x-amz-arca-replication-source`, so a destination that replicates back does not loop. Set a unique, stable value per deployment. |
| `replication.journal_retention_days` | `30` (console-managed) | Days to keep completed journal entries. When the `[replication]` section is present this value is locked in the console, even if left at its default. |
| `replication.journal_max_age_days` | `90` | Days after which any journal entry is purged, whatever its status. |

### Cluster (High Availability)

| Setting | Default | Description |
|---------|---------|-------------|
| `cluster.enabled` | `false` | Enable multi-node clustering. The section must be identical on every node. |
| `cluster.cluster_id` | *(required)* | Logical cluster name; only nodes sharing it form a cluster. |
| `cluster.secret` | *(required)* | Shared secret authenticating inter-node requests. Identical on every node. At least 16 characters, high entropy (`openssl rand -hex 32`); the shipped placeholders are refused at startup. |
| `cluster.secret_previous` | *(none)* | Previous secret, accepted inbound-only during a rotation (set the old value here and the new one in `secret`, rolling restart, then remove). Same strength floor. |
| `cluster.mode` | `quorum` | `quorum` (CP — majority required to write) or `available` (AP — always writable). |
| `cluster.cluster_size` | *(required for quorum)* | Number of nodes; derives the write majority. |
| `cluster.discovery` | `mdns` | Peer discovery: `mdns` (LAN), `static` (seed list), or `dns` (resolve a name to all peers). |
| `cluster.seeds` | *(required for static)* | Peer endpoints, e.g. `["10.0.0.11:9000", ...]`. Identical on every node; a node ignores its own entry. |
| `cluster.dns_name` | *(required for dns)* | DNS name resolving to all peers (e.g. a Kubernetes headless Service). |
| `cluster.advertise_addr` | *(auto)* | Host/IP advertised to peers. Set behind NAT or with multiple interfaces. |
| `cluster.advertise_port` | `server.port` | Port peers use to reach this node. Set only when it differs from the bind port. |
| `cluster.health_interval_seconds` | `5` | Interval between peer probes (the authenticated challenge-response ping). |
| `cluster.anti_entropy_interval_seconds` | `30` | Interval between anti-entropy reconciliation passes. |
| `cluster.request_timeout_seconds` | `10` | Inter-node HTTP request timeout. |
| `cluster.tombstone_grace_days` | `7` | How long a delete tombstone is kept for convergence. MUST exceed the longest expected node downtime. |
| `cluster.tombstone_grace_seconds` | unset | Advanced seconds-granularity override of `tombstone_grace_days` (≥ 1), for tests and demos that must observe tombstone GC within seconds. Production deployments size the grace in days. |
| `cluster.peer_prune_days` | `tombstone_grace_days` | Evict a peer from membership after it has been unreachable this long (≥ 1). While remembered, an absent peer blocks tombstone GC; once pruned, a return beyond the grace risks resurrecting deleted data. |
| `cluster.blob_repair_budget` | `100` | Maximum blob fetches per anti-entropy tick by the proactive blob-repair sweep (≥ 1). An unfinished sweep resumes on the next tick, so a large repair backlog drains steadily without monopolizing the worker. |
| `cluster.tls.ca_file` | *(required over HTTPS)* | Cluster CA certificate (PEM), identical on every node. The whole `[cluster.tls]` section is REQUIRED when `[server.tls]` is enabled (verified mutual TLS between nodes — no insecure fallback) and rejected when it is not. Mutually exclusive with `server.tls.ca_file` (global client mTLS): set one or the other. Mint the material with `arca tls generate-cluster`. |
| `cluster.tls.cert_file` | *(with `ca_file`)* | This node's certificate (PEM), signed by the cluster CA. Presented to peers as the client identity; `/cluster/v1/*` refuses requests without one. |
| `cluster.tls.key_file` | *(with `ca_file`)* | This node's private key (PEM). |

When `[cluster]` is enabled, every node holds the full dataset and replicates writes in real time; lagging nodes self-heal via anti-entropy. For an encrypted cluster, set the **same** master key (or KMS) on every node. See the [High Availability guide](ha.md) for the full design, deployment, and operations, including [inter-node transport security](ha.md#inter-node-transport-security-tls-mutual-tls) and the [secret rotation runbook](ha.md#rotating-the-cluster-secret).

### Example

```toml
[server]
bind = "0.0.0.0"
port = 9000
# domain = "s3.example.com"  # optional, enables virtual-hosted-style requests
# region = "eu-west-1"        # optional, locks the region (default: console-managed, us-east-1)

# [server.tls]               # optional, enables HTTPS
# cert_dir = "/etc/arca/certs"
# cert_file = "arca-server.crt"
# key_file = "arca-server.key"

# [server.limits]             # optional, all have sane defaults
# max_body_size = 5000000000  # 5 GB (S3 single PutObject limit)
# rate_limit_per_second = 100 # per-credential, 0 = disabled
# rate_limit_burst = 200
# drain_timeout_seconds = 30

# [server.cache]              # optional, enabled by default
# enabled = true
# bucket_cache_size = 1000
# object_cache_size = 10000

# [server.runtime]            # optional
# worker_threads = 0           # 0 = num_cpus
# max_blocking_threads = 0     # 0 = tokio's default (512)

# [server.http]               # optional, defaults shown
# h2_max_concurrent_streams = 200

[storage]
data_dir = "/data"
# blob_prefix_depth = 2  # optional, default is 2
# fsync = true           # optional, default is true (see Durability below)

# [storage.postgres]          # optional, PostgreSQL instead of SQLite
# connection_string = "postgresql://arca:change-me@db:5432/arca"
# max_connections = 20

# [encryption]               # optional, enables SSE-S3
# enabled = true
# master_key = "base64..."   # generate with: arca encryption generate-key

# Alternative: fetch master key from Vault/OpenBAO
# [encryption.kms]
# endpoint = "http://vault:8200"
# auth_method = "token"
# token = "s.my-vault-token"
```

### Blob Storage

Object data is stored as blob files under `{data_dir}/blobs/`, sharded into a hierarchy of 2-character prefix directories derived from the blob UUID. The `blob_prefix_depth` setting controls how many levels of prefix directories are used.

With depth=2 (default), a blob with UUID `550e8400-e29b-41d4-a716-446655440000` is stored at:

```
blobs/55/0e/550e8400-e29b-41d4-a716-446655440000
```

Each blob has a `.meta` sidecar file containing JSON metadata for disaster recovery.

| Depth | Leaf directories | Files/dir (at 100M objects) |
|-------|-----------------|---------------------------|
| 1     | 256             | ~390,000                  |
| 2     | 65,536          | ~1,525                    |
| 3     | 16.7M           | ~6                        |

The default depth of 2 works well for most deployments. Increase to 3 for very large installations (tens of millions of objects) where filesystem performance degrades with many files per directory.

### Durability (fsync)

With `fsync = true` (the default) a `200 OK` means the object survives a power loss: before answering, Arca fsyncs the blob data, writes the sidecar atomically (temp file, fsync, rename, directory fsync, which also persists the blob's own directory entry) and commits the metadata row with SQLite `synchronous=FULL`. With PostgreSQL the database side follows PostgreSQL's own `synchronous_commit` instead.

The price depends on how fast the disk completes a synchronous write. Measured with warp, PUT throughput against `fsync = false`:

| Disk (synchronous 4 KiB write) | 1 KiB, 1 client | 1 KiB, 16 clients | 1 MiB, 16 clients | 512 MiB |
|---|---|---|---|---|
| Local NVMe (0.16 ms) | -34% | -37% | -20% | -2% |
| AWS gp3 EBS, 3000 IOPS (3.3 ms) | -89% | -78% | -8% | 0% |

These figures were measured before SQLite group commit: until then, on a slow disk, small writes were capped at roughly one metadata commit per synchronous write latency (about 200 PUT/s at 3 ms, whatever the concurrency). Concurrent writes now share one commit, so with many clients the cost of `fsync = true` on small writes is lower than the table shows; a single client still pays one synchronous write latency per metadata commit. Large objects are almost unaffected.

`fsync = false` restores the throughput of releases before 0.31.0, at the cost of durability: writes stay atomic (a sidecar is never half written, the database stays consistent), but objects acknowledged shortly before a power loss or kernel crash can be missing or truncated afterwards. A process crash alone loses nothing, the data is already in the operating system. The server logs a warning at startup when `fsync` is off. Choose it only when lost uploads can be re-sent, for example for a cache or a copy that can be rebuilt from elsewhere.

Audit-log entries are committed in batches whatever this setting says (when 1024 entries are queued or 1 second after the first one, and at once on graceful shutdown), so a crash can lose up to the last second of audit entries.

## Credentials

Credentials are stored in the metadata database (`{data_dir}/arca.db`, or PostgreSQL) and managed via the [`arca credential`](cli.md#arca-credential) CLI command:

```bash
# Add a root credential: full access, for administration only
arca credential add --description "admin laptop"

# Add a credential for another user (privileges come from that user's grants)
arca credential add --description "alice key" --user <USER_ID>

# List all credentials (shows access key, status, owning user, and description)
arca credential list

# Remove a credential
arca credential remove <ACCESS_KEY_ID>
```

A credential has no privileges of its own: it inherits them from the user it belongs to. Credentials on a **root** user have implicit full access, including the [Admin API](../reference/admin-api.md) and management features in the [web console](console.md); credentials on any other user are authorized through that user's [grants](access-control.md), and reach the Admin API only if a grant allows the corresponding `arca:*` action. The root credential generated on first startup belongs to the root user, so it always has full access.

!!! warning "Lockout Prevention"
    The Admin API and the console refuse to delete the last active credential, and the last active credential belonging to a root user, to avoid lockout. **`arca credential remove` does not check**: run `arca credential list` first and make sure another active root credential remains.

On first startup, if no credentials exist, Arca generates a random root access key pair and saves it in `{data_dir}/root-credential`, readable only by the user Arca runs as. The secret key is never logged. [`arca credential initial`](cli.md#arca-credential-initial) shows the pair once and deletes the file:

```
Access Key: GHUZM9QTHSJKE3N6P50O
Secret Key: aNdrqpNvsbI9BeU/O+3AA508Xtey4Sp3EILSXRQy
```

!!! warning "The database holds the secret keys in clear"
    The S3 signature (SigV4) needs the original secret key on the server, so a hash like the one of a password is not possible, and Arca does not encrypt the keys in the database: [encryption](encryption.md) covers the objects only. Whoever can read `arca.db`, the PostgreSQL database or their backups can use every credential. Restrict that access as you would for the root credential.

## Environment Variables

### Server

Only the variables below are read; there is no generic `ARCA_<SECTION>_<KEY>` mapping for the other settings. The three overrides are useful for Docker and Kubernetes deployments that share one base config but vary a few settings per instance.

| Variable | Description |
|----------|-------------|
| `ARCA_SERVER_BIND` | Override `server.bind` (e.g. `127.0.0.1`). |
| `ARCA_SERVER_PORT` | Override `server.port` (e.g. `8080`). |
| `ARCA_STORAGE_DATA_DIR` | Override `storage.data_dir` (e.g. `/mnt/data`). |
| `ARCA_LOG` | Log filter at startup, overriding `server.log_level` (default: `info`). Example: `ARCA_LOG=debug`. Supports per-module filtering (e.g. `ARCA_LOG=info,arca_auth=debug`). |
| `ARCA_ROOT_ACCESS_KEY` | Override root credential access key (used when no active credentials exist). For testing/CI. |
| `ARCA_ROOT_SECRET_KEY` | Override root credential secret key (used with `ARCA_ROOT_ACCESS_KEY`). Both must be set. |

When both `ARCA_ROOT_ACCESS_KEY` and `ARCA_ROOT_SECRET_KEY` are set and no active credentials exist in the database, Arca uses these values instead of generating random credentials. An empty value counts as not set. This is useful for test setups that need known credentials, and for the nodes of a new cluster, which should start with the same one. On a single production node let Arca generate it.

The log format is not an environment variable: it is the `--log-format text|json` option of [`arca serve`](cli.md#arca-serve).

### Web console

The console container has its own variables, which select its [connection mode](console.md#connection-modes): `ARCA_ENDPOINT` (direct mode), `ARCA_UPSTREAM`, `ARCA_UPSTREAM_CA` and `ARCA_REAL_IP_FROM` (proxy mode). They are described in [Web Console → Environment Variables](console.md#environment-variables).

## Console-Managed Settings

A few instance-wide settings live in the database instead of the config file, so they can be changed at runtime from the console's **Settings** view or the [Admin API](../reference/admin-api.md#settings). For most of them the precedence is **config file > database > default**: a value set in the config file is locked, shown read-only in the console, and the API refuses to change it (`409`).

| Setting key | Config file equivalent | Default | Applies |
|---|---|---|---|
| `region` | `server.region` | `us-east-1` | Immediately |
| `log_level` | `server.log_level` (and `ARCA_LOG`) | `info` | Immediately, see below |
| `audit_retention_days` | `monitoring.audit.retention_days` | `90` | At the next retention purge |
| `metrics_retention_days` | `monitoring.metrics.retention_days` | `30` | At the next retention purge |
| `notification_retention_days` | `notifications.event_retention_days` | `7` | At the next retention purge |
| `replication_retention_days` | `replication.journal_retention_days` | `30` | At the next retention purge |
| `lifecycle_evaluation_interval` | `lifecycle.interval_seconds` | `3600` | Within a minute, in seconds from `60` to `86400`. Admin API only, not shown in the console |
| `preview_max_size_mb` | none | `10` | Console preview limit for images, PDF and HTML, `0` = unlimited |
| `preview_max_text_mb` | none | `1` | Console preview limit for text and Markdown, `0` = unlimited |
| `preview_max_video_mb` | none | `100` | Console preview limit for video, `0` = unlimited |

The retention values are in days, `0` keeps entries forever. In a [cluster](ha.md) these settings replicate to every node.

### Log level

The log level is the exception to the precedence above, so that an operator can raise it on a running server without editing files:

1. At startup the filter is `ARCA_LOG` if set, else `server.log_level`, else `info`.
2. Once the database is open, a level saved from the console replaces it.
3. Saving a level applies it at once. Resetting it (the console's reset button, or `DELETE /admin/settings/log_level`) returns at once to the startup filter of step 1.

In a cluster the saved level replicates and every node applies it on arrival; a node that was down applies it when it catches up. A reset returns each node to its own startup filter. An invalid filter, such as `arca=verbose`, is refused with `400` and nothing changes. A bare word that is not a level is valid `tracing` syntax for a module name: `degub` is accepted and silences everything else below `error`.

## Config File Location

| Context | Path |
|---------|------|
| Binary default | `/etc/arca/config.toml` |
| Repository template | `config/default.toml` |
| Docker | Copied to `/etc/arca/config.toml` at build time; mount your own to override |

## Docker

When running with Docker Compose, you can override the config file via a volume mount:

```yaml
services:
  arca:
    volumes:
      - ./my-config.toml:/etc/arca/config.toml:ro
```

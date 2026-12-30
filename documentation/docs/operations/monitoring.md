# Monitoring & Logging

## Logging

Arca uses the `tracing` framework for structured logging. The log format and level are configured at server startup.

### Log Format

```bash
arca serve --log-format text    # Human-readable (default)
arca serve --log-format json    # Structured JSON (for log aggregation)
```

JSON format outputs one JSON object per line, suitable for ingestion by log aggregation tools (ELK, Loki, Datadog, etc.).

### Log Level

Control verbosity with the `ARCA_LOG` environment variable:

```bash
ARCA_LOG=info     # Default — requests, startup, errors
ARCA_LOG=debug    # Detailed internal operations
ARCA_LOG=warn     # Warnings and errors only
ARCA_LOG=trace    # Maximum verbosity (very noisy)
```

In Docker Compose:

```yaml
services:
  arca:
    environment:
      - ARCA_LOG=info
```

### Per-Module Filtering

`ARCA_LOG` supports per-module filtering:

```bash
# Debug logging for auth, info for everything else
ARCA_LOG=info,arca_auth=debug

# Trace storage operations
ARCA_LOG=info,arca_storage=trace
```

### Server errors (5xx) and their levels

A 5xx is not always a fault. A node that is syncing after a restart, a cluster without write quorum, a maintenance drain or a client over its rate limit all answer 5xx on purpose. Arca logs every 5xx response with its status, method, path (never the query string, which can carry a presigned signature), latency and request id, at the level its cause deserves:

| Level | When | Examples |
|-------|------|----------|
| `ERROR` | An unexpected failure, and any 5xx not explicitly classified | `500 InternalError` |
| `WARN` | Not a server fault, but worth a look | a cluster peer that did not acknowledge a write (503), a peer failing behind `?node=` (502), a peer calling the inter-node API of a node that runs without `[cluster]` |
| `DEBUG` | A deliberate answer whose cause is logged on its own (below) or by design | `/admin/health` 503 while syncing or draining, writes refused without quorum, the maintenance drain, `SlowDown`, `NotImplemented` |

The causes of the deliberate refusals are logged once per transition by the server, so the per-request lines can stay at `DEBUG`, off in production, without losing what happened. In a cluster:

| State | Start | While it lasts | End |
|-------|-------|----------------|-----|
| No write quorum | `WARN` (`INFO` at startup, while the peers are coming up) | `ERROR` after 1 minute, repeated every 5, with the writes refused so far and the missing peers | `INFO`, with the writes refused meanwhile |
| Syncing (first anti-entropy pass) | `INFO` | `WARN` after 5 minutes, repeated every 5 | `INFO` |
| A known peer unreachable | `WARN` | `ERROR` after 5 minutes, repeated every 5 | `INFO` |
| A seed not reached since startup | `INFO` | `ERROR` after 5 minutes, repeated every 5 | `INFO` when reached |
| Writes refused for lack of space (507) | `ERROR` | `ERROR` at most every 5 minutes, with the count | |

The maintenance drain logs `INFO` when it starts and ends, and the shutdown drain when it starts. A normal restart of a node therefore logs `INFO` lines only: an `ERROR` means a state that lasted too long or a real failure.

## Health Checks

### Endpoint

```
GET /admin/health
```

No authentication required, designed for load balancer and container orchestrator probes.

| Status | Code | Body | Meaning |
|--------|------|------|---------|
| Healthy | 200 | `{"status":"ok"}` | Server is running and accepting requests |
| Draining | 503 | `{"status":"draining"}` | Server received SIGTERM/SIGINT, draining in-flight connections before shutdown |

During [graceful shutdown](deployment.md#graceful-shutdown), the health endpoint returns 503 for `drain_timeout_seconds` (default: 30), giving load balancers time to remove the instance from rotation before connections are closed.

### Docker HEALTHCHECK

Add a health check to your Docker Compose configuration:

```yaml
services:
  arca:
    healthcheck:
      test: ["CMD", "wget", "-q", "--spider", "http://localhost:9000/admin/health"]
      interval: 10s
      timeout: 5s
      retries: 3
      start_period: 5s
```

!!! note
    The production image is built from `scratch` and does not include `curl` or `wget`. Use `wget` from the development image, or check health from a sidecar container or external probe.

### Load Balancer Probes

Point your load balancer's health check at `/admin/health`:

- **Path**: `/admin/health`
- **Expected healthy status**: `200`
- **Expected healthy body**: `{"status":"ok"}`
- **Drain status**: `503` with `{"status":"draining"}` — remove instance from rotation
- **Interval**: 10–30 seconds (should be ≤ `drain_timeout_seconds`)

## Server Metrics

Arca exposes server information and storage statistics via the Admin API. These endpoints require SigV4 authentication with admin credentials.

### Server Info

```
GET /admin/info
```

```json
{
    "version": "0.1.0",
    "uptime_seconds": 3600
}
```

### Storage Stats

```
GET /admin/stats
```

```json
{
    "bucket_count": 5,
    "object_count": 142,
    "total_size_bytes": 1073741824
}
```

### Polling Example

Use a cron job or monitoring agent to poll stats periodically:

```bash
#!/usr/bin/env bash
# Poll Arca stats using aws-cli for SigV4 signing
aws s3api --endpoint-url http://localhost:9000 \
  list-buckets --query 'Buckets | length(@)' --output text
```

Or use the Admin API directly with any HTTP client that supports SigV4 signing. See the [Admin API reference](../reference/admin-api.md) for the full endpoint list.

## OpenTelemetry (OTLP)

Arca can push traces, metrics and logs to any backend that accepts the OpenTelemetry Protocol: an OpenTelemetry Collector, Jaeger, Grafana Alloy, or a commercial service. Each signal is off by default and has its own switch.

```toml
[monitoring.otlp]
endpoint = "https://collector.example.com:4317"
traces = true
metrics = true
logs = true
trace_sample_ratio = 0.1
trace_url_template = "https://jaeger.example.com/trace/{trace_id}"
```

All the settings are in the [configuration reference](../guide/configuration.md#opentelemetry-export). In a cluster, use the same section on every node: each one exports its own data, with its `node_id` as `service.instance.id`.

### Traces

Each S3 and admin request becomes a trace:

- **the request**, named after the operation (`PutObject`), with method, status, bucket and request id;
- **the calls to the metadata and blob stores** made to serve it;
- **the calls to the other cluster nodes**, continued on each of them, so one write is one trace across the nodes.

Health checks, `/admin/metrics`, CORS preflights, inter-node pings and background workers are not traced. Query strings, access keys and authentication headers are never recorded, and object keys only with `trace_object_keys = true`.

If the client sends a W3C `traceparent` header, the request joins the client's trace. Which requests are recorded is still decided by the node that receives them, with `trace_sample_ratio`: a client can neither force nor prevent the recording.

The trace id is stored in the [audit log](../guide/console.md#audit-log), where the console links it to your viewer when `trace_url_template` is set. The log records of a traced request carry it too, so you can go from an audit entry to its trace and its log lines.

### Metrics

The metrics of `/admin/metrics`, with the same names and labels, which stays available. Request latency is a histogram with the same buckets. The bucket, object and byte totals come from the last internal snapshot (`monitoring.metrics.interval_seconds`), so exporting more often does not query the database more often.

### Logs

The server log, at the current [log level](#log-level), including changes made from the console. Audit records are not exported. The first startup lines, written before the database is open, only go to the standard output.

### When the collector is slow or down

Requests are never delayed: data waits in bounded queues and the excess is dropped. For each signal Arca logs one `WARN` when the export starts failing and one `INFO` when it recovers, or, if the queue fills up, a `WARN` when it starts dropping data and an `INFO` with the count when it stops. At shutdown, the last export can take up to 5 seconds.

### Limits

- A request's span ends when the response starts, like the latency in the metrics: the time to transfer the body of a GET is not included.
- Changing the section needs a restart.

### Cost

With `[monitoring.otlp]` absent there is no cost: the components are not installed at startup. With it, measured on small requests, the worst case, on a single node:

| Configuration | Throughput, metadata requests | Throughput, small PUTs |
|---------------|------------------------------:|-----------------------:|
| Traces of every request, and metrics | -11% | within the measurement noise (±5%) |
| All signals, 10% of the requests traced | -8% | -5% |

Sampling lowers the volume of data sent much more than the cost on the server.

### Try it locally

```bash
bin/arca start -d --build --otlp    # Arca, a Collector and Jaeger
bin/console start -d --build
```

Jaeger's UI is on `http://localhost:16686`, and the audit entries in the console link to it. Metrics and logs are summarised in the output of the `otel-collector` container.

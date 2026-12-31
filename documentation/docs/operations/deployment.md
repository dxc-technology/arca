# Production Deployment

This page is for servers that hold real data and serve clients over the network. To try Arca on your own machine, use the [Quick Start](../getting-started/quick-start.md) instead: its commands trade security for speed and must not be copied here. In the same way, `bin/arca`, `bin/console` and `bin/cluster` manage a development and evaluation stack, not a production one.

## Security Checklist

Go through it before opening Arca to its clients:

- [ ] **HTTPS** on every path that leaves the host, from [Arca itself](#native-tls) or from a [reverse proxy](#reverse-proxy). SigV4 signs the requests but does not encrypt them: over HTTP the objects travel in clear
- [ ] **Network access** open only to the clients that need it, see [Network Access](#network-access)
- [ ] **Root credential** [replaced](#root-credential) after the first start and kept in a secret manager, used only for administration
- [ ] **Logs of the first start** handled as a secret if they are [collected centrally](#logs-of-the-first-start)
- [ ] **One non-root user per application**, with [only the grants it needs](#application-credentials)
- [ ] **Exact version** of the images (`X.Y.Z`), the same for server and console, upgraded on purpose after reading the [changelog](../changelog.md)
- [ ] **Encryption at rest**, if the disks can leave your control: see [Encryption](../guide/encryption.md)
- [ ] **Rate limits** set, if Arca is exposed to the internet or shared: see [Rate Limiting](#rate-limiting)
- [ ] **Backups** of the data directory, tried at least once: see [Disaster Recovery](recovery.md)

## Docker Compose

### 1. Create a Config File

Save it as `config/production.toml`:

```toml
[server]
bind = "0.0.0.0"
port = 9000
# domain = "s3.example.com"  # uncomment for virtual-hosted-style

[server.tls]
cert_dir = "/etc/arca/certs"

[storage]
data_dir = "/data"
blob_prefix_depth = 2
```

`bind` is the address inside the container: which clients reach Arca depends on the published port, below. Every setting is described in [Configuration](../guide/configuration.md); to keep the metadata in PostgreSQL instead of the embedded SQLite database, add a `[storage.postgres]` section (see [PostgreSQL Metadata Backend](../guide/postgresql.md)).

Put the certificate chain and the private key, as PEM files, in `certs/`. If a reverse proxy terminates TLS instead, leave out `[server.tls]` and publish the port only where the proxy reaches it (`127.0.0.1:9000:9000` when it runs on the same host).

The container runs as `65532:65532`, which must be able to read the key and write the data:

```bash
mkdir -p /srv/arca/data
chown 65532:65532 /srv/arca/data
chgrp 65532 certs/*.pem && chmod 640 certs/*.pem
```

### 2. Docker Compose File

```yaml
services:
  arca:
    image: ghcr.io/dxc-technology/arca:0.39.0   # an exact release, never latest
    ports:
      - "9000:9000"   # every interface; "10.0.0.5:9000:9000" for one address only
    volumes:
      - /srv/arca/data:/data
      - ./config/production.toml:/etc/arca/config.toml:ro
      - ./certs:/etc/arca/certs:ro
    environment:
      - ARCA_LOG=info
    ulimits:
      nofile: 65536
    stop_grace_period: 45s
    restart: unless-stopped
```

!!! warning "Published ports and the host's firewall"
    Docker publishes a port with its own firewall rules, so `ufw` or `firewalld` may not filter it. Restrict the clients with the address in `ports:`, with rules in Docker's `DOCKER-USER` chain, or with a firewall outside the host.

### 3. First Startup

```bash
docker compose up -d
docker compose logs arca | grep -A1 "Access Key"
```

Arca generated a random root credential, shown only here. Save it, check that you can log in, then [replace it](#root-credential): this one stays readable in the log.

!!! warning
    Do **not** set `ARCA_ROOT_ACCESS_KEY` / `ARCA_ROOT_SECRET_KEY` on a single server: they would stay in the Compose file and in `docker inspect`. They are meant for tests, and for the nodes of a new [cluster](../guide/ha.md), which should all start with the same root credential, passed from a secret store and replaced afterwards.

### 4. Web Console

To run the web console next to Arca, add a service for the published image, at the version of the server (see [Custom Deployment](../guide/console.md#custom-deployment) for the details):

```yaml
  console:
    image: ghcr.io/dxc-technology/arca-console:0.39.0   # same version as the server
    ports:
      - "9443:8443"
    group_add: ["65532"]   # to read the private key
    volumes:
      - ./certs:/etc/nginx/certs:ro
    environment:
      - ARCA_ENDPOINT=https://s3.example.com:9000   # the URL the browser uses to reach Arca
    restart: unless-stopped
```

This is **direct mode**: every browser that uses the console must reach Arca at
`ARCA_ENDPOINT`. To expose only the console, use **proxy mode** instead: remove
the `ports:` of the `arca` service (keep them only if other S3 clients need
Arca) and let the console forward the API calls over the compose network:

```yaml
services:
  arca:
    image: ghcr.io/dxc-technology/arca:0.39.0
    # no ports: only the console reaches Arca
    volumes:
      - /srv/arca/data:/data
      - ./config/production.toml:/etc/arca/config.toml:ro   # without [server.tls]
    ulimits:
      nofile: 65536
    stop_grace_period: 45s
    restart: unless-stopped

  console:
    image: ghcr.io/dxc-technology/arca-console:0.39.0   # same version as the server
    depends_on: [arca]
    ports:
      - "9443:8443"
    group_add: ["65532"]   # to read the private key
    volumes:
      - ./certs:/etc/nginx/certs:ro
    environment:
      - ARCA_UPSTREAM=http://arca:9000   # Arca as the console container sees it
    restart: unless-stopped
```

Here the console terminates HTTPS, and the hop to Arca is plain HTTP on the
compose network, inside the host. See [Proxy Mode](../guide/console.md#proxy-mode)
for TLS on that hop too, and for what proxy mode does and does not protect.

## Credentials

### Root Credential

The root credential gives full access to every bucket and to the Admin API. Keep it in a secret manager (Vault, OpenBao, the one of your cloud provider), not in files, shell history or chat, and use it only for administration.

Replace it after the first start, then periodically, and at once if it may have leaked. Both credentials work until the old one is deleted, so there is no interruption:

1. **Create** a new root credential. In the console, log in as root and open **Credentials**, then **+ Create Credential**. Or from the command line:
    ```bash
    docker compose exec arca arca credential add --description "root 2027-01"
    ```
    With the packages, run the command as the service user: `sudo -u arca arca credential add ...`.
2. **Store** it in the secret manager, and update whatever uses the old one.
3. **Check** that you can log in with the new one.
4. **Delete** the old one, from the console or with:
    ```bash
    docker compose exec arca arca credential list
    docker compose exec arca arca credential remove <OLD_ACCESS_KEY_ID>
    ```

The old credential stops working at once when deleted from the console or the Admin API, within 5 seconds when deleted from the command line.

!!! warning
    `arca credential remove` deletes the last root credential too, without asking: do step 3 first. The console and the Admin API refuse. In a [cluster](../guide/ha.md), always use the console or the Admin API, which apply the change to every node: the command line changes only the database of the node it runs on.

### Logs of the First Start

On the first start the secret key of the root credential is printed to the standard output, and from there it reaches the Docker log or the systemd journal. If those logs are collected centrally (Loki, Elasticsearch, CloudWatch, a syslog server, ...), a copy of the key goes there too, readable by whoever reads the logs, for as long as they are kept.

- **Replace the root credential right after the first login.** Once it is deleted, the copies in the logs are useless. This is the step that matters.
- Better still, turn on log collection for Arca after the first start, when there is nothing left to print.
- Keep the access to the logs of the first start as restricted as the access to the credential itself, until you have replaced it.

Later starts print no credential, and the [OpenTelemetry log export](monitoring.md) never includes it.

### Application Credentials

Give each application a user of its own, with only the grants it needs. A credential created without `--user` belongs to root and has full access.

```bash
# Prints the user ID
docker compose exec arca arca user create webapp --description "web app"

docker compose exec arca arca credential add --user <USER_ID> --description "web app"
```

Then attach a grant to the user from the console (**Users** → the user → **Direct Grants**) or with the [Admin API](../reference/admin-api.md): until then the credential can do nothing. See [Access Control](../guide/access-control.md). Replace these credentials with the same steps as the root one.

## Network Access

- Let only the clients that need S3 reach Arca's port, with a firewall, a security group or a Kubernetes `NetworkPolicy`. S3 clients, the Admin API and the health check share the same port
- If only the web console needs to be reachable from outside, run it in [proxy mode](../guide/console.md#connection-modes) and keep Arca internal
- Do not expose PostgreSQL, the KMS or an OpenTelemetry Collector: only Arca needs to reach them
- In a cluster, the nodes also talk to each other on this port: see [High Availability](../guide/ha.md) for mutual TLS between them
- `/admin/health` answers without authentication, by design

## Native TLS

Arca serves HTTPS without a reverse proxy: a `[server.tls]` section and the PEM files are enough, as in the Compose file above. It works with any certificate authority (Let's Encrypt, an internal CA, ...). The [TLS guide](../guide/tls.md) covers the file permissions, mutual TLS and the options to name the files.

After renewing a certificate, make Arca load it without downtime:

```bash
docker compose kill --signal=HUP arca
```

## Native Binary (systemd)

Arca can run directly on a Linux host without Docker. The binary is statically linked (musl), so it has no runtime dependencies.

The simplest way is the release's [`.deb` or `.rpm` package](../getting-started/installation.md#linux-packages-deb-rpm): it does steps 1 to 4 below by itself, with the binary in `/usr/bin/arca` and the unit in `/usr/lib/systemd/system/`, and leaves the service stopped until you enable it. The steps below are the manual install, with the binary in `/usr/local/bin/arca`.

### 1. Install the Binary

Build for your target architecture and copy to the host:

```bash
# Build from source (requires Docker on the build machine)
bin/build --binary                  # native arch
bin/build --binary --arch amd64     # cross-compile for x86_64

# Copy to the server
scp build/arca-* server:/usr/local/bin/arca
chmod +x /usr/local/bin/arca
```

### 2. Create User and Directories

```bash
useradd --system --home-dir /var/lib/arca --shell /usr/sbin/nologin arca
mkdir -p /var/lib/arca /etc/arca
chown arca:arca /var/lib/arca
```

### 3. Configuration

Copy the sample config and adjust it:

```bash
cp deploy/config/arca.toml /etc/arca/config.toml
```

At minimum, review `[server]` bind/port and `[storage] data_dir` (set to `/var/lib/arca` for systemd deployments). See the [configuration reference](../guide/configuration.md) for all options.

### 4. Install the systemd Unit

```bash
cp deploy/systemd/arca.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now arca
```

Check startup and first-run credentials:

```bash
journalctl -u arca -f
```

The root credential stays readable in the journal: [replace it](#root-credential) after the first login, then [enable TLS](#5-tls-with-systemd) before opening the port to clients.

!!! tip
    The systemd unit includes security hardening (sandboxed filesystem, no new privileges, private /tmp). It also sets `TimeoutStopSec=45`, above the longest [graceful shutdown](#graceful-shutdown) with the default drain (30 + 10 seconds).

### 5. TLS with systemd

To enable native TLS:

```bash
mkdir -p /etc/arca/certs
# Place your cert and key files in /etc/arca/certs/
```

Uncomment the `[server.tls]` section in `/etc/arca/config.toml` and set the paths. To rotate certificates without downtime:

```bash
# Replace cert files, then signal Arca to reload
systemctl kill --signal=HUP arca
```

### Moving a manual install to the package

A host installed with the steps above can switch to the [`.deb` or `.rpm` package](../getting-started/installation.md#linux-packages-deb-rpm) in place: the package reuses the `arca` user, `/etc/arca/config.toml` and the data in `/var/lib/arca`. In a cluster, move one node at a time.

1. **Move any edit of the unit to a drop-in.** A unit in `/etc/systemd/system/` overrides the packaged one in `/usr/lib/systemd/system/` and would keep running `/usr/local/bin/arca`. If you changed it (a higher `LimitNOFILE`, a data directory other than `/var/lib/arca` in `ReadWritePaths`, ...), note the changes now: step 4 puts them back with `systemctl edit arca`.
2. **Stop Arca and remove the manual files**:
    ```bash
    systemctl disable --now arca
    rm /etc/systemd/system/arca.service /usr/local/bin/arca
    systemctl daemon-reload
    ```
3. **Install the package, keeping your configuration.** Both formats keep the existing `/etc/arca/config.toml` and set the packaged one aside, as `config.toml.dpkg-dist` or `config.toml.rpmnew`. dpkg asks first (answer **N**, the default); the `--force-confold` option answers for you in a non-interactive install:
    ```bash
    apt install -o Dpkg::Options::=--force-confold ./arca_X.Y.Z_amd64.deb   # Debian, Ubuntu
    dnf install ./arca-X.Y.Z-1.x86_64.rpm                                 # RHEL, Fedora
    ```
4. **Put back the unit edits, if any, and start**:
    ```bash
    systemctl edit arca          # only for the changes noted in step 1
    systemctl enable --now arca
    arca --version
    ```

dpkg leaves the owner and mode of directories that already exist as they are, while rpm sets `/etc/arca` to `0750 root:arca` and `/var/lib/arca` to `0750 arca:arca`: check that the `arca` user can still read the certificates under `/etc/arca`.

## Kubernetes

### Arca Server

Arca runs well in Kubernetes as a `Deployment` (stateless, with a PersistentVolumeClaim for data) or as a `StatefulSet`. Key considerations:

- Mount a PVC at the `data_dir` path (default `/data`)
- Use a `ConfigMap` or mounted `Secret` for `/etc/arca/config.toml`
- The `/admin/health` endpoint returns `200` when healthy and `503` when draining, use it for both liveness and readiness probes
- Keep `terminationGracePeriodSeconds` above `drain_timeout_seconds` + 10 (see [Graceful Shutdown](#graceful-shutdown)), or the pod is killed before it finishes shutting down
- For the [PostgreSQL metadata backend](../guide/postgresql.md), use an external database (CloudNative-PG, a managed service, ...), one database per Arca node. The connection is unencrypted: keep the database on the cluster network, and on a managed service check that TLS is not enforced

- Create the `Secret` with the root credential and the cluster secret from your secret manager rather than from a file, and [replace the root credential](#root-credential) after the first start: once the database holds one, the variables are no longer read

`deploy/kubernetes/arca-cluster.yaml` is a complete example for a [3-node cluster](../guide/ha.md). A single server needs these probes:

```yaml
livenessProbe:
  httpGet:
    path: /admin/health
    port: 9000
  initialDelaySeconds: 5
  periodSeconds: 30
readinessProbe:
  httpGet:
    path: /admin/health
    port: 9000
  initialDelaySeconds: 2
  periodSeconds: 10
```

### Arca Console

A ready-to-use Kubernetes manifest is provided at `deploy/kubernetes/arca-console.yaml` with Deployment, Service, and Ingress resources, plus a commented NetworkPolicy. It runs the console in [proxy mode](../guide/console.md#connection-modes): the Ingress exposes the console only, and the console's nginx forwards API calls to the Arca Service, which can stay `ClusterIP`.

```bash
# Replace the namespace placeholder and apply
sed 's/NAMESPACE/arca/g' deploy/kubernetes/arca-console.yaml | kubectl apply -f -

# Or apply to a specific namespace directly
kubectl apply -f deploy/kubernetes/arca-console.yaml -n arca
```

Customize before applying:

| Placeholder / Setting | Description |
|----------------------|-------------|
| `NAMESPACE` | Target Kubernetes namespace |
| `image: ghcr.io/dxc-technology/arca-console:X.Y.Z` | The version of your Arca server (the manifest names the release it ships with), or your own registry |
| `ARCA_UPSTREAM` | Arca's in-cluster URL (e.g. `http://arca:9000`), reached by the console pod, never by the browser |
| `ARCA_UPSTREAM_CA` | With an `https://` upstream: the CA that issued Arca's certificate (mount it, e.g. from a ConfigMap) |
| `ARCA_REAL_IP_FROM` | The Ingress controller's pod CIDR, so Arca's audit log shows the real client address |
| `nginx.ingress.kubernetes.io/proxy-body-size` | Uploads pass through the Ingress in proxy mode: set it to `"0"` (Arca enforces its own limit) |
| `host: console.example.com` | Ingress hostname for the console |
| `ingressClassName` | Your ingress controller class (uncomment) |
| `tls` | TLS termination at the ingress (uncomment and configure) |

!!! note
    The console is a lightweight nginx SPA, resource requests are minimal (50m CPU, 32Mi RAM). Scale replicas as needed for availability.

!!! warning
    Proxy mode removes Arca's network exposure, not its API surface: `/arca-api/` forwards the whole S3 and Admin API to anyone with valid credentials. The secret key still lives in the browser, and the hop from the console to Arca is plain HTTP unless `ARCA_UPSTREAM` is `https://`. See [Proxy Mode](../guide/console.md#proxy-mode) for what it protects and what it does not.

If your S3 clients run outside the cluster too, Arca needs its own Ingress anyway; the console can still use proxy mode, or direct mode with `ARCA_ENDPOINT` set to Arca's public URL.

## Reverse Proxy

If you prefer external TLS termination, or need additional proxy-level features, place a reverse proxy in front of Arca.

!!! note
    With [native TLS](#native-tls), [built-in rate limiting](#rate-limiting), and [metadata caching](#metadata-cache) available natively, a reverse proxy is optional. Use it when you need features like geographic load balancing or WAF integration.

### nginx Example

```nginx
server {
    listen 443 ssl;
    server_name s3.example.com;

    ssl_certificate     /etc/ssl/certs/s3.example.com.pem;
    ssl_certificate_key /etc/ssl/private/s3.example.com.key;

    client_max_body_size 0;  # unlimited — Arca handles streaming

    location / {
        proxy_pass http://arca:9000;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;

        # Required for streaming uploads
        proxy_request_buffering off;
        proxy_http_version 1.1;
    }
}
```

!!! tip
    Set `client_max_body_size 0` and `proxy_request_buffering off` to allow Arca's streaming I/O to work correctly with large objects.

## Rate Limiting

Arca has built-in rate limiting to protect against abuse and resource exhaustion. Both per-IP and per-credential limiters are available, using the GCRA (Generic Cell Rate Algorithm) for smooth rate enforcement.

```toml
[server.limits]
rate_limit_per_ip_per_second = 500   # per client IP
rate_limit_per_ip_burst = 1000
rate_limit_per_second = 100          # per S3 credential
rate_limit_burst = 200
```

When a limit is exceeded, the server returns HTTP 503 with S3 error code `SlowDown` and a `Retry-After: 1` header. AWS SDKs and most S3 clients handle this automatically with exponential backoff.

Rate limiting is **disabled by default** (rate = 0). Enable it for any deployment exposed to the internet or shared by multiple tenants. See the [configuration reference](../guide/configuration.md#rate-limiting) for all settings.

!!! tip
    Behind a reverse proxy, per-IP limiting uses the `X-Forwarded-For` header (first entry) to identify clients. Make sure your proxy sets this header. Without the header, the client is the TCP peer address.

!!! warning
    Arca trusts `X-Forwarded-For` from any client (TD-055). If clients can reach Arca without going through the proxy, they can evade the per-IP limit by sending the header themselves: keep Arca reachable only through the proxy, or rely on the per-credential limit.

## Graceful Shutdown

On SIGTERM or SIGINT, Arca enters **drain mode**:

1. The `/admin/health` endpoint immediately starts returning `503 {"status":"draining"}`
2. Load balancers polling health stop routing new traffic to the instance
3. Requests keep being served during the drain window
4. After `drain_timeout_seconds` (default: 30), the server stops accepting connections and tells every open one to close: an idle keep-alive connection closes at once, a busy one after its current request (HTTP/2 sends `GOAWAY`)
5. Requests still running 10 seconds later have their connection dropped, and the server exits

A stop therefore takes at most `drain_timeout_seconds` + 10 seconds, over HTTP and HTTPS alike. Give the supervisor more than that before it kills the process: systemd's `TimeoutStopSec`, Kubernetes' `terminationGracePeriodSeconds` (45 in the shipped unit and manifests, for the default 30), Docker's `stop_grace_period` / `docker stop -t` (default 10, which kills the server during the drain).

```toml
[server.limits]
drain_timeout_seconds = 30
```

This enables zero-downtime rolling upgrades in orchestrated environments (Kubernetes, Docker Swarm, etc.). Set the drain timeout to match or exceed your load balancer's health check interval.

## Metadata Cache

Arca caches frequently-accessed metadata (bucket existence, object HEAD results) in an in-memory LRU cache to reduce SQLite query pressure under load.

```toml
[server.cache]
enabled = true
bucket_cache_size = 1000
bucket_cache_ttl_seconds = 60
object_cache_size = 10000
object_cache_ttl_seconds = 30
```

The cache is **enabled by default** and transparent to clients. Write operations invalidate the corresponding cache entry immediately. TTL provides a safety net for eventual expiry.

For single-node deployments, the cache is purely a performance optimization. Disable it (`enabled = false`) if you need to minimize memory usage. See the [configuration reference](../guide/configuration.md#metadata-cache) for all settings.

## Storage Sizing

### Blob Prefix Depth

The `blob_prefix_depth` setting controls how blob files are distributed across directories:

| Depth | Leaf directories | Files/dir (at 100M objects) | Recommended for |
|-------|-----------------|---------------------------|-----------------|
| 1     | 256             | ~390,000                  | Tiny deployments (<100K objects) |
| 2     | 65,536          | ~1,525                    | Most deployments (default) |
| 3     | 16.7M           | ~6                        | Very large (>10M objects) |

The default depth of 2 works well for most deployments. Only increase it if you expect tens of millions of objects and observe filesystem performance issues.

### Disk Space

Arca stores each object as a blob file plus a small `.meta` sidecar (typically <1 KB). Plan for:

- Object data: sum of all stored object sizes
- Sidecar overhead: ~500 bytes per object
- SQLite database: ~1 KB per object record
- Temporary files during multipart uploads

## Security Hardening

What follows completes the [security checklist](#security-checklist).

### Request Validation

Arca validates incoming requests to reject malformed or oversized payloads early in the middleware stack:

- **Body size limit** — requests exceeding `max_body_size` (default 5 GB) are rejected with `EntityTooLarge` before data is written to disk
- **Header count limit** — requests with more than `max_header_count` (default 100) headers are rejected
- **Metadata size limit** — total `x-amz-meta-*` header size is capped at `max_metadata_size` (default 2 KB), matching S3's limit
- **URI validation** — null bytes in request URIs are rejected

All limits are configurable via `[server.limits]`. See the [configuration reference](../guide/configuration.md#request-limits).

### Filesystem Permissions

- The data directory should be owned by the Arca process user
- Use read-only mounts for the config file (`:ro` in Docker)
- Back up the data directory regularly (see [Disaster Recovery](recovery.md))

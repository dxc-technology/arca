# PostgreSQL Metadata Backend

Arca keeps object **data** as blob files under `storage.data_dir` and object **metadata** (buckets, objects and versions, users, credentials, grants, bucket settings, journals) in a metadata backend. Two backends are available:

| | SQLite (default) | PostgreSQL |
|---|---|---|
| Where | `{data_dir}/arca.db`, embedded | An external PostgreSQL server |
| Setup | None | A database and a role, plus `[storage.postgres]` |
| Writes | One writer, concurrent writes share a commit (group commit) | A connection pool, object writes serialized per key |
| Backups | The data directory, as one snapshot | `pg_dump` or base backups, **plus** the data directory |
| Choose it when | Almost always: single node or cluster, zero administration | You already run PostgreSQL and want its tooling (backups, replicas, monitoring), or a SQLite write rate limits you (see [Troubleshooting](../operations/troubleshooting.md)) |

The blob files stay on the local filesystem with either backend: PostgreSQL replaces `arca.db`, not the data directory, which must stay persistent.

## Requirements

- **PostgreSQL**: the test suite runs against PostgreSQL 17 (`docker/docker-compose.postgres.yml`). Any locale works: the columns that S3 lists in order use `COLLATE "C"`, so listings follow byte order whatever the database locale.
- **A database and a role that owns it**. Arca creates and upgrades its own tables at startup (a `_migrations` table tracks the applied steps), so the role needs to create objects in the database. Making it the owner is the simplest way:

    ```sql
    CREATE ROLE arca LOGIN PASSWORD 'change-me';
    CREATE DATABASE arca OWNER arca;
    ```

- **One database per Arca node.** In a [cluster](ha.md) every node keeps its own copy of the metadata and some node-local state (its `node_id`, audit log, metrics, journals), so nodes never share a database. They can share a PostgreSQL server, with one database each.

## Configuration

```toml
[storage]
data_dir = "/data"                 # blobs and sidecars still live here
metadata_backend = "postgres"      # optional: implied by the [storage.postgres] section

[storage.postgres]
connection_string = "postgresql://arca:change-me@db.example.com:5432/arca"
max_connections = 20
```

| Setting | Default | Description |
|---|---|---|
| `storage.metadata_backend` | `sqlite` | `sqlite` or `postgres`. When it is left at `sqlite` and a `[storage.postgres]` section is present, Arca uses PostgreSQL. |
| `storage.postgres.connection_string` | *(required)* | `postgresql://user:password@host:port/database`. Characters such as `@`, `:` or `/` in the password must be percent-encoded (`@` is `%40`). |
| `storage.postgres.max_connections` | `20` | Upper bound of the connection pool. Each node opens up to this many connections, so check `max_connections` on the PostgreSQL server against the number of Arca nodes (and the offline tools you run alongside). |

Arca connects when it starts and refuses to start if the database cannot be reached; start the database first. The log then shows `Metadata backend ready backend="postgres"`.

!!! warning "No TLS to PostgreSQL"
    The connection to PostgreSQL is **always unencrypted**: Arca is built without TLS support for its PostgreSQL driver (TD-060). Keep the database on a trusted network (the same host, a private network, or a service mesh that encrypts the hop). A connection string with `sslmode=require` (or `verify-ca`, `verify-full`) fails at startup, and a server that only accepts TLS connections cannot be used; managed services often enforce TLS by default (AWS RDS for PostgreSQL 15 and later sets `rds.force_ssl = 1`), so disable that setting for this database or connect through a local TLS-terminating proxy.

!!! note "The password is in the config file"
    There is no environment variable for the connection string. Protect the config file as a secret: the Linux packages install it as `0640 root:arca`, and on Kubernetes mount the whole `config.toml` from a `Secret`.

The commands that open the metadata store (`arca credential`, `arca user`, `arca fsck`, `arca gc`, `arca recover`, `arca migrate-db`, ...) read the same config file, so they work on the PostgreSQL database as they do on SQLite. `arca recover` needs an empty PostgreSQL database (see [Disaster Recovery](../operations/recovery.md#postgresql)).

## Trying it locally

The development stack starts a PostgreSQL 17 container next to Arca:

```bash
bin/arca start -d --build --dev --postgres      # add --tls, --encryption, ... as usual
bin/test postgres                               # the PostgreSQL suite, in its own compose project
```

`--postgres` adds `config/fragments/postgres.toml` (database `arca`, user `arca`, password `arca`, host `postgres`) and keeps the database in the `postgres-data` volume. These credentials are for development only.

## Moving between backends

Changing `metadata_backend` alone starts Arca on an empty database. To keep the data, copy the metadata first with `arca migrate-db` (offline, either direction), then switch the config and restart. The blob files are not touched. See [Migration & Maintenance](maintenance.md) for the full procedure; the online maintenance job only covers PostgreSQL to SQLite (TD-019).

## Backups

Back up the PostgreSQL database with its usual tooling (`pg_dump`, base backups with WAL archiving) **and** the data directory, as close in time as possible: a row without its blob is an object that cannot be read, and a blob without its row is reclaimed by [GC](../operations/gc.md). The [HA guide](ha.md) explains the same snapshot-coherence reasoning for clusters.

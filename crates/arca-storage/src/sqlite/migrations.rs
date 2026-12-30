//! Version-tracked SQLite migration runner.
//!
//! Migrations are stored in a `_migrations` table. Each migration has a version
//! number and a description. The runner applies pending migrations in order and
//! records their completion.

use rusqlite::{params, Connection};

/// A single migration step.
struct Migration {
    version: u32,
    description: &'static str,
    sql: &'static str,
}

/// All known migrations, in version order.
const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        description: "Create credentials table",
        sql: "CREATE TABLE credentials (
            access_key_id     TEXT PRIMARY KEY NOT NULL,
            secret_access_key TEXT NOT NULL,
            description       TEXT NOT NULL DEFAULT '',
            created_at        TEXT NOT NULL,
            active            INTEGER NOT NULL DEFAULT 1
        )",
    },
    Migration {
        version: 2,
        description: "Create buckets table",
        sql: "CREATE TABLE buckets (
            name       TEXT PRIMARY KEY NOT NULL,
            created_at TEXT NOT NULL
        )",
    },
    Migration {
        version: 3,
        description: "Create objects table",
        sql: "CREATE TABLE objects (
            bucket        TEXT NOT NULL,
            key           TEXT NOT NULL,
            blob_id       TEXT NOT NULL,
            size          INTEGER NOT NULL,
            etag          TEXT NOT NULL,
            content_type  TEXT,
            last_modified TEXT NOT NULL,
            PRIMARY KEY (bucket, key)
        )",
    },
    Migration {
        version: 4,
        description: "Create multipart upload tables",
        sql: "CREATE TABLE multipart_uploads (
            upload_id    TEXT PRIMARY KEY NOT NULL,
            bucket       TEXT NOT NULL,
            key          TEXT NOT NULL,
            content_type TEXT,
            initiated_at TEXT NOT NULL
        );
        CREATE TABLE parts (
            upload_id   TEXT NOT NULL,
            part_number INTEGER NOT NULL,
            blob_id     TEXT NOT NULL,
            size        INTEGER NOT NULL,
            etag        TEXT NOT NULL,
            PRIMARY KEY (upload_id, part_number)
        )",
    },
    Migration {
        version: 5,
        description: "Add admin flag to credentials",
        // Existing credentials are promoted to admin (they had full access before);
        // new credentials created via API default to non-admin (INSERT sets explicitly).
        sql: "ALTER TABLE credentials ADD COLUMN admin INTEGER NOT NULL DEFAULT 0;
              UPDATE credentials SET admin = 1",
    },
    Migration {
        version: 6,
        description: "Add metadata column to objects and multipart_uploads",
        // JSON-encoded HashMap<String, String>. Defaults to '{}' for existing rows.
        sql: "ALTER TABLE objects ADD COLUMN metadata TEXT NOT NULL DEFAULT '{}';
              ALTER TABLE multipart_uploads ADD COLUMN metadata TEXT NOT NULL DEFAULT '{}'",
    },
    Migration {
        version: 7,
        description: "Add encryption columns to objects and create bucket_config table",
        sql: "ALTER TABLE objects ADD COLUMN encryption_algorithm TEXT;
              ALTER TABLE objects ADD COLUMN encryption_key_id TEXT;
              CREATE TABLE bucket_config (
                  bucket       TEXT NOT NULL,
                  config_key   TEXT NOT NULL,
                  config_value TEXT NOT NULL,
                  updated_at   TEXT NOT NULL,
                  PRIMARY KEY (bucket, config_key)
              )",
    },
    Migration {
        version: 8,
        description: "Add RBAC: users, teams, grants, ownership",
        sql: "
            CREATE TABLE users (
                user_id     TEXT PRIMARY KEY NOT NULL,
                username    TEXT NOT NULL UNIQUE,
                description TEXT NOT NULL DEFAULT '',
                is_root     INTEGER NOT NULL DEFAULT 0,
                created_at  TEXT NOT NULL
            );

            CREATE TABLE teams (
                team_id     TEXT PRIMARY KEY NOT NULL,
                name        TEXT NOT NULL UNIQUE,
                description TEXT NOT NULL DEFAULT '',
                created_at  TEXT NOT NULL
            );

            CREATE TABLE team_members (
                team_id TEXT NOT NULL REFERENCES teams(team_id),
                user_id TEXT NOT NULL REFERENCES users(user_id),
                PRIMARY KEY (team_id, user_id)
            );

            CREATE TABLE grants (
                grant_id    TEXT PRIMARY KEY NOT NULL,
                name        TEXT NOT NULL UNIQUE,
                description TEXT NOT NULL DEFAULT '',
                document    TEXT NOT NULL,
                created_at  TEXT NOT NULL,
                updated_at  TEXT NOT NULL
            );

            CREATE TABLE user_grants (
                user_id  TEXT NOT NULL REFERENCES users(user_id),
                grant_id TEXT NOT NULL REFERENCES grants(grant_id),
                PRIMARY KEY (user_id, grant_id)
            );

            CREATE TABLE team_grants (
                team_id  TEXT NOT NULL REFERENCES teams(team_id),
                grant_id TEXT NOT NULL REFERENCES grants(grant_id),
                PRIMARY KEY (team_id, grant_id)
            );

            -- Root user (deterministic ID)
            INSERT INTO users (user_id, username, description, is_root, created_at)
            VALUES ('root', 'root', 'System root user', 1, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'));

            -- Built-in grants
            INSERT INTO grants (grant_id, name, description, document, created_at, updated_at)
            VALUES ('grant-administrator-access', 'AdministratorAccess',
                'Full access to all operations',
                '{\"Version\":\"2012-10-17\",\"Statement\":[{\"Effect\":\"Allow\",\"Action\":[\"*\"],\"Resource\":[\"*\"]}]}',
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now'));

            INSERT INTO grants (grant_id, name, description, document, created_at, updated_at)
            VALUES ('grant-s3-full-access', 'S3FullAccess',
                'Full access to S3 operations',
                '{\"Version\":\"2012-10-17\",\"Statement\":[{\"Effect\":\"Allow\",\"Action\":[\"s3:*\"],\"Resource\":[\"*\"]}]}',
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now'));

            INSERT INTO grants (grant_id, name, description, document, created_at, updated_at)
            VALUES ('grant-s3-read-only', 'S3ReadOnlyAccess',
                'Read-only access to S3 operations',
                '{\"Version\":\"2012-10-17\",\"Statement\":[{\"Effect\":\"Allow\",\"Action\":[\"s3:GetObject\",\"s3:ListBucket\",\"s3:ListAllMyBuckets\",\"s3:GetBucketLocation\",\"s3:GetBucketEncryption\"],\"Resource\":[\"*\"]}]}',
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now'));

            -- Attach AdministratorAccess to root user
            INSERT INTO user_grants (user_id, grant_id)
            VALUES ('root', 'grant-administrator-access');

            -- Ownership tracking
            ALTER TABLE buckets ADD COLUMN owner TEXT NOT NULL DEFAULT 'root';
            ALTER TABLE objects ADD COLUMN owner TEXT NOT NULL DEFAULT 'root';

            -- Link credentials to users (existing creds become root's)
            ALTER TABLE credentials ADD COLUMN user_id TEXT NOT NULL DEFAULT 'root';
        ",
    },
    Migration {
        version: 9,
        description: "Add object versioning support",
        sql: "
            -- Recreate objects table with versioning columns.
            -- SQLite cannot ALTER TABLE to drop a primary key, so we recreate.
            CREATE TABLE objects_new (
                bucket               TEXT NOT NULL,
                key                  TEXT NOT NULL,
                version_id           TEXT,
                blob_id              TEXT NOT NULL DEFAULT '',
                size                 INTEGER NOT NULL DEFAULT 0,
                etag                 TEXT NOT NULL DEFAULT '',
                content_type         TEXT,
                last_modified        TEXT NOT NULL,
                metadata             TEXT NOT NULL DEFAULT '{}',
                encryption_algorithm TEXT,
                encryption_key_id    TEXT,
                owner                TEXT NOT NULL DEFAULT 'root',
                is_latest            INTEGER NOT NULL DEFAULT 1,
                is_delete_marker     INTEGER NOT NULL DEFAULT 0
            );

            INSERT INTO objects_new (bucket, key, version_id, blob_id, size, etag,
                content_type, last_modified, metadata, encryption_algorithm,
                encryption_key_id, owner, is_latest, is_delete_marker)
            SELECT bucket, key, NULL, blob_id, size, etag, content_type,
                last_modified, metadata, encryption_algorithm, encryption_key_id,
                owner, 1, 0
            FROM objects;

            DROP TABLE objects;
            ALTER TABLE objects_new RENAME TO objects;

            -- Enforce exactly one is_latest=1 row per (bucket, key).
            CREATE UNIQUE INDEX idx_objects_latest
                ON objects(bucket, key) WHERE is_latest = 1;

            -- Fast version listing by key.
            CREATE INDEX idx_objects_versions
                ON objects(bucket, key, last_modified DESC);
        ",
    },
    Migration {
        version: 10,
        description: "Add server_config, audit_log, and metrics_snapshot tables",
        sql: "
            CREATE TABLE server_config (
                config_key   TEXT PRIMARY KEY NOT NULL,
                config_value TEXT NOT NULL,
                updated_at   TEXT NOT NULL
            );

            CREATE TABLE audit_log (
                id              INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp       TEXT NOT NULL,
                request_id      TEXT NOT NULL,
                operation       TEXT NOT NULL,
                bucket          TEXT,
                key             TEXT,
                version_id      TEXT,
                user_id         TEXT,
                access_key_id   TEXT,
                source_ip       TEXT,
                http_method     TEXT NOT NULL,
                http_status     INTEGER NOT NULL,
                error_code      TEXT,
                bytes_sent      INTEGER NOT NULL DEFAULT 0,
                bytes_received  INTEGER NOT NULL DEFAULT 0,
                duration_ms     INTEGER NOT NULL DEFAULT 0,
                user_agent      TEXT
            );

            CREATE INDEX idx_audit_log_timestamp ON audit_log(timestamp);
            CREATE INDEX idx_audit_log_bucket ON audit_log(bucket, timestamp);
            CREATE INDEX idx_audit_log_user ON audit_log(user_id, timestamp);
            CREATE INDEX idx_audit_log_operation ON audit_log(operation, timestamp);

            CREATE TABLE metrics_snapshot (
                id                   INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp            TEXT NOT NULL,
                bucket_count         INTEGER NOT NULL,
                object_count         INTEGER NOT NULL,
                total_size_bytes     INTEGER NOT NULL,
                disk_total_bytes     INTEGER,
                disk_available_bytes INTEGER,
                active_connections   INTEGER NOT NULL DEFAULT 0
            );

            CREATE INDEX idx_metrics_snapshot_timestamp ON metrics_snapshot(timestamp);
        ",
    },
    Migration {
        version: 11,
        description: "Add object_tags and bucket_tags tables",
        sql: "
            CREATE TABLE object_tags (
                bucket     TEXT NOT NULL,
                key        TEXT NOT NULL,
                version_id TEXT NOT NULL DEFAULT '',
                tag_key    TEXT NOT NULL,
                tag_value  TEXT NOT NULL,
                PRIMARY KEY (bucket, key, version_id, tag_key)
            );

            CREATE TABLE bucket_tags (
                bucket    TEXT NOT NULL,
                tag_key   TEXT NOT NULL,
                tag_value TEXT NOT NULL,
                PRIMARY KEY (bucket, tag_key)
            );
        ",
    },
    Migration {
        version: 12,
        description: "Add Object Lock columns to objects table",
        sql: "
            ALTER TABLE objects ADD COLUMN retention_mode TEXT;
            ALTER TABLE objects ADD COLUMN retain_until_date TEXT;
            ALTER TABLE objects ADD COLUMN legal_hold_status TEXT;
        ",
    },
    Migration {
        version: 13,
        description: "Add storage_class and checksum columns; add checksum and last_modified to parts; add checksum_algorithm to multipart_uploads",
        sql: "
            ALTER TABLE objects ADD COLUMN storage_class TEXT NOT NULL DEFAULT 'STANDARD';
            ALTER TABLE objects ADD COLUMN checksum_algorithm TEXT;
            ALTER TABLE objects ADD COLUMN checksum_value TEXT;
            ALTER TABLE parts ADD COLUMN checksum_value TEXT;
            ALTER TABLE parts ADD COLUMN last_modified TEXT;
            ALTER TABLE multipart_uploads ADD COLUMN checksum_algorithm TEXT;
        ",
    },
    Migration {
        version: 14,
        description: "Add notification_events table for event log and delivery tracking",
        sql: "
            CREATE TABLE IF NOT EXISTS notification_events (
                id                TEXT PRIMARY KEY,
                bucket            TEXT NOT NULL,
                key               TEXT NOT NULL,
                event_name        TEXT NOT NULL,
                event_time        TEXT NOT NULL,
                payload           TEXT NOT NULL,
                destination_url   TEXT NOT NULL,
                configuration_id  TEXT NOT NULL,
                delivery_status   TEXT NOT NULL DEFAULT 'pending',
                delivery_attempts INTEGER NOT NULL DEFAULT 0,
                last_error        TEXT,
                created_at        TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_notification_events_bucket ON notification_events(bucket);
            CREATE INDEX IF NOT EXISTS idx_notification_events_status ON notification_events(delivery_status);
            CREATE INDEX IF NOT EXISTS idx_notification_events_created ON notification_events(created_at);
        ",
    },
    Migration {
        version: 15,
        description: "Add connector_type column to notification_events for modular connector support",
        sql: "
            ALTER TABLE notification_events ADD COLUMN connector_type TEXT NOT NULL DEFAULT 'webhook';
        ",
    },
    Migration {
        version: 16,
        description: "Create presigned_urls table for tracking generated presigned URLs",
        sql: "
            CREATE TABLE presigned_urls (
                id               TEXT PRIMARY KEY NOT NULL,
                bucket           TEXT NOT NULL,
                key              TEXT NOT NULL,
                method           TEXT NOT NULL DEFAULT 'GET',
                expires_seconds  INTEGER NOT NULL,
                created_at       TEXT NOT NULL,
                expires_at       TEXT NOT NULL,
                access_key_id    TEXT NOT NULL
            );
            CREATE INDEX idx_presigned_urls_bucket ON presigned_urls(bucket);
            CREATE INDEX idx_presigned_urls_expires ON presigned_urls(expires_at);
            CREATE INDEX idx_presigned_urls_bucket_key ON presigned_urls(bucket, key);
        ",
    },
    Migration {
        version: 17,
        description: "Add replication journal and replication_status on objects",
        // `replication_status` is NULL for unreplicated objects, or one of
        // PENDING / COMPLETED / FAILED / REPLICA (the last for incoming replicas).
        sql: "
            ALTER TABLE objects ADD COLUMN replication_status TEXT;

            CREATE TABLE replication_journal (
                id                   TEXT PRIMARY KEY NOT NULL,
                bucket               TEXT NOT NULL,
                key                  TEXT NOT NULL,
                version_id           TEXT,
                rule_id              TEXT NOT NULL,
                event_type           TEXT NOT NULL,
                destination_endpoint TEXT NOT NULL,
                destination_bucket   TEXT NOT NULL,
                status               TEXT NOT NULL DEFAULT 'pending',
                attempts             INTEGER NOT NULL DEFAULT 0,
                last_error           TEXT,
                next_retry_at        TEXT NOT NULL,
                created_at           TEXT NOT NULL,
                updated_at           TEXT NOT NULL
            );
            CREATE INDEX idx_replication_journal_claim
                ON replication_journal(status, next_retry_at);
            CREATE INDEX idx_replication_journal_bucket
                ON replication_journal(bucket, created_at);
            CREATE INDEX idx_replication_journal_updated
                ON replication_journal(updated_at);
        ",
    },
    Migration {
        version: 18,
        description: "Add node-local monotonic seq to objects (cluster anti-entropy changed-since cursor)",
        // `seq` is a per-node monotonic write counter, NOT a replicated field of
        // ObjectRecord: every local write (incl. apply_remote_object) stamps it
        // from the dedicated `object_seq` counter, so a peer's changed-since
        // manifest pulls exactly the rows written since its last visit.
        //
        // The counter is a standalone table, NOT MAX(seq)+1: rewriting the
        // highest-seq object would DELETE+INSERT it, dropping MAX below a
        // caught-up peer's cursor and hiding the rewrite. A monotonic counter
        // immune to deletes (the PG side uses an `object_seq` counter table too)
        // avoids that. Existing rows are backfilled with distinct positive seqs
        // (via rowid) so a from-zero manifest scan (seq > 0) returns them, and
        // the counter starts above them.
        sql: "
            ALTER TABLE objects ADD COLUMN seq INTEGER NOT NULL DEFAULT 0;
            UPDATE objects SET seq = rowid;
            CREATE INDEX idx_objects_seq ON objects(seq);
            CREATE TABLE object_seq (value INTEGER NOT NULL);
            INSERT INTO object_seq (value) VALUES ((SELECT COALESCE(MAX(seq), 0) FROM objects));
        ",
    },
    Migration {
        version: 19,
        description: "Add is_tombstone to objects (cluster hard-delete convergence)",
        // In clustered deployments a hard delete marks the row is_tombstone=1
        // (blob cleared) instead of removing it, so the deletion propagates via
        // the manifest and is not resurrected by anti-entropy. Tombstones are
        // invisible to S3 reads (recompute_is_latest excludes them) and GC'd
        // after a grace period. Single-node deployments never set it.
        sql: "ALTER TABLE objects ADD COLUMN is_tombstone INTEGER NOT NULL DEFAULT 0;",
    },
    Migration {
        version: 20,
        description: "Add updated_at to credentials/users/teams (cluster control-plane LWW reconcile)",
        // Last-write timestamp for last-writer-wins reconciliation of the
        // control plane via the periodic full-snapshot merge. It is NOT carried
        // in the in-memory Credential/User/Team structs: it is a DB column
        // maintained on every write and shipped only in the control-snapshot
        // wire entry. Existing rows backfill to created_at (grants/bucket_config/
        // server_config already carry updated_at). The literal DEFAULT '' is only
        // a transient placeholder for the ADD COLUMN step; every writer
        // (put_*/update_*/apply_remote_*) sets updated_at explicitly.
        sql: "
            ALTER TABLE credentials ADD COLUMN updated_at TEXT NOT NULL DEFAULT '';
            UPDATE credentials SET updated_at = created_at;
            ALTER TABLE users ADD COLUMN updated_at TEXT NOT NULL DEFAULT '';
            UPDATE users SET updated_at = created_at;
            ALTER TABLE teams ADD COLUMN updated_at TEXT NOT NULL DEFAULT '';
            UPDATE teams SET updated_at = created_at;
        ",
    },
    Migration {
        version: 21,
        description: "Add control_tombstones table (cluster control-plane delete convergence)",
        // A hard delete of a control-plane entity leaves a tombstone here so the
        // deletion propagates via the control-snapshot reconcile and is not
        // resurrected by a peer that still holds the live row. Reconcile-only:
        // reads of the entities are unaffected. GC'd after a grace window.
        sql: "
            CREATE TABLE control_tombstones (
                entity_type TEXT NOT NULL,
                entity_key  TEXT NOT NULL,
                deleted_at  TEXT NOT NULL,
                PRIMARY KEY (entity_type, entity_key)
            );
        ",
    },
    Migration {
        version: 22,
        description: "Add updated_at to grant attachments, memberships and bucket_tags (R5 control reconcile)",
        // HA hardening (TD-016): these families join the control-snapshot
        // LWW reconcile, which needs a last-write timestamp per row
        // (bucket_config and server_config already carry one). The join tables
        // have no created_at to backfill from, so existing rows backfill to
        // "now": a pre-upgrade attach loses only against changes made AFTER
        // the upgrade, and no tombstones exist yet for these families that it
        // could spuriously beat. The literal DEFAULT '' is a transient
        // placeholder for the ADD COLUMN step; every writer sets updated_at
        // explicitly.
        sql: "
            ALTER TABLE user_grants ADD COLUMN updated_at TEXT NOT NULL DEFAULT '';
            UPDATE user_grants SET updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now');
            ALTER TABLE team_grants ADD COLUMN updated_at TEXT NOT NULL DEFAULT '';
            UPDATE team_grants SET updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now');
            ALTER TABLE team_members ADD COLUMN updated_at TEXT NOT NULL DEFAULT '';
            UPDATE team_members SET updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now');
            ALTER TABLE bucket_tags ADD COLUMN updated_at TEXT NOT NULL DEFAULT '';
            UPDATE bucket_tags SET updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now');
        ",
    },
    Migration {
        version: 23,
        description: "Add lock_updated_at to objects (N2: lock-state LWW dimension)",
        // HA hardening, lock-state ordering: retention/legal-hold changes are the
        // only in-place row updates that do not bump last_modified (matching
        // S3), so two copies of the same version can differ ONLY in lock state
        // while their LWW key ties. Without an ordering, whichever copy is
        // applied later wins: a node re-pulling a peer's full manifest after a
        // restart re-applies the stale lock-free copy over a newer lock state,
        // and the rewrite's fresh seq propagates the regression cluster-wide.
        // Lock mutations now stamp this column and the apply guards use it as
        // the equal-timestamp tiebreak. NULL = the lock state never changed;
        // existing rows stay NULL (any post-upgrade lock change beats them).
        sql: "
            ALTER TABLE objects ADD COLUMN lock_updated_at TEXT;
        ",
    },
    Migration {
        version: 24,
        description: "Create maintenance_jobs and maintenance_job_logs (Phase 30)",
        // Phase 30: console/CLI-driven long-running maintenance operations
        // (re-encryption, metadata-backend migration, topology migration) are
        // tracked here so progress survives restarts and is observable. One job
        // runs at a time; the worker commits progress per item.
        sql: "
            CREATE TABLE maintenance_jobs (
                id           TEXT PRIMARY KEY NOT NULL,
                type         TEXT NOT NULL,
                status       TEXT NOT NULL,
                mode         TEXT NOT NULL,
                params       TEXT NOT NULL DEFAULT '{}',
                total        INTEGER NOT NULL DEFAULT 0,
                done         INTEGER NOT NULL DEFAULT 0,
                rate         REAL NOT NULL DEFAULT 0,
                last_error   TEXT,
                created_at   TEXT NOT NULL,
                updated_at   TEXT NOT NULL,
                started_at   TEXT,
                finished_at  TEXT
            );
            CREATE INDEX idx_maintenance_jobs_status ON maintenance_jobs(status);
            CREATE INDEX idx_maintenance_jobs_created ON maintenance_jobs(created_at DESC);
            CREATE TABLE maintenance_job_logs (
                job_id   TEXT NOT NULL,
                ts       TEXT NOT NULL,
                level    TEXT NOT NULL,
                message  TEXT NOT NULL
            );
            CREATE INDEX idx_maintenance_job_logs_job ON maintenance_job_logs(job_id, ts DESC);
        ",
    },
    Migration {
        version: 25,
        description: "Add content_updated_at to objects (Phase 30: re-encryption LWW dimension)",
        // Phase 30 (TD-021): re-encryption rewrites a row's blob/algorithm/key
        // in place WITHOUT bumping last_modified (the plaintext is unchanged),
        // exactly like a lock-state change. Reusing lock_updated_at as the tie
        // dimension made the two clobber each other during anti-entropy: a
        // re-encryption could revert a newer lock state and vice versa. This
        // column is the content register's own timestamp so apply_remote_object
        // can merge the lock columns (by lock_updated_at) and the content
        // columns (by content_updated_at) independently. NULL = never
        // re-encrypted; existing rows stay NULL (any post-upgrade re-encryption
        // beats them).
        sql: "
            ALTER TABLE objects ADD COLUMN content_updated_at TEXT;
        ",
    },
    Migration {
        version: 26,
        description: "Drop credentials.admin (privileges belong to the user, not the credential)",
        // The `admin` flag was a pre-RBAC leftover, already ignored for non-root
        // users (they are authorized through their grants). The only place still
        // reading it was the admin gate's root branch, which made every
        // credential minted through POST /admin/users/{id}/credentials unusable:
        // created for root, therefore not grant-evaluated, but admin=false,
        // therefore denied on every /admin/* route.
        //
        // The gate now mirrors S3 authorization: root passes by identity,
        // everyone else by grants. Root credentials that carried admin=false
        // gain admin access, which is the point of the fix; non-root credentials
        // lose nothing, since the flag was already ignored for them.
        sql: "
            ALTER TABLE credentials DROP COLUMN admin;
        ",
    },
    Migration {
        version: 27,
        description: "Add initiator to multipart_uploads (TD-042: ListParts / ListMultipartUploads owner)",
        // Uploads in flight at upgrade time keep the `root` default: who
        // started them was never recorded.
        sql: "
            ALTER TABLE multipart_uploads ADD COLUMN initiator TEXT NOT NULL DEFAULT 'root';
        ",
    },
    Migration {
        version: 28,
        description: "Add objects.parts and multipart_uploads.checksum_type (TD-046: multipart checksum and part layout)",
        // `parts` is the JSON layout of an object assembled by
        // CompleteMultipartUpload ([{part_number, size, checksum}]); NULL for
        // any other object and for multipart objects completed earlier.
        // `checksum_type` is COMPOSITE or FULL_OBJECT as chosen at
        // CreateMultipartUpload; NULL means the default of the algorithm.
        sql: "
            ALTER TABLE objects ADD COLUMN parts TEXT;
            ALTER TABLE multipart_uploads ADD COLUMN checksum_type TEXT;
        ",
    },
    Migration {
        version: 29,
        description: "Granular S3 actions: migrate grants, widen S3ReadOnlyAccess",
        // Bucket subresources and object tagging, versions, retention, ... now
        // have their own AWS actions instead of riding on ListBucket /
        // CreateBucket / GetObject. Stored grants are rewritten by
        // `policy::migrate_legacy_actions` (see `run_migrations`): Deny
        // statements keep their reach, Allow statements are not widened, and
        // the old bucket-encryption names become the AWS ones. The built-in
        // S3ReadOnlyAccess (not editable by users) gains the read actions of
        // everything it could read before.
        //
        // updated_at is left alone: every node of a cluster runs the same
        // rewrite, so the copies stay identical.
        sql: "
            UPDATE grants SET document = '{\"Version\":\"2012-10-17\",\"Statement\":[{\"Effect\":\"Allow\",\"Action\":[\"s3:ListAllMyBuckets\",\"s3:ListBucket\",\"s3:ListBucketVersions\",\"s3:ListBucketMultipartUploads\",\"s3:GetBucketLocation\",\"s3:GetEncryptionConfiguration\",\"s3:GetBucketVersioning\",\"s3:GetLifecycleConfiguration\",\"s3:GetBucketTagging\",\"s3:GetReplicationConfiguration\",\"s3:GetBucketNotification\",\"s3:GetBucketObjectLockConfiguration\",\"arca:GetBucketCompression\",\"s3:GetObject\",\"s3:GetObjectVersion\",\"s3:GetObjectAttributes\",\"s3:GetObjectVersionAttributes\",\"s3:GetObjectTagging\",\"s3:GetObjectVersionTagging\",\"s3:GetObjectRetention\",\"s3:GetObjectLegalHold\",\"s3:ListMultipartUploadParts\"],\"Resource\":[\"*\"]}]}'
            WHERE grant_id = 'grant-s3-read-only';
        ",
    },
    Migration {
        version: 30,
        description: "Remove the configuration and uploads of deleted buckets",
        // DeleteBucket used to keep them, so a bucket recreated with the same
        // name inherited them, lifecycle expiration rules included. The part
        // blobs of these uploads become unreferenced: blob GC (or `arca gc`)
        // reclaims them.
        sql: "
            DELETE FROM parts WHERE upload_id IN
                (SELECT upload_id FROM multipart_uploads WHERE bucket NOT IN (SELECT name FROM buckets));
            DELETE FROM multipart_uploads WHERE bucket NOT IN (SELECT name FROM buckets);
            DELETE FROM bucket_config WHERE bucket NOT IN (SELECT name FROM buckets);
        ",
    },
    Migration {
        version: 31,
        description: "Add tags_updated_at to objects (tag convergence in a cluster)",
        // When the tags of the row's version last changed: orders two copies
        // of the tags across nodes, as lock_updated_at does for the lock state.
        sql: "ALTER TABLE objects ADD COLUMN tags_updated_at TEXT;",
    },
    Migration {
        version: 32,
        description: "Add trace_id to audit_log (OpenTelemetry)",
        // NULL when the request was not traced.
        sql: "ALTER TABLE audit_log ADD COLUMN trace_id TEXT;",
    },
];

/// Ensures the `_migrations` tracking table exists.
fn ensure_migrations_table(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS _migrations (
            version     INTEGER PRIMARY KEY NOT NULL,
            description TEXT NOT NULL,
            applied_at  TEXT NOT NULL
        )",
    )
}

/// Returns the current (highest applied) migration version, or 0 if none.
fn current_version(conn: &Connection) -> rusqlite::Result<u32> {
    conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM _migrations",
        [],
        |row| row.get(0),
    )
}

/// The migration that introduced the granular S3 actions.
const GRANULAR_ACTIONS_VERSION: u32 = 29;

/// Rewrites every stored grant with `policy::migrate_legacy_actions`, so that
/// the granular S3 actions neither widen an Allow nor narrow a Deny.
fn migrate_legacy_grants(conn: &Connection) -> rusqlite::Result<()> {
    let grants: Vec<(String, String)> = conn
        .prepare("SELECT grant_id, document FROM grants")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (grant_id, document) in grants {
        let mut doc = match arca_core::policy::parse_policy_document(&document) {
            Ok(doc) => doc,
            Err(e) => {
                tracing::warn!(grant_id, error = %e, "Grant document not migrated: unparsable");
                continue;
            }
        };
        if arca_core::policy::migrate_legacy_actions(&mut doc) {
            let json = serde_json::to_string(&doc)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            conn.execute(
                "UPDATE grants SET document = ?1 WHERE grant_id = ?2",
                rusqlite::params![json, grant_id],
            )?;
            tracing::info!(grant_id, "Grant migrated to the granular S3 actions");
        }
    }
    Ok(())
}

/// Applies all pending migrations to the database.
///
/// This function is meant to be called on a synchronous `rusqlite::Connection`
/// (inside `tokio_rusqlite::Connection::call`).
pub fn run_migrations(conn: &Connection) -> rusqlite::Result<()> {
    ensure_migrations_table(conn)?;
    let current = current_version(conn)?;

    for migration in MIGRATIONS {
        if migration.version <= current {
            continue;
        }

        tracing::info!(
            version = migration.version,
            description = migration.description,
            "Applying migration"
        );

        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(migration.sql)?;
        if migration.version == GRANULAR_ACTIONS_VERSION {
            migrate_legacy_grants(&tx)?;
        }
        tx.execute(
            "INSERT INTO _migrations (version, description, applied_at) VALUES (?1, ?2, ?3)",
            params![
                migration.version,
                migration.description,
                chrono::Utc::now().to_rfc3339(),
            ],
        )?;
        tx.commit()?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_memory_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL").unwrap();
        conn
    }

    #[test]
    fn migrations_on_fresh_db() {
        let conn = open_memory_db();
        run_migrations(&conn).unwrap();

        let version = current_version(&conn).unwrap();
        assert_eq!(version, 32);

        // Verify credentials table exists
        let count: u32 = conn
            .query_row("SELECT COUNT(*) FROM credentials", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);

        // Verify buckets table exists
        let count: u32 = conn
            .query_row("SELECT COUNT(*) FROM buckets", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);

        // Verify objects table exists
        let count: u32 = conn
            .query_row("SELECT COUNT(*) FROM objects", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);

        // Verify multipart_uploads table exists
        let count: u32 = conn
            .query_row("SELECT COUNT(*) FROM multipart_uploads", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);

        // Verify parts table exists
        let count: u32 = conn
            .query_row("SELECT COUNT(*) FROM parts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);

        // Verify notification_events table exists
        let count: u32 = conn
            .query_row("SELECT COUNT(*) FROM notification_events", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn migrations_idempotent() {
        let conn = open_memory_db();
        run_migrations(&conn).unwrap();
        run_migrations(&conn).unwrap();

        let version = current_version(&conn).unwrap();
        assert_eq!(version, 32);

        let count: u32 = conn
            .query_row("SELECT COUNT(*) FROM _migrations", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 32);
    }

    /// v30 removes what buckets deleted by earlier versions left behind.
    #[test]
    fn orphaned_bucket_children_are_removed() {
        let conn = open_memory_db();
        run_migrations(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO buckets (name, created_at) VALUES ('live', 'now');
             INSERT INTO bucket_config (bucket, config_key, config_value, updated_at)
                VALUES ('live', 'lifecycle', 'x', 'now'), ('gone', 'lifecycle', 'x', 'now');
             INSERT INTO multipart_uploads (upload_id, bucket, key, initiated_at)
                VALUES ('u-live', 'live', 'k', 'now'), ('u-gone', 'gone', 'k', 'now');
             INSERT INTO parts (upload_id, part_number, blob_id, size, etag)
                VALUES ('u-live', 1, 'p1', 1, 'e'), ('u-gone', 1, 'p2', 1, 'e');",
        )
        .unwrap();
        let v30 = MIGRATIONS.iter().find(|m| m.version == 30).unwrap();
        conn.execute_batch(v30.sql).unwrap();

        let rows = |sql: &str| -> Vec<String> {
            conn.prepare(sql).unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
        };
        assert_eq!(rows("SELECT bucket FROM bucket_config"), ["live"]);
        assert_eq!(rows("SELECT upload_id FROM multipart_uploads"), ["u-live"]);
        assert_eq!(rows("SELECT upload_id FROM parts"), ["u-live"]);
    }

    fn grant_actions(conn: &Connection, grant_id: &str) -> Vec<String> {
        let doc: String = conn
            .query_row("SELECT document FROM grants WHERE grant_id = ?1", [grant_id], |r| r.get(0))
            .unwrap();
        let doc = arca_core::policy::parse_policy_document(&doc).unwrap();
        doc.statement.into_iter().flat_map(|s| s.action).collect()
    }

    /// S3ReadOnlyAccess must keep reading what it read when ListBucket and
    /// GetObject covered every subresource, and validate as a grant.
    #[test]
    fn read_only_grant_has_every_read_action() {
        let conn = open_memory_db();
        run_migrations(&conn).unwrap();
        let actions = grant_actions(&conn, "grant-s3-read-only");
        assert_eq!(actions, arca_core::policy::actions::S3_READ_ONLY);
        assert!(actions.iter().all(|a| arca_core::policy::actions::is_valid_action(a)));
    }

    /// A grant written before v29 keeps its bucket-encryption permissions
    /// under the AWS names (the details are tested in arca-core).
    #[test]
    fn old_encryption_actions_are_renamed() {
        let conn = open_memory_db();
        run_migrations(&conn).unwrap();
        conn.execute(
            "INSERT INTO grants (grant_id, name, description, document, created_at, updated_at)
             VALUES ('g-old', 'old', '', ?1, 'now', 'now')",
            [r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":["s3:GetBucketEncryption","s3:PutBucketEncryption","s3:DeleteBucketEncryption","s3:GetObject"],"Resource":["*"]}]}"#],
        )
        .unwrap();
        migrate_legacy_grants(&conn).unwrap();
        assert_eq!(
            grant_actions(&conn, "g-old"),
            ["s3:GetEncryptionConfiguration", "s3:PutEncryptionConfiguration", "s3:GetObject"]
        );
    }
}

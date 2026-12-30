//! PostgreSQL-backed storage for Arca.
//!
//! Uses `sqlx-core` / `sqlx-postgres` with an async connection pool for concurrent access.
//! Schema migrations are applied automatically at startup.

mod audit;
mod control_snapshot;
mod control_tombstone;
mod credential;
mod grant;
mod maintenance;
mod metadata;
mod metrics;
mod notification;
mod presigned_url;
mod replication;
mod server_config;
mod team;
pub(crate) mod user;
mod write_gate;

use std::sync::atomic::{AtomicBool, Ordering};

use arca_core::error::ArcaError;
use sqlx_core::row::Row;

/// Async wrapper around a PostgreSQL connection pool.
pub struct PgStore {
    pool: sqlx_postgres::PgPool,
    /// When true (clustered deployments), a hard delete leaves a tombstone row
    /// instead of removing it (see [`crate::sqlite::SqliteStore`] for rationale).
    /// Also selects the write gate ([`write_gate`]). Set once at startup via
    /// [`PgStore::set_cluster_mode`].
    cluster_mode: AtomicBool,
}

/// A single migration step.
struct Migration {
    version: i32,
    description: &'static str,
    sql: &'static str,
}

/// All known PostgreSQL migrations.
const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        description: "Initial schema (equivalent to SQLite v1-v13)",
        sql: include_str!("migrations/0001_initial_schema.sql"),
    },
    Migration {
        version: 2,
        description: "Add connector_type column to notification_events",
        sql: include_str!("migrations/0002_notification_connector_type.sql"),
    },
    Migration {
        version: 3,
        description: "Create presigned_urls tracking table",
        sql: include_str!("migrations/0003_presigned_urls.sql"),
    },
    Migration {
        version: 4,
        description: "Add replication journal and replication_status on objects",
        sql: include_str!("migrations/0004_replication.sql"),
    },
    Migration {
        version: 5,
        description: "Add node-local monotonic seq to objects (cluster anti-entropy changed-since cursor)",
        sql: include_str!("migrations/0005_cluster_seq.sql"),
    },
    Migration {
        version: 6,
        description: "Add is_tombstone to objects (cluster hard-delete convergence)",
        sql: include_str!("migrations/0006_tombstones.sql"),
    },
    Migration {
        version: 7,
        description: "Add updated_at to credentials/users/teams (cluster control-plane LWW reconcile)",
        sql: include_str!("migrations/0007_control_updated_at.sql"),
    },
    Migration {
        version: 8,
        description: "Add control_tombstones table (cluster control-plane delete convergence)",
        sql: include_str!("migrations/0008_control_tombstones.sql"),
    },
    Migration {
        version: 9,
        description: "Replace the objects_seq sequence with a commit-ordered object_seq counter (review §2.2)",
        sql: include_str!("migrations/0009_commit_ordered_seq.sql"),
    },
    Migration {
        version: 10,
        description: "Add updated_at to grant attachments, memberships and bucket_tags (R5 control reconcile)",
        sql: include_str!("migrations/0010_control_reconcile_families.sql"),
    },
    Migration {
        version: 11,
        description: "Add lock_updated_at to objects (N2: lock-state LWW dimension)",
        sql: include_str!("migrations/0011_lock_updated_at.sql"),
    },
    Migration {
        version: 12,
        description: "Create maintenance_jobs and maintenance_job_logs (Phase 30)",
        sql: include_str!("migrations/0012_maintenance_jobs.sql"),
    },
    Migration {
        version: 13,
        description: "Add content_updated_at to objects (Phase 30: re-encryption LWW dimension, TD-021)",
        sql: include_str!("migrations/0013_content_updated_at.sql"),
    },
    Migration {
        version: 14,
        description: "Drop credentials.admin (privileges belong to the user, not the credential)",
        sql: include_str!("migrations/0014_drop_credential_admin.sql"),
    },
    Migration {
        version: 15,
        description: "Add initiator to multipart_uploads (TD-042: ListParts / ListMultipartUploads owner)",
        sql: include_str!("migrations/0015_multipart_initiator.sql"),
    },
    Migration {
        version: 16,
        description: "Add objects.parts and multipart_uploads.checksum_type (TD-046: multipart checksum and part layout)",
        sql: include_str!("migrations/0016_multipart_checksum.sql"),
    },
    Migration {
        version: 17,
        description: "COLLATE \"C\" on bucket names, keys, version ids and upload ids (S3 byte order on any database locale)",
        sql: include_str!("migrations/0017_byte_order_collation.sql"),
    },
    Migration {
        version: 18,
        description: "Add the object_seq_local sequence (single-node write gate, decision H13)",
        sql: include_str!("migrations/0018_local_object_seq.sql"),
    },
    Migration {
        version: 19,
        description: "Granular S3 actions: migrate grants, widen S3ReadOnlyAccess",
        sql: include_str!("migrations/0019_granular_s3_actions.sql"),
    },
    Migration {
        version: 20,
        description: "Remove the configuration and uploads of deleted buckets",
        sql: include_str!("migrations/0020_orphaned_bucket_children.sql"),
    },
    Migration {
        version: 21,
        description: "Add tags_updated_at to objects (tag convergence in a cluster)",
        sql: include_str!("migrations/0021_object_tags_updated_at.sql"),
    },
    Migration {
        version: 22,
        description: "Add trace_id to audit_log (OpenTelemetry trace of the request)",
        sql: include_str!("migrations/0022_audit_trace_id.sql"),
    },
];

impl PgStore {
    /// Connects to PostgreSQL and applies pending migrations.
    // TECHDEBT(TD-060): sqlx is built without a TLS feature, so this
    // connection is always plaintext and `sslmode=require` fails.
    pub async fn open(connection_string: &str, max_connections: u32) -> Result<Self, ArcaError> {
        let pool = sqlx_postgres::PgPoolOptions::new()
            .max_connections(max_connections)
            .connect(connection_string)
            .await
            .map_err(|e| ArcaError::Internal(format!("connecting to PostgreSQL: {e}")))?;

        run_migrations(&pool).await?;
        write_gate::reconcile_object_seq(&pool).await?;

        tracing::info!("PostgreSQL database ready");
        Ok(Self { pool, cluster_mode: AtomicBool::new(false) })
    }

    /// Enables cluster mode: hard deletes leave tombstone rows instead of
    /// removing them, and object writes take the commit-ordered seq counter
    /// instead of the per-key gate ([`write_gate`]). Called once at startup
    /// when `[cluster].enabled`, by the server and by the offline tools alike.
    pub fn set_cluster_mode(&self, on: bool) {
        self.cluster_mode.store(on, Ordering::Relaxed);
    }

    /// Whether hard deletes should tombstone (cluster mode) rather than remove.
    pub(crate) fn cluster_mode(&self) -> bool {
        self.cluster_mode.load(Ordering::Relaxed)
    }

    /// The connection pool. Used by the backend-migration copier
    /// ([`crate::migration`]) which issues dynamic per-table SQL.
    pub(crate) fn pool(&self) -> &sqlx_postgres::PgPool {
        &self.pool
    }
}

/// The error of a statement that can hit a unique constraint. It is worded as
/// SQLite words it, which is how the admin handlers recognise a name already
/// taken; PostgreSQL's own message depends on the server's language.
fn unique_or_internal(context: &str, e: sqlx_core::Error) -> ArcaError {
    let unique = e.as_database_error().is_some_and(|db| db.is_unique_violation());
    let detail = if unique { "UNIQUE constraint failed: " } else { "" };
    ArcaError::Internal(format!("{context}: {detail}{e}"))
}

/// Ensures the `_migrations` tracking table exists.
async fn ensure_migrations_table(pool: &sqlx_postgres::PgPool) -> Result<(), ArcaError> {
    sqlx_core::query::query(
        "CREATE TABLE IF NOT EXISTS _migrations (
            version     INTEGER PRIMARY KEY NOT NULL,
            description TEXT NOT NULL,
            applied_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )",
    )
    .execute(pool)
    .await
    .map_err(|e| ArcaError::Internal(format!("creating migrations table: {e}")))?;
    Ok(())
}

/// Returns the current (highest applied) migration version, or 0 if none.
async fn current_version(pool: &sqlx_postgres::PgPool) -> Result<i32, ArcaError> {
    let row = sqlx_core::query::query(
        "SELECT COALESCE(MAX(version), 0) FROM _migrations",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| ArcaError::Internal(format!("reading migration version: {e}")))?;
    let version: i32 = row.get(0);
    Ok(version)
}

/// Applies all pending migrations.
/// The migration that introduced the granular S3 actions.
const GRANULAR_ACTIONS_VERSION: i32 = 19;

/// Rewrites every stored grant with `policy::migrate_legacy_actions`, so that
/// the granular S3 actions neither widen an Allow nor narrow a Deny (same as
/// SQLite migration 29).
async fn migrate_legacy_grants(
    tx: &mut sqlx_core::transaction::Transaction<'_, sqlx_postgres::Postgres>,
) -> Result<(), ArcaError> {
    use sqlx_core::row::Row;
    let rows = sqlx_core::query::query("SELECT grant_id, document::text FROM grants")
        .fetch_all(&mut **tx)
        .await
        .map_err(|e| ArcaError::Internal(format!("reading grants to migrate: {e}")))?;
    for row in rows {
        let grant_id: String = row.get(0);
        let document: String = row.get(1);
        let mut doc = match arca_core::policy::parse_policy_document(&document) {
            Ok(doc) => doc,
            Err(e) => {
                tracing::warn!(grant_id, error = %e, "Grant document not migrated: unparsable");
                continue;
            }
        };
        if arca_core::policy::migrate_legacy_actions(&mut doc) {
            let json = serde_json::to_string(&doc)
                .map_err(|e| ArcaError::Internal(format!("serializing grant {grant_id}: {e}")))?;
            sqlx_core::query::query("UPDATE grants SET document = $1::jsonb WHERE grant_id = $2")
                .bind(json)
                .bind(&grant_id)
                .execute(&mut **tx)
                .await
                .map_err(|e| ArcaError::Internal(format!("migrating grant {grant_id}: {e}")))?;
            tracing::info!(grant_id, "Grant migrated to the granular S3 actions");
        }
    }
    Ok(())
}

async fn run_migrations(pool: &sqlx_postgres::PgPool) -> Result<(), ArcaError> {
    ensure_migrations_table(pool).await?;
    let current = current_version(pool).await?;

    for migration in MIGRATIONS {
        if migration.version <= current {
            continue;
        }

        tracing::info!(
            version = migration.version,
            description = migration.description,
            "Applying PostgreSQL migration"
        );

        // Run migration + record in a transaction.
        let mut tx = pool.begin().await
            .map_err(|e| ArcaError::Internal(format!("begin migration tx: {e}")))?;

        // Use raw_sql for multi-statement migrations (query() only supports single statements).
        sqlx_core::raw_sql::raw_sql(migration.sql)
            .execute(&mut *tx)
            .await
            .map_err(|e| ArcaError::Internal(format!("migration v{}: {e}", migration.version)))?;
        if migration.version == GRANULAR_ACTIONS_VERSION {
            migrate_legacy_grants(&mut tx).await?;
        }

        sqlx_core::query::query(
            "INSERT INTO _migrations (version, description) VALUES ($1, $2)",
        )
        .bind(migration.version)
        .bind(migration.description)
        .execute(&mut *tx)
        .await
        .map_err(|e| ArcaError::Internal(format!("recording migration v{}: {e}", migration.version)))?;

        tx.commit().await
            .map_err(|e| ArcaError::Internal(format!("commit migration v{}: {e}", migration.version)))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::MIGRATIONS;

    /// A migration file left out of the list would never be applied, and no
    /// unit test reaches a real PostgreSQL to notice.
    #[test]
    fn every_migration_file_is_registered() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/pg/migrations");
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "sql"))
            .collect();
        files.sort();

        assert_eq!(MIGRATIONS.len(), files.len(), "migrations registered and files");
        for (n, (migration, file)) in MIGRATIONS.iter().zip(&files).enumerate() {
            assert_eq!(migration.version as usize, n + 1);
            assert_eq!(migration.sql, std::fs::read_to_string(file).unwrap(), "{}", file.display());
        }
    }
}

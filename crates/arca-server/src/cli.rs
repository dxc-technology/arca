//! Command-line interface definition.

use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "arca", version, about = "Arca S3-compatible object storage server")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Start the Arca server
    Serve {
        /// Path to the configuration file
        #[arg(long, default_value = "/etc/arca/config.toml")]
        config_path: PathBuf,

        /// Log output format
        #[arg(long, default_value = "text")]
        log_format: LogFormat,
    },

    /// Manage S3 access credentials
    Credential {
        /// Path to the configuration file
        #[arg(long, default_value = "/etc/arca/config.toml")]
        config_path: PathBuf,

        #[command(subcommand)]
        action: CredentialAction,
    },

    /// Rebuild the database from sidecar metadata files (disaster recovery)
    Recover {
        /// Path to the configuration file
        #[arg(long, default_value = "/etc/arca/config.toml")]
        config_path: PathBuf,

        /// Print what would be recovered without modifying the database
        #[arg(long)]
        dry_run: bool,

        /// Skip MD5 checksum verification of blob files
        #[arg(long)]
        skip_verify: bool,
    },

    /// Check database and filesystem consistency
    Fsck {
        /// Path to the configuration file
        #[arg(long, default_value = "/etc/arca/config.toml")]
        config_path: PathBuf,

        /// Verify blob checksums against stored ETags (reads every blob file)
        #[arg(long)]
        verify_checksums: bool,

        /// Skip files written within this many seconds (they may belong to an
        /// upload whose object row is not committed yet). Use 0 only when the
        /// server is stopped.
        #[arg(long, default_value = "86400")]
        grace_seconds: u64,

        /// Repair what the check finds, asking before each fix (y/n, a = yes
        /// to the rest of the category, q = stop). Safe to interrupt with
        /// Ctrl+C and to run again.
        #[arg(long)]
        repair: bool,

        /// Answer yes to every repair question
        #[arg(short = 'y', long, requires = "repair")]
        yes: bool,

        /// Delete orphaned files instead of moving them to
        /// <data_dir>/lost+found/<timestamp>/
        #[arg(long, requires = "repair")]
        delete: bool,

        /// Also offer to abort the unfinished multipart uploads initiated more
        /// than this many days ago (their parts are deleted)
        #[arg(long, value_name = "DAYS", requires = "repair")]
        abort_uploads_older_than: Option<u32>,
    },

    /// Reclaim orphaned blob files (offline; composite-aware, grace-protected)
    Gc {
        /// Path to the configuration file
        #[arg(long, default_value = "/etc/arca/config.toml")]
        config_path: PathBuf,

        /// Actually delete the orphan blobs. Without this flag, only report
        /// what would be reclaimed (dry run).
        #[arg(long)]
        reclaim: bool,

        /// Protect blobs written within this many seconds (guards in-flight
        /// uploads whose object row may not be committed yet). Use 0 only when
        /// the server is stopped.
        #[arg(long, default_value = "86400")]
        grace_seconds: u64,

        /// List every orphan blob id before the summary
        #[arg(long)]
        verbose: bool,

        /// Also delete the files under blobs/ that Arca did not write (a
        /// stray file, a copied backup). They are never touched otherwise;
        /// with --reclaim, only those older than the grace period go.
        #[arg(long)]
        delete_foreign_files: bool,
    },

    /// Manage TLS certificates
    Tls {
        #[command(subcommand)]
        action: TlsAction,
    },

    /// Manage server-side encryption
    Encryption {
        #[command(subcommand)]
        action: EncryptionAction,
    },

    /// Compress existing blobs in place (offline, atomic, resumable)
    CompressExisting {
        /// Path to the configuration file
        #[arg(long, default_value = "/etc/arca/config.toml")]
        config_path: PathBuf,

        /// Only report what would change; no files written
        #[arg(long)]
        dry_run: bool,

        /// Restrict to a single bucket
        #[arg(long)]
        bucket: Option<String>,

        /// Override the default algorithm (auto|zstd|lz4|snappy|gzip|brotli|xz)
        #[arg(long)]
        algorithm: Option<String>,
    },

    /// Decompress previously compressed blobs back to plaintext on disk
    DecompressExisting {
        /// Path to the configuration file
        #[arg(long, default_value = "/etc/arca/config.toml")]
        config_path: PathBuf,

        /// Only report what would change; no files written
        #[arg(long)]
        dry_run: bool,

        /// Restrict to a single bucket
        #[arg(long)]
        bucket: Option<String>,
    },

    /// Encrypt existing plaintext blobs in place (offline, atomic, idempotent)
    EncryptExisting {
        /// Path to the configuration file
        #[arg(long, default_value = "/etc/arca/config.toml")]
        config_path: PathBuf,

        /// Only report what would change; no files or rows written
        #[arg(long)]
        dry_run: bool,

        /// Restrict to a single bucket
        #[arg(long)]
        bucket: Option<String>,

        /// Restrict to keys with this prefix
        #[arg(long)]
        prefix: Option<String>,
    },

    /// Decrypt existing SSE-S3 blobs back to plaintext in place (offline, atomic, idempotent)
    DecryptExisting {
        /// Path to the configuration file
        #[arg(long, default_value = "/etc/arca/config.toml")]
        config_path: PathBuf,

        /// Only report what would change; no files or rows written
        #[arg(long)]
        dry_run: bool,

        /// Restrict to a single bucket
        #[arg(long)]
        bucket: Option<String>,

        /// Restrict to keys with this prefix
        #[arg(long)]
        prefix: Option<String>,
    },

    /// Migrate ALL metadata to the other backend in place (offline). Blob files
    /// are not touched; after a successful run, switch `metadata_backend` in the
    /// config and restart onto the new backend.
    MigrateDb {
        /// Path to the configuration file
        #[arg(long, default_value = "/etc/arca/config.toml")]
        config_path: PathBuf,

        /// Target backend to copy metadata INTO (the source is the configured
        /// metadata_backend)
        #[arg(long, value_name = "BACKEND")]
        to: MigrateBackend,

        /// Overwrite a non-empty target: delete every destination row first
        #[arg(long)]
        force: bool,
    },

    /// Guided in-place transition between standalone and HA cluster (offline).
    /// The cluster is fully replicated (not sharded), so there is no data
    /// redistribution: this generates the `[cluster]` config stanza and runs
    /// small DB ops. Exactly one of `--to-cluster` / `--to-single` is required.
    MigrateTopology {
        /// Path to the configuration file
        #[arg(long, default_value = "/etc/arca/config.toml")]
        config_path: PathBuf,

        /// Single -> HA: make this standalone instance the FIRST node of a new
        /// cluster (emits the [cluster] stanza; reconciles the seq counter).
        #[arg(long, conflicts_with = "to_single", required_unless_present = "to_single")]
        to_cluster: bool,

        /// HA -> standalone: collapse the cluster back to THIS surviving node
        /// (purges cluster-only tombstones; VACUUMs SQLite). Requires --force.
        #[arg(long, conflicts_with = "to_cluster", required_unless_present = "to_cluster")]
        to_single: bool,

        /// (--to-cluster) Also write the generated [cluster] stanza to this file
        #[arg(long, value_name = "FILE")]
        output: Option<PathBuf>,

        /// (--to-single) Confirm every peer is synced AND stopped, then proceed
        #[arg(long)]
        force: bool,
    },

    /// Manage users (offline, direct database access)
    User {
        /// Path to the configuration file
        #[arg(long, default_value = "/etc/arca/config.toml")]
        config_path: PathBuf,

        #[command(subcommand)]
        action: UserAction,
    },

    /// Show this node's cluster identity and configured [cluster] settings
    Cluster {
        /// Path to the configuration file
        #[arg(long, default_value = "/etc/arca/config.toml")]
        config_path: PathBuf,

        #[command(subcommand)]
        action: ClusterAction,
    },
}

/// Target metadata backend for `arca migrate-db`.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum MigrateBackend {
    Sqlite,
    Postgres,
}

impl MigrateBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            MigrateBackend::Sqlite => "sqlite",
            MigrateBackend::Postgres => "postgres",
        }
    }
}

#[derive(Debug, Clone, ValueEnum)]
pub enum LogFormat {
    /// Human-readable text output (default)
    Text,
    /// Structured JSON output for log aggregation
    Json,
}

#[derive(Subcommand)]
pub enum TlsAction {
    /// Generate a self-signed CA and server certificate
    Generate {
        /// Output directory for certificate files
        #[arg(long, default_value = "/etc/arca/certs")]
        output_dir: PathBuf,
        /// Subject Alternative Names (comma-separated DNS names and IPs)
        #[arg(long, default_value = "localhost,127.0.0.1,::1")]
        sans: String,
        /// Certificate validity in days
        #[arg(long, default_value = "365")]
        days: u32,
    },

    /// Keep a local CA + server certificate valid: (re)generate only what is
    /// missing, expiring, or no longer matching the SANs. Idempotent; the
    /// server certificate is renewed with the SAME CA, so a client that
    /// trusts the CA once keeps trusting it.
    Ensure {
        /// Directory for the server certificate, its key and a copy of the CA
        /// certificate (the directory Arca and the console read)
        #[arg(long)]
        output_dir: PathBuf,
        /// Directory holding the CA certificate and private key; keep it out
        /// of the containers, only renewals need it
        #[arg(long)]
        ca_dir: PathBuf,
        /// Subject Alternative Names (comma-separated DNS names and IPs)
        #[arg(long, default_value = "localhost,127.0.0.1,::1")]
        sans: String,
        /// Server certificate validity in days
        #[arg(long, default_value = "365")]
        days: u32,
        /// CA validity in days
        #[arg(long, default_value = "3650")]
        ca_days: u32,
        /// Renew whatever expires within this many days
        #[arg(long, default_value = "30")]
        renew_within_days: u32,
    },

    /// Generate a cluster CA + per-node certificates for inter-node mTLS ([cluster.tls])
    GenerateCluster {
        /// Output directory for certificate files
        #[arg(long, default_value = "/etc/arca/certs/cluster")]
        output_dir: PathBuf,
        /// One per node: `name` or `name=san1,san2,...` — the SANs must cover
        /// every DNS name/IP peers use to reach the node (seeds entries,
        /// advertised addresses); they default to the name itself
        #[arg(long = "node", required = true)]
        nodes: Vec<String>,
        /// Node certificate validity in days (the CA lasts twice as long)
        #[arg(long, default_value = "365")]
        days: u32,
    },
}

#[derive(Subcommand)]
pub enum EncryptionAction {
    /// Generate a random 256-bit master key (base64-encoded)
    GenerateKey,
}

#[derive(Subcommand)]
pub enum UserAction {
    /// Create a new user
    Create {
        /// Username (must be unique)
        username: String,

        /// Human-readable description
        #[arg(long, default_value = "")]
        description: String,
    },

    /// List all users
    List,

    /// Delete a user by user ID
    Delete {
        /// The user ID to delete
        user_id: String,
    },
}

#[derive(Subcommand)]
pub enum ClusterAction {
    /// Show this node's ID and its configured [cluster] settings (live state: GET /admin/cluster)
    Status,
}

#[derive(Subcommand)]
pub enum CredentialAction {
    /// Create a new credential
    Add {
        /// Human-readable description for this credential
        #[arg(long, default_value = "")]
        description: String,

        /// User ID to associate the credential with (default: root)
        #[arg(long, default_value = "root")]
        user: String,
    },

    /// Show the root credential generated on the first start, once, and delete its file
    Initial,

    /// List all credentials
    List,

    /// Remove a credential by access key ID
    Remove {
        /// The access key ID to remove
        access_key_id: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_flag_prints_the_workspace_version() {
        for flag in ["--version", "-V"] {
            let err = Cli::try_parse_from(["arca", flag]).err().expect("prints the version and exits");
            assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
            assert_eq!(err.to_string(), format!("arca {}\n", env!("CARGO_PKG_VERSION")));
        }
    }

    #[test]
    fn a_subcommand_is_still_required() {
        assert!(Cli::try_parse_from(["arca"]).is_err());
    }
}

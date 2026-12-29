//! Disaster recovery: rebuild the metadata database from the `.meta` sidecars.
//!
//! The sidecars say which objects exist. Everything else (users, credentials,
//! bucket settings, and per version the retention, legal hold, tags and
//! checksums, plus the delete markers) comes from the old SQLite database, as
//! far as it can still be read. The old database is kept as a backup, never
//! deleted, and it is read from a copy, so the backup stays exactly as found.
//!
//! Without a readable old database those have no trace in the sidecars and are
//! lost: see `operations/recovery.md`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use md5::{Digest, Md5};
use tokio::fs;
use tokio_stream::StreamExt;

use arca_core::store::blob::SidecarMeta;
use arca_core::store::{BlobStore, MetadataStore};
use arca_core::types::{BlobId, ObjectRecord};
use arca_storage::migration::{Backend, Cell, TableDesc, TABLES};
use arca_storage::{CompressingBlobStore, FsBlobStore, SqliteStore};

use crate::config::Config;
use crate::fsck::{compute_md5, read_sidecars, Inventory};
use crate::migrate_db::open_backend_from_storage;
use crate::offline_store::into_metadata_store;

/// The tables copied from the old database: every setting, no object and no
/// history. `object_seq` keeps the change counter growing, so cluster peers
/// that remember a position in it do not miss the rebuilt rows.
const SETTINGS_TABLES: &[&str] = &[
    "credentials",
    "buckets",
    "users",
    "teams",
    "grants",
    "server_config",
    "object_seq",
    "user_grants",
    "team_grants",
    "team_members",
    "bucket_tags",
    "bucket_config",
    "control_tombstones",
];

/// What `arca recover` did, or would do in a dry run.
#[derive(Debug, Default)]
pub struct RecoverReport {
    /// Object versions inserted.
    pub objects: usize,
    /// Buckets in the rebuilt database that hold at least one of them.
    pub buckets: BTreeSet<String>,
    /// Sidecars of multipart parts, which are not objects.
    pub parts: usize,
    /// Of those, the ones no multipart object uses (unfinished uploads).
    pub unused_parts: usize,
    /// Sidecars that could not be recovered: blob id and reason.
    pub skipped: Vec<(BlobId, String)>,
    /// Older copies of an object that a newer sidecar replaced.
    pub superseded: Vec<BlobId>,
    /// Delete markers taken from the old database.
    pub delete_markers: usize,
    /// Object versions whose details (retention, legal hold, tags, ...) came
    /// from the old database.
    pub with_details: usize,
    /// Where the old SQLite database was moved.
    pub backup: Option<PathBuf>,
}

/// An object version found on disk.
#[derive(Debug, Clone)]
struct Entry {
    blob_id: BlobId,
    meta: SidecarMeta,
    last_modified: DateTime<Utc>,
    /// When the sidecar was written: tells apart two copies of the same
    /// version, as an interrupted re-encryption leaves them.
    written: SystemTime,
    /// The row of this very blob in the old database.
    row: Option<ObjectRecord>,
}

/// The rows of each settings table that could be read.
type Settings = HashMap<&'static str, Vec<Vec<Cell>>>;

/// What could be read of the old database.
#[derive(Default)]
struct OldDatabase {
    settings: Settings,
    /// Object rows by blob.
    objects: HashMap<BlobId, ObjectRecord>,
    delete_markers: Vec<ObjectRecord>,
    /// Object tags by bucket, key and version id (empty for the null version).
    tags: HashMap<(String, String, String), Vec<(String, String)>>,
}

/// Runs the `arca recover` command.
pub async fn run_recover(config: &Config, dry_run: bool, skip_verify: bool) -> Result<RecoverReport> {
    let blobs_dir = config.storage.blobs_dir();
    if !blobs_dir.exists() {
        anyhow::bail!("Blobs directory does not exist: {}", blobs_dir.display());
    }
    let sqlite = config.storage.metadata_backend == "sqlite";
    let mut report = RecoverReport::default();

    println!("Scanning {}...", blobs_dir.display());
    let mut entries = collect_entries(config, skip_verify, &mut report).await?;

    // On PostgreSQL an `arca.db` in the data directory predates the migration:
    // its settings are obsolete (it may hold revoked credentials).
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let mut old = if sqlite { read_old_database(config, &stamp).await } else { OldDatabase::default() };
    for entry in &mut entries {
        let Some(row) = old.objects.remove(&entry.blob_id) else { continue };
        if row.bucket == entry.meta.bucket && row.key == entry.meta.key {
            entry.meta.version_id = row.version_id.clone();
            entry.row = Some(row);
        }
    }

    let mut versioned = configured_as_versioned(&old.settings);
    versioned.extend(
        entries.iter().filter(|e| e.meta.version_id.is_some()).map(|e| e.meta.bucket.clone()),
    );
    let (versions, superseded) = resolve_versions(entries, &versioned);
    report.objects = versions.len();
    report.buckets = versions.iter().map(|e| e.meta.bucket.clone()).collect();
    for old in &superseded {
        println!(
            "SUPERSEDED: {}/{} blob {} of {}",
            old.meta.bucket, old.meta.key, old.blob_id, old.meta.last_modified
        );
    }
    report.superseded = superseded.into_iter().map(|e| e.blob_id).collect();
    report.with_details = versions.iter().filter(|e| e.row.is_some()).count();
    report.delete_markers = old.delete_markers.len();

    if dry_run {
        println!("\n[dry-run] Would recover:");
        for bucket in &report.buckets {
            let count = versions.iter().filter(|e| &e.meta.bucket == bucket).count();
            println!("  Bucket {bucket}: {count} object version(s)");
        }
        print_summary(config, &report);
        println!("\nNo changes made.");
        return Ok(report);
    }

    if sqlite {
        report.backup = set_aside_old_database(&config.storage.db_path(), &stamp).await?;
    }
    let backend = open_backend_from_storage(&config.storage, &config.storage.metadata_backend).await?;
    if !sqlite {
        ensure_no_objects(&backend).await?;
    }
    restore_settings(&backend, old.settings).await?;

    let store = into_metadata_store(config, backend);
    for bucket in &report.buckets {
        if store.head_bucket(bucket).await?.is_none() {
            store.create_bucket(bucket).await?;
        }
        if versioned.contains(bucket)
            && store.get_bucket_config(bucket, "versioning").await?.is_none()
        {
            store.set_bucket_config(bucket, "versioning", "Enabled").await?;
        }
    }
    for entry in &versions {
        // Keeps the version id, unlike put_object, and leaves the newest
        // version of each key current.
        store.apply_remote_object(&object_record(entry)).await?;
        let meta = &entry.meta;
        // A null version the old database does not know may not be the one its
        // tags belong to.
        if entry.row.is_some() || meta.version_id.is_some() {
            let version_id = meta.version_id.clone().unwrap_or_default();
            let tags = old.tags.get(&(meta.bucket.clone(), meta.key.clone(), version_id.clone()));
            if let Some(tags) = tags {
                store.put_object_tags(&meta.bucket, &meta.key, &version_id, tags).await?;
            }
        }
    }
    for marker in &old.delete_markers {
        if store.head_bucket(&marker.bucket).await?.is_some() {
            store.apply_remote_object(marker).await?;
        }
    }

    println!("\nRecovery complete.");
    print_summary(config, &report);
    Ok(report)
}

/// Reads every sidecar and keeps the ones that describe a whole object:
/// multipart parts are left out, unusable sidecars are reported.
async fn collect_entries(
    config: &Config,
    skip_verify: bool,
    report: &mut RecoverReport,
) -> Result<Vec<Entry>> {
    let blobs_dir = config.storage.blobs_dir();
    let inventory = Inventory::walk(&blobs_dir).await?;
    let (sidecars, unreadable) = read_sidecars(&inventory.sidecars).await;
    println!("Found {} sidecar file(s)", inventory.sidecars.len());

    for bad in unreadable {
        eprintln!("WARNING: skipping {}: {}", bad.path.display(), bad.error);
        report.skipped.push((bad.blob_id, bad.error));
    }

    let used_parts: HashSet<&BlobId> = sidecars
        .values()
        .filter_map(|m| m.composite.as_ref())
        .flatten()
        .map(|p| &p.blob_id)
        .collect();
    let verifier = if skip_verify { None } else { Some(Verifier::new(config).await?) };

    let mut entries = Vec::new();
    let mut encrypted = 0usize;
    let ordered: BTreeMap<&str, (&BlobId, &SidecarMeta)> =
        sidecars.iter().map(|(id, meta)| (id.0.as_str(), (id, meta))).collect();
    for (blob_id, meta) in ordered.into_values() {
        let used = used_parts.contains(blob_id);
        if used || meta.is_multipart_part() {
            report.parts += 1;
            report.unused_parts += usize::from(!used);
            continue;
        }
        let checked = check_entry(blob_id, meta, &inventory, verifier.as_ref()).await;
        match checked {
            Ok(last_modified) => {
                encrypted += usize::from(is_encrypted(meta));
                entries.push(Entry {
                    blob_id: blob_id.clone(),
                    meta: meta.clone(),
                    last_modified,
                    written: inventory.sidecars[blob_id].modified,
                    row: None,
                });
            }
            Err(e) => {
                let reason = format!("{e:#}");
                eprintln!(
                    "WARNING: skipping {}/{} (blob {blob_id}): {reason}",
                    meta.bucket, meta.key
                );
                report.skipped.push((blob_id.clone(), reason));
            }
        }
    }
    if encrypted > 0 && !skip_verify {
        println!("NOTE: {encrypted} encrypted object(s) recovered without a checksum verification");
    }
    Ok(entries)
}

fn is_encrypted(meta: &SidecarMeta) -> bool {
    meta.encryption.is_some()
        || meta.composite.as_ref().is_some_and(|parts| parts.iter().any(|p| p.encryption.is_some()))
}

/// Checks that the data of an object is on disk and intact, and returns its
/// modification time.
async fn check_entry(
    blob_id: &BlobId,
    meta: &SidecarMeta,
    inventory: &Inventory,
    verifier: Option<&Verifier>,
) -> Result<DateTime<Utc>> {
    let last_modified = DateTime::parse_from_rfc3339(&meta.last_modified)
        .with_context(|| format!("invalid last_modified {:?}", meta.last_modified))?
        .with_timezone(&Utc);

    if let Some(parts) = &meta.composite {
        // A composite has no file of its own: its data is in its parts.
        let missing: Vec<&str> = parts
            .iter()
            .filter(|p| !inventory.blobs.contains_key(&p.blob_id))
            .map(|p| p.blob_id.0.as_str())
            .collect();
        if !missing.is_empty() {
            anyhow::bail!(
                "{} of {} part(s) missing: {}",
                missing.len(),
                parts.len(),
                missing.join(", ")
            );
        }
        if verifier.is_some() {
            for part in parts.iter().filter(|p| p.encryption.is_none()) {
                let actual = compute_md5(&inventory.blobs[&part.blob_id].path).await?;
                ensure_etag(&actual, &part.plaintext_etag)
                    .with_context(|| format!("part {}", part.blob_id))?;
            }
        }
        return Ok(last_modified);
    }

    let Some(file) = inventory.blobs.get(blob_id) else {
        anyhow::bail!("orphaned sidecar (blob file missing)");
    };
    if let Some(verifier) = verifier {
        // The ETag of an assembled multipart object is not the MD5 of its
        // bytes, and those of an encrypted one cannot be read without its key.
        if !meta.etag.contains('-') && meta.encryption.is_none() {
            let actual = if meta.compression.is_some() {
                verifier.decompressed_md5(blob_id).await?
            } else {
                compute_md5(&file.path).await?
            };
            ensure_etag(&actual, &meta.etag)?;
        }
    }
    Ok(last_modified)
}

fn ensure_etag(actual: &str, expected: &str) -> Result<()> {
    if actual != expected {
        anyhow::bail!("checksum mismatch: expected {expected}, got {actual}");
    }
    Ok(())
}

/// Reads compressed blobs as their plaintext, which is what the ETag hashes.
struct Verifier {
    store: CompressingBlobStore,
}

impl Verifier {
    async fn new(config: &Config) -> Result<Self> {
        let fs = Arc::new(
            FsBlobStore::new(&config.storage.blobs_dir(), config.storage.blob_prefix_depth)
                .await
                .context("opening blob store")?,
        );
        // Only writes look at bucket settings: an empty database is enough.
        let metadata = Arc::new(SqliteStore::open_in_memory().await?);
        Ok(Self { store: CompressingBlobStore::new(fs.clone(), fs, metadata) })
    }

    async fn decompressed_md5(&self, blob_id: &BlobId) -> Result<String> {
        let mut stream = self.store.get(blob_id, None).await?.stream;
        let mut hasher = Md5::new();
        while let Some(chunk) = stream.next().await {
            hasher.update(&chunk.context("decompressing blob")?);
        }
        Ok(hex::encode(hasher.finalize()))
    }
}

/// Decides which sidecar becomes which version. Returns the versions to insert
/// (`meta.version_id` is final) and the sidecars a newer one replaces.
///
/// * One version id, one version: the newest sidecar wins.
/// * No version id, bucket not versioned: the newest sidecar of the key wins.
/// * No version id, versioned bucket: a single sidecar is the null version.
///   Several are versions written before sidecars carried the id, so each one
///   gets a new id.
///
/// Of two copies of the same version, the one the old database refers to wins.
fn resolve_versions(entries: Vec<Entry>, versioned: &BTreeSet<String>) -> (Vec<Entry>, Vec<Entry>) {
    let mut by_key: BTreeMap<(String, String), Vec<Entry>> = BTreeMap::new();
    for entry in entries {
        by_key.entry((entry.meta.bucket.clone(), entry.meta.key.clone())).or_default().push(entry);
    }

    let mut versions = Vec::new();
    let mut superseded = Vec::new();
    for ((bucket, _), mut entries) in by_key {
        // Newest first.
        entries.sort_by(|a, b| {
            let rank = |e: &Entry| (e.last_modified, e.row.is_some(), e.written);
            rank(b).cmp(&rank(a)).then_with(|| b.blob_id.0.cmp(&a.blob_id.0))
        });
        let keep_history = versioned.contains(&bucket);
        // The versions with an id, by time and content: a sidecar without an id
        // that matches one is another copy of it.
        let with_id: HashSet<(DateTime<Utc>, String)> = entries
            .iter()
            .filter(|e| e.meta.version_id.is_some())
            .map(|e| (e.last_modified, e.meta.etag.clone()))
            .collect();
        let mut seen = HashSet::new();
        let mut without_id = Vec::new();
        for entry in entries {
            let identity = match &entry.meta.version_id {
                Some(id) => (Some(id.clone()), None),
                // Same time and content: two copies of one version.
                None if keep_history => {
                    (None, Some((entry.last_modified, entry.meta.etag.clone())))
                }
                None => (None, None),
            };
            let copy = entry.meta.version_id.is_none()
                && entry.row.is_none()
                && with_id.contains(&(entry.last_modified, entry.meta.etag.clone()));
            if copy || !seen.insert(identity) {
                superseded.push(entry);
            } else if entry.meta.version_id.is_some() {
                versions.push(entry);
            } else {
                without_id.push(entry);
            }
        }
        if without_id.len() > 1 {
            // The null version the old database knows stays the null version.
            for entry in without_id.iter_mut().filter(|e| e.row.is_none()) {
                entry.meta.version_id = Some(uuid::Uuid::new_v4().to_string());
            }
        }
        versions.extend(without_id);
    }
    (versions, superseded)
}

fn object_record(entry: &Entry) -> ObjectRecord {
    let meta = &entry.meta;
    let mut metadata = meta.metadata.clone();
    // The tags of a multipart upload, which older versions left in here.
    metadata.remove("_arca_tagging");
    let record = ObjectRecord {
        bucket: meta.bucket.clone(),
        key: meta.key.clone(),
        blob_id: entry.blob_id.clone(),
        size: meta.size,
        etag: meta.etag.clone(),
        content_type: meta.content_type.clone(),
        last_modified: entry.last_modified,
        metadata,
        encryption_algorithm: meta.encryption.as_ref().map(|e| e.algorithm.clone()),
        // SSE-C has no key id: the column holds the nonce prefix GET needs.
        encryption_key_id: meta.encryption.as_ref().map(|e| {
            if e.algorithm == "SSE-C" { e.nonce_prefix.clone() } else { e.key_id.clone() }
        }),
        owner: meta.owner.clone().unwrap_or_else(|| "root".to_string()),
        version_id: meta.version_id.clone(),
        is_latest: true,
        is_delete_marker: false,
        is_tombstone: false,
        retention_mode: None,
        retain_until_date: None,
        legal_hold_status: None,
        storage_class: "STANDARD".to_string(),
        checksum_algorithm: None,
        checksum_value: None,
        parts: None,
        replication_status: None,
        lock_updated_at: None,
        content_updated_at: None,
    };
    match &entry.row {
        // The sidecar describes the bytes on disk, the row all the rest.
        Some(row) => ObjectRecord {
            size: record.size,
            etag: record.etag,
            encryption_algorithm: record.encryption_algorithm,
            encryption_key_id: record.encryption_key_id,
            ..row.clone()
        },
        None => record,
    }
}

fn settings_tables() -> impl DoubleEndedIterator<Item = &'static TableDesc> {
    TABLES.iter().filter(|t| SETTINGS_TABLES.contains(&t.name))
}

/// `path` with `suffix` appended to its file name.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

/// The database file and the two SQLite keeps next to it.
const DB_FILES: [&str; 3] = ["", "-wal", "-shm"];

/// Reads the existing SQLite database, from a temporary copy: opening a
/// database can write to it. What cannot be read is reported and left out.
async fn read_old_database(config: &Config, stamp: &str) -> OldDatabase {
    let db_path = config.storage.db_path();
    if !db_path.exists() {
        println!(
            "No old database: users, credentials, bucket settings, retention, legal hold, \
             object tags and delete markers cannot be restored"
        );
        return OldDatabase::default();
    }
    let work_dir = Path::new(&config.storage.data_dir).join(format!("recover-{stamp}.tmp"));
    let old = read_database_copy(&db_path, &work_dir).await;
    if let Err(e) = fs::remove_dir_all(&work_dir).await {
        eprintln!("WARNING: could not remove {}: {e}", work_dir.display());
    }
    old.unwrap_or_else(|e| {
        eprintln!(
            "WARNING: the old database cannot be read. Users, credentials, bucket settings, \
             retention, legal hold, object tags and delete markers are not restored: {e:#}"
        );
        OldDatabase::default()
    })
}

async fn read_database_copy(db_path: &Path, work_dir: &Path) -> Result<OldDatabase> {
    fs::create_dir(work_dir).await.context("creating a temporary directory")?;
    let copy = work_dir.join("old.db");
    for suffix in DB_FILES {
        let from = with_suffix(db_path, suffix);
        if from.exists() {
            fs::copy(&from, with_suffix(&copy, suffix))
                .await
                .with_context(|| format!("copying {}", from.display()))?;
        }
    }
    let store = Arc::new(SqliteStore::open(&copy).await?);
    let mut old = OldDatabase::default();
    read_old_objects(store.as_ref(), &mut old).await;

    let backend = Backend::Sqlite(store);
    for table in settings_tables() {
        match backend.dump_table(table).await {
            Ok(rows) => {
                old.settings.insert(table.name, rows);
            }
            Err(e) => eprintln!("WARNING: table {} not restored: {e}", table.name),
        }
    }
    let tags = TABLES.iter().find(|t| t.name == "object_tags").expect("object_tags is a table");
    match backend.dump_table(tags).await {
        Ok(rows) => {
            for row in rows {
                if let Ok([Cell::Text(bucket), Cell::Text(key), Cell::Text(version), Cell::Text(name), Cell::Text(value)]) =
                    <[Cell; 5]>::try_from(row)
                {
                    old.tags.entry((bucket, key, version)).or_default().push((name, value));
                }
            }
        }
        Err(e) => eprintln!("WARNING: object tags not restored: {e}"),
    }
    Ok(old)
}

/// Reads the object rows page by page, so that a damaged page loses only the
/// rows after it.
async fn read_old_objects(store: &SqliteStore, old: &mut OldDatabase) {
    const PAGE: u32 = 1000;
    let mut since = 0;
    loop {
        let rows = match store.list_rows_changed_since(since, PAGE).await {
            Ok(rows) => rows,
            Err(e) => {
                eprintln!(
                    "WARNING: the object rows of the old database can be read only in part. \
                     Some retention, legal hold and delete markers are not restored: {e}"
                );
                return;
            }
        };
        let Some((last, _)) = rows.last() else { return };
        since = *last;
        for (_, row) in rows {
            if row.is_delete_marker {
                old.delete_markers.push(row);
            } else if !row.is_tombstone {
                old.objects.insert(row.blob_id.clone(), row);
            }
        }
    }
}

/// The buckets whose old configuration says versioning was ever enabled.
fn configured_as_versioned(settings: &Settings) -> BTreeSet<String> {
    settings
        .get("bucket_config")
        .into_iter()
        .flatten()
        .filter_map(|row| match row.as_slice() {
            [Cell::Text(bucket), Cell::Text(key), Cell::Text(value), ..]
                if key == "versioning" && (value == "Enabled" || value == "Suspended") =>
            {
                Some(bucket.clone())
            }
            _ => None,
        })
        .collect()
}

/// Moves the old database, with its WAL, to `<name>.bak-<stamp>`.
async fn set_aside_old_database(db_path: &Path, stamp: &str) -> Result<Option<PathBuf>> {
    let backup = with_suffix(db_path, &format!(".bak-{stamp}"));
    let mut moved = false;
    for suffix in DB_FILES {
        let from = with_suffix(db_path, suffix);
        if from.exists() {
            fs::rename(&from, with_suffix(&backup, suffix))
                .await
                .with_context(|| format!("setting aside {}", from.display()))?;
            moved = true;
        }
    }
    if moved {
        println!("Old database kept as {}", backup.display());
    }
    Ok(moved.then_some(backup))
}

/// Recover never merges into a PostgreSQL database that is in use, nor empties
/// it: that is the operator's call.
async fn ensure_no_objects(backend: &Backend) -> Result<()> {
    for table in ["buckets", "objects"] {
        let rows = backend.count(table).await.map_err(|e| anyhow::anyhow!(e))?;
        if rows > 0 {
            anyhow::bail!(
                "the PostgreSQL database already contains data ({rows} row(s) in {table}). \
                 Point [storage.postgres] at an empty database and run recover again."
            );
        }
    }
    Ok(())
}

/// Loads the settings into the new database, in place of the rows every new
/// database starts with. A table that could not be read keeps those rows.
async fn restore_settings(backend: &Backend, mut settings: Settings) -> Result<()> {
    if settings.is_empty() {
        return Ok(());
    }
    let err = |e: String| anyhow::anyhow!(e);
    let mut plan = Vec::new();
    for table in settings_tables() {
        let rows = match settings.remove(table.name) {
            Some(rows) if !rows.is_empty() => rows,
            _ => backend.dump_table(table).await.map_err(err)?,
        };
        plan.push((table, rows));
    }
    // Children before parents, then parents before children.
    for (table, _) in plan.iter().rev() {
        backend.truncate(table.name).await.map_err(err)?;
    }
    for (table, rows) in &plan {
        if backend.load_table(table, rows).await.is_ok() {
            continue;
        }
        // Some row refers to one that was lost: keep the others.
        backend.truncate(table.name).await.map_err(err)?;
        let mut lost = 0;
        for row in rows {
            if let Err(e) = backend.load_table(table, std::slice::from_ref(row)).await {
                lost += 1;
                eprintln!("WARNING: a row of table {} is not restored: {e}", table.name);
            }
        }
        eprintln!("WARNING: table {}: {lost} of {} row(s) not restored", table.name, rows.len());
    }
    let count = |name: &str| plan.iter().find(|(t, _)| t.name == name).map_or(0, |(_, r)| r.len());
    println!(
        "Settings restored from the old database: {} user(s), {} credential(s), {} bucket setting(s)",
        count("users"),
        count("credentials"),
        count("bucket_config")
    );
    Ok(())
}

fn print_summary(config: &Config, report: &RecoverReport) {
    println!("  Object versions:  {} in {} bucket(s)", report.objects, report.buckets.len());
    println!("  With old details: {} (retention, legal hold, tags, ...)", report.with_details);
    println!("  Delete markers:   {}", report.delete_markers);
    println!(
        "  Multipart parts:  {} left out, {} of them from unfinished uploads",
        report.parts, report.unused_parts
    );
    println!("  Superseded:       {}", report.superseded.len());
    println!("  Skipped:          {}", report.skipped.len());
    if report.superseded.is_empty() && report.skipped.is_empty() {
        return;
    }
    println!(
        "\nWARNING: the files of superseded and skipped objects are now unreferenced, and \
         `arca gc` deletes them. Check the list above before running it."
    );
    let clustered = config.cluster.as_ref().is_some_and(|c| c.enabled);
    if config.storage.blob_gc_enabled || clustered {
        println!(
            "WARNING: this server collects unreferenced files by itself \
             ({}): turn that off before starting it if you need those files.",
            if clustered { "[cluster]" } else { "[storage] blob_gc_enabled" }
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arca_core::store::CredentialStore;
    use crate::config::{Config, ServerConfig, StorageConfig};
    use std::collections::{HashMap, HashSet};

    /// Creates a test config pointing at a temp directory.
    fn test_config(dir: &Path) -> Config {
        Config {
            server: ServerConfig {
                bind: "127.0.0.1".to_string(),
                port: 9000,
                domain: None,
                region: None,
                log_level: None,
                tls: None,
                limits: None,
                cache: None,
                runtime: None,
                http: None,
            },
            storage: StorageConfig {
                data_dir: dir.to_str().unwrap().to_string(),
                blob_prefix_depth: 2,
                metadata_backend: "sqlite".to_string(),
                postgres: None,
                blob_gc_enabled: false,
                blob_gc_interval_seconds: 3600,
                blob_gc_grace_seconds: 86400,
                fsync: true,
            },
            encryption: None,
            monitoring: None,
            notifications: None,
            replication: None,
            lifecycle: None,
            cluster: None,
        }
    }

    /// Writes a blob file and its sidecar in the correct sharded directory.
    async fn write_blob_and_sidecar(
        blobs_dir: &Path,
        blob_id: &str,
        content: &[u8],
        meta: &SidecarMeta,
    ) {
        // Compute sharded path (depth=2).
        let hex_chars: String = blob_id.chars().filter(|c| *c != '-').collect();
        let prefix1 = &hex_chars[0..2];
        let prefix2 = &hex_chars[2..4];
        let dir = blobs_dir.join(prefix1).join(prefix2);
        fs::create_dir_all(&dir).await.unwrap();

        // Write blob file.
        fs::write(dir.join(blob_id), content).await.unwrap();

        // Write sidecar.
        let json = serde_json::to_string_pretty(meta).unwrap();
        fs::write(dir.join(format!("{blob_id}.meta")), json)
            .await
            .unwrap();
    }

    /// Computes MD5 hex of given data.
    fn md5_hex(data: &[u8]) -> String {
        hex::encode(Md5::digest(data))
    }

    #[tokio::test]
    async fn recover_three_sidecars_two_buckets() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let blobs_dir = config.storage.blobs_dir();
        fs::create_dir_all(&blobs_dir).await.unwrap();

        let content_a = b"hello";
        let content_b = b"world";
        let content_c = b"data!";

        let id_a = "550e8400-e29b-41d4-a716-446655440000";
        let id_b = "660e8400-e29b-41d4-a716-446655440000";
        let id_c = "770e8400-e29b-41d4-a716-446655440000";

        write_blob_and_sidecar(
            &blobs_dir,
            id_a,
            content_a,
            &SidecarMeta {
                bucket: "bucket-1".into(),
                key: "a.txt".into(),
                size: content_a.len() as u64,
                etag: md5_hex(content_a),
                content_type: Some("text/plain".into()),
                last_modified: "2024-01-01T00:00:00Z".into(),
                metadata: HashMap::new(),
                encryption: None,
                compression: None,
                version_id: None,
                composite: None,
                ..Default::default()
            },
        )
        .await;

        write_blob_and_sidecar(
            &blobs_dir,
            id_b,
            content_b,
            &SidecarMeta {
                bucket: "bucket-1".into(),
                key: "b.txt".into(),
                size: content_b.len() as u64,
                etag: md5_hex(content_b),
                content_type: None,
                last_modified: "2024-01-02T00:00:00Z".into(),
                metadata: HashMap::new(),
                encryption: None,
                compression: None,
                version_id: None,
                composite: None,
                ..Default::default()
            },
        )
        .await;

        write_blob_and_sidecar(
            &blobs_dir,
            id_c,
            content_c,
            &SidecarMeta {
                bucket: "bucket-2".into(),
                key: "c.txt".into(),
                size: content_c.len() as u64,
                etag: md5_hex(content_c),
                content_type: None,
                last_modified: "2024-01-03T00:00:00Z".into(),
                metadata: HashMap::new(),
                encryption: None,
                compression: None,
                version_id: None,
                composite: None,
                ..Default::default()
            },
        )
        .await;

        run_recover(&config, false, false).await.unwrap();

        // Verify by opening the DB.
        let store = arca_storage::SqliteStore::open(&config.storage.db_path())
            .await
            .unwrap();
        let buckets = store.list_buckets().await.unwrap();
        assert_eq!(buckets.len(), 2);

        let bucket_names: HashSet<String> =
            buckets.iter().map(|b| b.name.clone()).collect();
        assert!(bucket_names.contains("bucket-1"));
        assert!(bucket_names.contains("bucket-2"));

        let objs = store.list_objects("bucket-1", None, None, 100).await.unwrap();
        assert_eq!(objs.len(), 2);

        let objs = store.list_objects("bucket-2", None, None, 100).await.unwrap();
        assert_eq!(objs.len(), 1);
        assert_eq!(objs[0].key, "c.txt");
    }

    #[tokio::test]
    async fn recover_dry_run_no_db_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let blobs_dir = config.storage.blobs_dir();
        fs::create_dir_all(&blobs_dir).await.unwrap();

        let content = b"test";
        let id = "550e8400-e29b-41d4-a716-446655440000";

        write_blob_and_sidecar(
            &blobs_dir,
            id,
            content,
            &SidecarMeta {
                bucket: "bucket".into(),
                key: "key".into(),
                size: content.len() as u64,
                etag: md5_hex(content),
                content_type: None,
                last_modified: "2024-01-01T00:00:00Z".into(),
                metadata: HashMap::new(),
                encryption: None,
                compression: None,
                version_id: None,
                composite: None,
                ..Default::default()
            },
        )
        .await;

        run_recover(&config, true, false).await.unwrap();

        // DB should not exist after dry run.
        assert!(!config.storage.db_path().exists());
    }

    #[tokio::test]
    async fn recover_orphaned_meta_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let blobs_dir = config.storage.blobs_dir();
        fs::create_dir_all(&blobs_dir).await.unwrap();

        // Write only the sidecar, no blob file.
        let id = "550e8400-e29b-41d4-a716-446655440000";
        let hex_chars: String = id.chars().filter(|c| *c != '-').collect();
        let dir = blobs_dir.join(&hex_chars[0..2]).join(&hex_chars[2..4]);
        fs::create_dir_all(&dir).await.unwrap();

        let meta = SidecarMeta {
            bucket: "bucket".into(),
            key: "key".into(),
            size: 4,
            etag: "abcd1234".into(),
            content_type: None,
            last_modified: "2024-01-01T00:00:00Z".into(),
            metadata: HashMap::new(),
            encryption: None,
            compression: None,
            version_id: None,
            composite: None,
            ..Default::default()
        };
        let json = serde_json::to_string(&meta).unwrap();
        fs::write(dir.join(format!("{id}.meta")), json).await.unwrap();

        run_recover(&config, false, false).await.unwrap();

        // DB should exist but be empty (no objects).
        let store = arca_storage::SqliteStore::open(&config.storage.db_path())
            .await
            .unwrap();
        let buckets = store.list_buckets().await.unwrap();
        assert!(buckets.is_empty());
    }

    #[tokio::test]
    async fn recover_malformed_meta_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let blobs_dir = config.storage.blobs_dir();
        fs::create_dir_all(&blobs_dir).await.unwrap();

        let id = "550e8400-e29b-41d4-a716-446655440000";
        let hex_chars: String = id.chars().filter(|c| *c != '-').collect();
        let dir = blobs_dir.join(&hex_chars[0..2]).join(&hex_chars[2..4]);
        fs::create_dir_all(&dir).await.unwrap();

        // Write blob file.
        fs::write(dir.join(id), b"data").await.unwrap();
        // Write invalid JSON sidecar.
        fs::write(dir.join(format!("{id}.meta")), b"not json")
            .await
            .unwrap();

        run_recover(&config, false, true).await.unwrap();

        let store = arca_storage::SqliteStore::open(&config.storage.db_path())
            .await
            .unwrap();
        let buckets = store.list_buckets().await.unwrap();
        assert!(buckets.is_empty());
    }

    #[tokio::test]
    async fn recover_preserves_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let blobs_dir = config.storage.blobs_dir();
        fs::create_dir_all(&blobs_dir).await.unwrap();

        // Create DB with a credential.
        let store = arca_storage::SqliteStore::open(&config.storage.db_path())
            .await
            .unwrap();
        let cred = arca_core::types::Credential {
            access_key_id: "TESTKEY123".into(),
            secret_access_key: "TESTSECRET456".into(),
            description: "test credential".into(),
            created_at: chrono::Utc::now(),
            active: true,
            user_id: "root".into(),
        };
        store.put_credential(&cred).await.unwrap();
        drop(store);

        // Write one sidecar so recover has something to do.
        let content = b"test";
        let id = "550e8400-e29b-41d4-a716-446655440000";
        write_blob_and_sidecar(
            &blobs_dir,
            id,
            content,
            &SidecarMeta {
                bucket: "bucket".into(),
                key: "key".into(),
                size: content.len() as u64,
                etag: md5_hex(content),
                content_type: None,
                last_modified: "2024-01-01T00:00:00Z".into(),
                metadata: HashMap::new(),
                encryption: None,
                compression: None,
                version_id: None,
                composite: None,
                ..Default::default()
            },
        )
        .await;

        // Run recover.
        run_recover(&config, false, false).await.unwrap();

        // Verify credential was preserved.
        let store = arca_storage::SqliteStore::open(&config.storage.db_path())
            .await
            .unwrap();
        let creds = store.list_credentials().await.unwrap();
        assert_eq!(creds.len(), 1);
        assert_eq!(creds[0].access_key_id, "TESTKEY123");
    }

    #[tokio::test]
    async fn recover_checksum_mismatch_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let blobs_dir = config.storage.blobs_dir();
        fs::create_dir_all(&blobs_dir).await.unwrap();

        let id = "550e8400-e29b-41d4-a716-446655440000";

        // Write blob with content "hello" but sidecar with wrong etag.
        write_blob_and_sidecar(
            &blobs_dir,
            id,
            b"hello",
            &SidecarMeta {
                bucket: "bucket".into(),
                key: "key".into(),
                size: 5,
                etag: "0000000000000000000000000000dead".into(),
                content_type: None,
                last_modified: "2024-01-01T00:00:00Z".into(),
                metadata: HashMap::new(),
                encryption: None,
                compression: None,
                version_id: None,
                composite: None,
                ..Default::default()
            },
        )
        .await;

        // Recover with verification enabled — corrupted blob should be skipped.
        run_recover(&config, false, false).await.unwrap();

        let store = arca_storage::SqliteStore::open(&config.storage.db_path())
            .await
            .unwrap();
        let buckets = store.list_buckets().await.unwrap();
        assert!(buckets.is_empty());
    }

    #[tokio::test]
    async fn recover_multipart_etag_skips_verification() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let blobs_dir = config.storage.blobs_dir();
        fs::create_dir_all(&blobs_dir).await.unwrap();

        let id = "550e8400-e29b-41d4-a716-446655440000";

        // Multipart ETag (contains "-") — checksum verification should be skipped
        // even though the etag doesn't match the blob content MD5.
        write_blob_and_sidecar(
            &blobs_dir,
            id,
            b"assembled multipart data",
            &SidecarMeta {
                bucket: "bucket".into(),
                key: "large.bin".into(),
                size: 24,
                etag: "d41d8cd98f00b204e9800998ecf8427e-3".into(),
                content_type: Some("application/octet-stream".into()),
                last_modified: "2024-06-15T12:00:00Z".into(),
                metadata: HashMap::new(),
                encryption: None,
                compression: None,
                version_id: None,
                composite: None,
                ..Default::default()
            },
        )
        .await;

        run_recover(&config, false, false).await.unwrap();

        let store = arca_storage::SqliteStore::open(&config.storage.db_path())
            .await
            .unwrap();
        let objs = store.list_objects("bucket", None, None, 100).await.unwrap();
        assert_eq!(objs.len(), 1);
        assert_eq!(objs[0].key, "large.bin");
        assert!(objs[0].etag.contains('-'));
    }

    /// A crash leaves `arca.db-wal` and `arca.db-shm` next to the database.
    /// They are set aside with it: the new database must not replay them.
    /// Settings that only the WAL still holds are restored on purpose, but
    /// objects come from the sidecars alone.
    #[tokio::test]
    async fn recover_sets_aside_the_old_wal_and_shm() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let blobs_dir = config.storage.blobs_dir();
        fs::create_dir_all(&blobs_dir).await.unwrap();
        let db_path = config.storage.db_path();

        // A database whose last commit is still only in its WAL, as after a
        // crash: copy the WAL and shared-memory files while it is open.
        let old = tempfile::tempdir().unwrap();
        let old_db = old.path().join("arca.db");
        let store = arca_storage::SqliteStore::open(&old_db).await.unwrap();
        store.create_bucket("old-bucket").await.unwrap();
        let stale = Entry {
            blob_id: BlobId("stale".into()),
            meta: SidecarMeta { bucket: "old-bucket".into(), key: "stale".into(), ..Default::default() },
            last_modified: Utc::now(),
            written: SystemTime::now(),
            row: None,
        };
        store.put_object(&object_record(&stale)).await.unwrap();
        for suffix in ["-wal", "-shm"] {
            let mut from = old_db.clone().into_os_string();
            from.push(suffix);
            let mut to = db_path.clone().into_os_string();
            to.push(suffix);
            fs::copy(&from, &to).await.unwrap();
        }
        drop(store);
        // The database file itself is the damage recover is run for.
        fs::write(&db_path, vec![0xA5u8; 4096]).await.unwrap();

        let content = b"test";
        write_blob_and_sidecar(
            &blobs_dir,
            "550e8400-e29b-41d4-a716-446655440000",
            content,
            &SidecarMeta {
                bucket: "bucket".into(),
                key: "key".into(),
                size: content.len() as u64,
                etag: md5_hex(content),
                content_type: None,
                last_modified: "2024-01-01T00:00:00Z".into(),
                metadata: HashMap::new(),
                encryption: None,
                compression: None,
                version_id: None,
                composite: None,
                ..Default::default()
            },
        )
        .await;

        let backup = run_recover(&config, false, false).await.unwrap().backup.unwrap();
        for suffix in DB_FILES {
            assert!(with_suffix(&backup, suffix).exists(), "missing backup{suffix}");
        }

        let store = arca_storage::SqliteStore::open(&db_path).await.unwrap();
        assert!(store.list_objects("old-bucket", None, None, 10).await.unwrap().is_empty());
        let names: Vec<String> =
            store.list_buckets().await.unwrap().into_iter().map(|b| b.name).collect();
        assert_eq!(names, vec!["bucket".to_string(), "old-bucket".to_string()]);
    }

    const ID1: &str = "11111111-1111-4111-8111-111111111111";
    const ID2: &str = "22222222-2222-4222-8222-222222222222";
    const ID3: &str = "33333333-3333-4333-8333-333333333333";
    const UPLOAD: &str = "99999999-9999-4999-8999-999999999999";

    /// A data directory with an empty blobs directory.
    async fn setup() -> (tempfile::TempDir, Config) {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        fs::create_dir_all(config.storage.blobs_dir()).await.unwrap();
        (tmp, config)
    }

    fn meta(key: &str, content: &[u8], day: u32) -> SidecarMeta {
        SidecarMeta {
            bucket: "b".into(),
            key: key.into(),
            size: content.len() as u64,
            etag: md5_hex(content),
            last_modified: format!("2026-01-{day:02}T00:00:00Z"),
            ..Default::default()
        }
    }

    fn part(id: &str, content: &[u8]) -> arca_core::store::CompositePart {
        arca_core::store::CompositePart {
            blob_id: BlobId(id.into()),
            plaintext_size: content.len() as u64,
            plaintext_etag: md5_hex(content),
            encryption: None,
        }
    }

    /// Writes the sidecar of a composite, which has no blob file.
    async fn write_composite(config: &Config, id: &str, meta: &SidecarMeta) {
        let dir = config.storage.blobs_dir().join(&id[0..2]).join(&id[2..4]);
        fs::create_dir_all(&dir).await.unwrap();
        fs::write(dir.join(format!("{id}.meta")), serde_json::to_string(meta).unwrap()).await.unwrap();
    }

    async fn open(config: &Config) -> SqliteStore {
        SqliteStore::open(&config.storage.db_path()).await.unwrap()
    }

    #[tokio::test]
    async fn composite_becomes_one_object_and_its_parts_none() {
        let (_tmp, config) = setup().await;
        let blobs = config.storage.blobs_dir();
        // A part with the marker, one from an older version, and one of an
        // upload that was never completed.
        let marked = SidecarMeta { multipart_part: true, ..meta("any", b"one", 1) };
        write_blob_and_sidecar(&blobs, ID1, b"one", &marked).await;
        write_blob_and_sidecar(&blobs, ID2, b"two", &meta(&format!("big#{UPLOAD}#2"), b"two", 1)).await;
        write_blob_and_sidecar(&blobs, ID3, b"x", &meta(&format!("other#{UPLOAD}#1"), b"x", 1)).await;
        let mut composite = meta("big", b"onetwo", 2);
        composite.etag = "d41d8cd98f00b204e9800998ecf8427e-2".into();
        composite.composite = Some(vec![part(ID1, b"one"), part(ID2, b"two")]);
        composite.metadata.insert("_arca_tagging".into(), "a=b".into());
        composite.metadata.insert("x-amz-meta-a".into(), "1".into());
        let id = "44444444-4444-4444-8444-444444444444";
        write_composite(&config, id, &composite).await;

        let report = run_recover(&config, false, false).await.unwrap();

        assert_eq!((report.objects, report.parts, report.unused_parts), (1, 3, 1));
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        let objects = open(&config).await.list_objects("b", None, None, 100).await.unwrap();
        assert_eq!(objects.len(), 1);
        assert_eq!((objects[0].key.as_str(), objects[0].blob_id.0.as_str()), ("big", id));
        assert_eq!(objects[0].metadata.keys().collect::<Vec<_>>(), ["x-amz-meta-a"]);
    }

    #[tokio::test]
    async fn composite_with_a_missing_or_corrupted_part_is_skipped() {
        let (_tmp, config) = setup().await;
        let blobs = config.storage.blobs_dir();
        write_blob_and_sidecar(&blobs, ID1, b"bad", &SidecarMeta { multipart_part: true, ..meta("p", b"one", 1) }).await;
        for (id, parts) in [
            ("44444444-4444-4444-8444-444444444444", vec![part(ID1, b"bad"), part(ID2, b"two")]),
            ("55555555-5555-4555-8555-555555555555", vec![part(ID1, b"one")]),
        ] {
            write_composite(&config, id, &SidecarMeta { composite: Some(parts), ..meta(id, b"", 1) }).await;
        }

        let report = run_recover(&config, false, false).await.unwrap();

        assert_eq!(report.objects, 0);
        let reasons: Vec<&str> = report.skipped.iter().map(|(_, r)| r.as_str()).collect();
        assert!(reasons[0].contains("1 of 2 part(s) missing") && reasons[0].contains(ID2), "{reasons:?}");
        assert!(reasons[1].contains("checksum mismatch"), "{reasons:?}");
    }

    #[tokio::test]
    async fn newest_sidecar_wins_on_an_unversioned_bucket() {
        let (_tmp, config) = setup().await;
        let blobs = config.storage.blobs_dir();
        write_blob_and_sidecar(&blobs, ID1, b"old", &meta("k", b"old", 1)).await;
        write_blob_and_sidecar(&blobs, ID2, b"new", &meta("k", b"new", 3)).await;
        write_blob_and_sidecar(&blobs, ID3, b"mid", &meta("k", b"mid", 2)).await;

        let report = run_recover(&config, false, false).await.unwrap();

        assert_eq!(report.objects, 1);
        assert_eq!(report.superseded, [BlobId(ID3.into()), BlobId(ID1.into())]);
        let store = open(&config).await;
        let got = store.get_object("b", "k").await.unwrap().unwrap();
        assert_eq!((got.blob_id.0.as_str(), got.version_id), (ID2, None));
        assert_eq!(store.get_bucket_config("b", "versioning").await.unwrap(), None);
    }

    #[tokio::test]
    async fn version_ids_and_owner_are_kept_and_the_bucket_is_versioned() {
        let (_tmp, config) = setup().await;
        let blobs = config.storage.blobs_dir();
        let v = |id: &str, m: SidecarMeta| SidecarMeta {
            version_id: Some(id.into()),
            owner: Some("alice".into()),
            ..m
        };
        write_blob_and_sidecar(&blobs, ID1, b"new", &v("v2", meta("k", b"new", 2))).await;
        write_blob_and_sidecar(&blobs, ID2, b"old", &v("v1", meta("k", b"old", 1))).await;
        // The null version from before versioning was enabled.
        write_blob_and_sidecar(&blobs, ID3, b"null", &meta("n", b"null", 1)).await;

        run_recover(&config, false, false).await.unwrap();

        let store = open(&config).await;
        assert_eq!(store.get_bucket_config("b", "versioning").await.unwrap().as_deref(), Some("Enabled"));
        let current = store.get_object("b", "k").await.unwrap().unwrap();
        assert_eq!((current.version_id.as_deref(), current.owner.as_str()), (Some("v2"), "alice"));
        let old = store.get_object_version("b", "k", "v1").await.unwrap().unwrap();
        assert_eq!((old.blob_id.0.as_str(), old.is_latest), (ID2, false));
        assert_eq!(store.get_object("b", "n").await.unwrap().unwrap().version_id, None);
    }

    #[tokio::test]
    async fn sidecars_without_an_id_become_versions_when_the_old_database_says_so() {
        let (_tmp, config) = setup().await;
        let blobs = config.storage.blobs_dir();
        let old = open(&config).await;
        old.create_bucket_owned("b", "alice").await.unwrap();
        old.set_bucket_config("b", "versioning", "Suspended").await.unwrap();
        old.set_bucket_config("b", "lifecycle_rules", "[]").await.unwrap();
        old.create_bucket("empty").await.unwrap();
        drop(old);
        write_blob_and_sidecar(&blobs, ID1, b"one", &meta("k", b"one", 1)).await;
        write_blob_and_sidecar(&blobs, ID2, b"two", &meta("k", b"two", 2)).await;
        // A second copy of the newest version, as re-encryption can leave.
        write_blob_and_sidecar(&blobs, ID3, b"two", &meta("k", b"two", 2)).await;

        let report = run_recover(&config, false, false).await.unwrap();

        assert_eq!((report.objects, report.superseded.len()), (2, 1));
        let store = open(&config).await;
        assert_eq!(store.get_object("b", "k").await.unwrap().unwrap().etag, md5_hex(b"two"));
        let config_of = |key: &'static str| store.get_bucket_config("b", key);
        assert_eq!(config_of("versioning").await.unwrap().as_deref(), Some("Suspended"));
        assert_eq!(config_of("lifecycle_rules").await.unwrap().as_deref(), Some("[]"));
        assert_eq!(store.head_bucket("b").await.unwrap().unwrap().owner, "alice");
        assert!(store.head_bucket("empty").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn compressed_objects_are_verified_against_their_plaintext() {
        let (_tmp, config) = setup().await;
        let blobs = config.storage.blobs_dir();
        let metadata = Arc::new(SqliteStore::open_in_memory().await.unwrap());
        metadata.create_bucket("b").await.unwrap();
        metadata.set_bucket_config("b", "compression", r#"{"algorithm":"zstd"}"#).await.unwrap();
        let fs_store = Arc::new(FsBlobStore::new(&blobs, 2).await.unwrap());
        let store = CompressingBlobStore::new(fs_store.clone(), fs_store, metadata);
        let content = vec![b'a'; 100_000];
        for (id, etag) in [(ID1, None), (ID2, Some("0".repeat(32)))] {
            let id = BlobId(id.into());
            let body = bytes::Bytes::from(content.clone());
            let hints = arca_core::store::PutHints { bucket: Some("b".into()), ..Default::default() };
            let put = store
                .put_with_hints(&id, Box::pin(tokio_stream::iter([Ok(body)])), hints)
                .await
                .unwrap();
            assert!(put.compression.is_some());
            let sidecar = SidecarMeta {
                etag: etag.unwrap_or(put.etag),
                compression: put.compression,
                ..meta(&id.0, &content, 1)
            };
            store.write_sidecar(&id, &sidecar).await.unwrap();
        }

        let report = run_recover(&config, false, false).await.unwrap();

        assert_eq!(report.objects, 1);
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].0, BlobId(ID2.into()));
        assert!(report.skipped[0].1.contains("checksum mismatch"));
    }

    #[tokio::test]
    async fn ssec_objects_keep_the_nonce_prefix_their_get_needs() {
        let (_tmp, config) = setup().await;
        let mut m = meta("k", b"x", 1);
        m.encryption = Some(arca_core::store::BlobEncryptionInfo {
            algorithm: "SSE-C".into(),
            encrypted_dek: String::new(),
            dek_nonce: String::new(),
            nonce_prefix: "AQIDBA==".into(),
            key_id: String::new(),
        });
        write_blob_and_sidecar(&config.storage.blobs_dir(), ID1, b"x", &m).await;

        run_recover(&config, false, false).await.unwrap();

        let got = open(&config).await.get_object("b", "k").await.unwrap().unwrap();
        assert_eq!(got.encryption_key_id.as_deref(), Some("AQIDBA=="));
    }

    #[tokio::test]
    async fn an_unreadable_database_is_kept_and_does_not_stop_recovery() {
        let (tmp, config) = setup().await;
        let garbage = vec![0xA5u8; 4096];
        fs::write(config.storage.db_path(), &garbage).await.unwrap();
        write_blob_and_sidecar(&config.storage.blobs_dir(), ID1, b"x", &meta("k", b"x", 1)).await;

        let report = run_recover(&config, false, false).await.unwrap();

        assert_eq!(report.objects, 1);
        assert_eq!(fs::read(report.backup.unwrap()).await.unwrap(), garbage);
        // A new database still has its root user, and no temporary copy is left.
        assert!(arca_core::store::UserStore::get_user(&open(&config).await, "root").await.unwrap().is_some());
        let left = std::fs::read_dir(tmp.path()).unwrap().map(|e| e.unwrap().file_name());
        assert!(!left.into_iter().any(|n| n.to_string_lossy().ends_with(".tmp")));
    }

    #[tokio::test]
    async fn one_unreadable_table_does_not_lose_the_others() {
        let (_tmp, config) = setup().await;
        let old = open(&config).await;
        old.create_bucket("b").await.unwrap();
        old.set_bucket_config("b", "policy", "{}").await.unwrap();
        // A user whose timestamp does not parse makes its table unreadable.
        let text = |s: &str| Cell::Text(s.into());
        let bad = vec![text("u"), text("u"), text(""), Cell::Bool(false), text("not a date"), text("2026-01-01T00:00:00Z")];
        let users = settings_tables().find(|t| t.name == "users").unwrap();
        Backend::Sqlite(Arc::new(old)).load_table(users, &[bad]).await.unwrap();

        run_recover(&config, false, false).await.unwrap();

        let store = open(&config).await;
        assert_eq!(store.get_bucket_config("b", "policy").await.unwrap().as_deref(), Some("{}"));
        assert!(arca_core::store::UserStore::get_user(&store, "root").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn dry_run_leaves_an_existing_database_alone() {
        let (tmp, config) = setup().await;
        drop(open(&config).await);
        let before = fs::read(config.storage.db_path()).await.unwrap();
        write_blob_and_sidecar(&config.storage.blobs_dir(), ID1, b"x", &meta("k", b"x", 1)).await;

        let report = run_recover(&config, true, false).await.unwrap();

        assert_eq!((report.objects, report.backup), (1, None));
        assert_eq!(fs::read(config.storage.db_path()).await.unwrap(), before);
        assert!(!std::fs::read_dir(tmp.path())
            .unwrap()
            .any(|e| e.unwrap().file_name().to_string_lossy().contains("bak")));
    }

    /// Writes an object in the old database and its blob, with a sidecar that
    /// has neither version id nor owner, as v0.37.0 wrote it.
    async fn put_legacy(config: &Config, store: &SqliteStore, id: &str, key: &str, body: &[u8], day: u32) -> String {
        let meta = meta(key, body, day);
        write_blob_and_sidecar(&config.storage.blobs_dir(), id, body, &meta).await;
        let entry = Entry {
            blob_id: BlobId(id.into()),
            last_modified: DateTime::parse_from_rfc3339(&meta.last_modified).unwrap().into(),
            written: SystemTime::now(),
            row: None,
            meta,
        };
        let mut record = object_record(&entry);
        record.owner = "alice".into();
        record.checksum_algorithm = Some("CRC32".into());
        store.put_object(&record).await.unwrap().1.unwrap_or_default()
    }

    #[tokio::test]
    async fn a_readable_database_gives_back_locks_tags_ids_and_delete_markers() {
        let (_tmp, config) = setup().await;
        let old = open(&config).await;
        old.create_bucket("b").await.unwrap();
        old.set_bucket_config("b", "versioning", "Enabled").await.unwrap();
        let v1 = put_legacy(&config, &old, ID1, "k", b"one", 1).await;
        let v2 = put_legacy(&config, &old, ID2, "k", b"two", 2).await;
        put_legacy(&config, &old, ID3, "gone", b"x", 1).await;
        let until = DateTime::parse_from_rfc3339("2099-01-01T00:00:00Z").unwrap().with_timezone(&Utc);
        let until_text = until.to_rfc3339();
        old.set_object_retention("b", "k", Some(&v1), Some("COMPLIANCE"), Some(&until_text)).await.unwrap();
        old.set_object_legal_hold("b", "k", Some(&v2), Some("ON")).await.unwrap();
        old.put_object_tags("b", "k", &v1, &[("a".into(), "1".into())]).await.unwrap();
        old.delete_object("b", "gone").await.unwrap();
        // What an interrupted re-encryption leaves: a second copy of v2.
        let copy = "44444444-4444-4444-8444-444444444444";
        write_blob_and_sidecar(&config.storage.blobs_dir(), copy, b"two", &meta("k", b"two", 2)).await;
        drop(old);

        let report = run_recover(&config, false, false).await.unwrap();

        assert_eq!((report.objects, report.with_details, report.delete_markers), (3, 3, 1));
        assert_eq!(report.superseded, [BlobId(copy.into())]);
        let store = open(&config).await;
        let one = store.get_object_version("b", "k", &v1).await.unwrap().unwrap();
        assert_eq!((one.retention_mode.as_deref(), one.retain_until_date), (Some("COMPLIANCE"), Some(until)));
        assert_eq!((one.owner.as_str(), one.checksum_algorithm.as_deref()), ("alice", Some("CRC32")));
        assert_eq!(store.get_object_tags("b", "k", &v1).await.unwrap(), [("a".to_string(), "1".to_string())]);
        let two = store.get_object("b", "k").await.unwrap().unwrap();
        assert_eq!((two.version_id.as_deref(), two.blob_id.0.as_str()), (Some(v2.as_str()), ID2));
        assert_eq!(two.legal_hold_status.as_deref(), Some("ON"));
        assert!(store.get_object("b", "gone").await.unwrap().is_none(), "hidden again");
        assert!(store.get_latest_object("b", "gone").await.unwrap().unwrap().is_delete_marker);
    }
}
